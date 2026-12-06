//! Dựng câu hỏi theo loại và cắt ứng viên cho đủ giới hạn kích thước (FR-030). Chỉ các trường được phép
//! (contracts/model-protocol.md §Dữ liệu được phép gửi) có trong các kiểu đầu vào dưới đây; mọi văn bản đi qua `Redactor`.
use super::parse::{Kind, ParseError};
use super::redact::Redactor;
use crate::i18n::Lang;
use crate::skill::{Action, Step};
use serde::Serialize;

pub const PROMPT_VERSION: u32 = 1;
/// Tổng ký tự toàn bộ messages ÷ 4.
pub const MAX_TOKENS: usize = 2000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Message {
    pub role: &'static str,
    pub content: String,
}

fn template(kind: Kind) -> &'static str {
    match kind {
        Kind::PickElement => include_str!("../../assets/prompts/pick_element.txt"),
        Kind::Diagnose => include_str!("../../assets/prompts/diagnose.txt"),
        Kind::LabelStep => include_str!("../../assets/prompts/label_step.txt"),
    }
}

/// System prompt + các cặp ví dụ mẫu, tách theo dòng `### user` / `### assistant`.
pub fn base_messages(kind: Kind) -> Vec<Message> {
    let text = template(kind).replace("\r\n", "\n");
    let mut out = Vec::new();
    let (mut role, mut buf) = ("system", String::new());
    for line in text.lines() {
        let next = match line {
            "### user" => Some("user"),
            "### assistant" => Some("assistant"),
            _ => None,
        };
        match next {
            Some(r) => {
                out.push(Message { role, content: buf.trim().to_owned() });
                (role, buf) = (r, String::new());
            }
            None => {
                buf.push_str(line);
                buf.push('\n');
            }
        }
    }
    out.push(Message { role, content: buf.trim().to_owned() });
    out
}

pub fn answer_line(kind: Kind) -> &'static str {
    match kind {
        Kind::PickElement => r#"Answer with one line of JSON: {"choice": <number>} or {"choice": "none"}"#,
        Kind::Diagnose => {
            r#"Answer with one line of JSON: {"action":"wait"} | {"action":"retry"} | {"action":"dismiss","choice":<number>} | {"action":"ask_user"}"#
        }
        Kind::LabelStep => r#"Answer with one line of JSON: {"intent": "<short sentence>"}"#,
    }
}

/// Câu hỏi lại cố định (model-protocol §Phân tích bước 4): không chứa câu trả lời sai.
pub fn retry_message(kind: Kind, err: ParseError) -> String {
    format!("Invalid answer ({}). Reply with exactly one line of JSON, for example {}.", err.code(), kind.example())
}

/// `response_format` cho `model.use_json_schema`; `options` = số ứng viên / phần tử đã gửi.
pub fn response_format(kind: Kind, options: usize) -> serde_json::Value {
    let index = serde_json::json!({"type": "integer", "minimum": 1, "maximum": options.max(1)});
    let (name, properties, required) = match kind {
        Kind::PickElement => (
            "pick_element",
            serde_json::json!({"choice": {"anyOf": [index, {"type": "string", "enum": ["none"]}]}}),
            vec!["choice"],
        ),
        Kind::Diagnose => (
            "diagnose",
            serde_json::json!({"action": {"type": "string", "enum": ["wait", "retry", "dismiss", "ask_user"]}, "choice": {"anyOf": [index, {"type": "null"}]}}),
            vec!["action", "choice"],
        ),
        Kind::LabelStep => ("label_step", serde_json::json!({"intent": {"type": "string"}}), vec!["intent"]),
    };
    serde_json::json!({"type": "json_schema", "json_schema": {"name": name, "strict": true, "schema": {
        "type": "object", "properties": properties, "required": required, "additionalProperties": false}}})
}

pub fn tokens(messages: &[Message]) -> usize {
    messages.iter().map(|m| m.content.chars().count()).sum::<usize>().div_ceil(4)
}

fn retry_reserve(kind: Kind) -> usize {
    let errs =
        [ParseError::NoJson, ParseError::BadJson, ParseError::OutOfRange, ParseError::NotAllowed, ParseError::TooLong];
    errs.into_iter().map(|e| retry_message(kind, e).chars().count()).max().unwrap_or(0)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Element {
    pub role: String,
    pub name: String,
    pub automation_id: Option<String>,
    /// Tập con của `enabled`, `disabled`, `focused`, `selected`, `checked`.
    pub states: Vec<&'static str>,
    /// Tiêu đề cửa sổ chứa phần tử — chỉ khi nhiều cửa sổ cùng khớp.
    pub window: Option<String>,
}

impl Element {
    fn line(&self, n: usize) -> String {
        let mut s = format!("{n}. {} \"{}\"", self.role, self.name);
        if let Some(id) = self.automation_id.as_deref().filter(|id| !id.is_empty()) {
            s.push_str(&format!(" id={id}"));
        }
        if !self.states.is_empty() {
            s.push_str(&format!(" [{}]", self.states.join(", ")));
        }
        if let Some(w) = &self.window {
            s.push_str(&format!(" in \"{w}\""));
        }
        s
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub role: String,
    pub name: String,
    pub automation_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickInput {
    pub intent: String,
    pub action: Action,
    pub window_title: String,
    pub process: String,
    pub recorded: Target,
    /// Đã lọc vai trò và xếp theo độ giống tên (runner/candidates.rs).
    pub candidates: Vec<Element>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnoseInput {
    pub intent: String,
    /// Điều kiện `expect` đã diễn đạt thành văn bản, ví dụ `window title contains "Save As"`.
    pub expected: String,
    pub now_title: String,
    pub now_process: String,
    pub new_elements: Vec<Element>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Question {
    Pick(PickInput),
    Diagnose(DiagnoseInput),
    Label {
        this: String,
        lang: Lang,
    },
    /// Phần user dựng sẵn (câu hỏi mẫu, `probe-model`).
    Raw {
        kind: Kind,
        user: String,
    },
}

impl Question {
    pub fn kind(&self) -> Kind {
        match self {
            Question::Pick(_) => Kind::PickElement,
            Question::Diagnose(_) => Kind::Diagnose,
            Question::Label { .. } => Kind::LabelStep,
            Question::Raw { kind, .. } => *kind,
        }
    }

    fn list_len(&self) -> usize {
        match self {
            Question::Pick(p) => p.candidates.len(),
            Question::Diagnose(d) => d.new_elements.len(),
            Question::Label { .. } => 0,
            Question::Raw { user, .. } => count_options(user),
        }
    }

    fn render(&self, keep: usize) -> String {
        let action =
            |a: Action| serde_json::to_value(a).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
        let mut lines = Vec::new();
        match self {
            Question::Pick(p) => {
                lines.push(format!("STEP: {}", p.intent));
                lines.push(format!("ACTION: {}", action(p.action)));
                lines.push(format!("WINDOW: \"{}\" ({})", p.window_title, p.process));
                let mut rec = format!("RECORDED TARGET: role={} name=\"{}\"", p.recorded.role, p.recorded.name);
                if let Some(id) = p.recorded.automation_id.as_deref().filter(|id| !id.is_empty()) {
                    rec.push_str(&format!(" automation_id={id}"));
                }
                lines.push(rec);
                lines.push("CANDIDATES:".into());
                lines.extend(p.candidates.iter().take(keep).enumerate().map(|(i, e)| e.line(i + 1)));
            }
            Question::Diagnose(d) => {
                lines.push(format!("STEP: {}", d.intent));
                lines.push(format!("EXPECTED: {}", d.expected));
                lines.push(format!("NOW: focused window \"{}\" ({})", d.now_title, d.now_process));
                lines.push("NEW ELEMENTS:".into());
                lines.extend(d.new_elements.iter().take(keep).enumerate().map(|(i, e)| e.line(i + 1)));
            }
            Question::Label { this, lang } => {
                lines.push(format!("THIS: {this}"));
                lines.push(format!("LANGUAGE: {}", if *lang == Lang::Vi { "vi" } else { "en" }));
            }
            Question::Raw { user, .. } => return user.clone(),
        }
        lines.push(answer_line(self.kind()).into());
        lines.join("\n")
    }
}

/// Số dòng `n. …` liên tiếp sau `CANDIDATES:` / `NEW ELEMENTS:`.
pub fn count_options(user: &str) -> usize {
    user.lines()
        .skip_while(|l| !matches!(l.trim(), "CANDIDATES:" | "NEW ELEMENTS:"))
        .skip(1)
        .take_while(|l| l.split_once(". ").is_some_and(|(n, _)| n.trim().parse::<usize>().is_ok()))
        .count()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Built {
    pub kind: Kind,
    /// System + ví dụ mẫu + phần user đã lọc.
    pub messages: Vec<Message>,
    /// Phần user đúng như đã gửi (ghi vào `model_call.request`).
    pub user: String,
    /// Số ứng viên / phần tử còn lại sau khi cắt.
    pub options: usize,
}

/// `None`: không còn chỗ cho ứng viên nào → kết quả `none` (pick_element) / `ask_user` (diagnose) /
/// nhãn tất định (label_step), không gửi. Giới hạn tính cả câu hỏi lại dài nhất, nên lần hỏi lại cũng ≤ 2.000.
pub fn build(q: &Question, redactor: &Redactor) -> Option<Built> {
    let kind = q.kind();
    let base = base_messages(kind);
    let reserve = retry_reserve(kind);
    let total = q.list_len();
    let needs_list = matches!(q, Question::Pick(_)) || total > 0;
    let mut keep = total;
    loop {
        if needs_list && keep == 0 && !matches!(q, Question::Raw { .. }) {
            return None;
        }
        let user = redactor.apply(&q.render(keep));
        let mut messages = base.clone();
        messages.push(Message { role: "user", content: user.clone() });
        let size = tokens(&messages) + reserve.div_ceil(4);
        if size <= MAX_TOKENS {
            return Some(Built { kind, messages, user, options: keep });
        }
        if keep == 0 || matches!(q, Question::Raw { .. } | Question::Label { .. }) {
            return None;
        }
        keep -= 1;
    }
}

/// Phần `THIS` của `label_step` (FR-011): chỉ bước hiện tại; bước gõ chỉ có độ dài và ô đích.
pub fn label_this(step: &Step) -> String {
    let sel = step.target.iter().flatten().find(|s| s.patch.is_none());
    let element = sel.and_then(|s| match (&s.role, &s.name, &s.ocr_text, &s.at) {
        (Some(r), Some(n), _, _) => Some(format!("{r} \"{n}\"")),
        (None, Some(n), _, _) => Some(format!("\"{n}\"")),
        (_, _, Some(t), _) => Some(format!("text \"{t}\"")),
        (_, _, _, Some(at)) => Some(match &at.name {
            Some(n) => format!("{} \"{n}\"", at.role),
            None => at.role.clone(),
        }),
        _ => s.automation_id.as_ref().map(|id| format!("element id={id}")),
    });
    let point = sel
        .and_then(|s| s.xy_in_window)
        .map(|[x, y]| format!("a point at {:.0}%, {:.0}% of the window", x * 100.0, y * 100.0));
    let target = element.or(point).unwrap_or_else(|| "the window".into());
    let window = step.window.as_ref();
    let place = window
        .and_then(|w| w.title_contains.clone().filter(|t| !t.is_empty()))
        .or_else(|| window.map(|w| w.process.clone()))
        .map(|w| format!(" in \"{w}\""))
        .unwrap_or_default();
    match step.action {
        Action::Click => format!("click {target}{place}"),
        Action::Type => {
            let text = step.text.as_deref().unwrap_or_default();
            if text.contains("{{") {
                format!("type a value into {target}{place}")
            } else {
                format!("type {} characters into {target}{place}", text.chars().count())
            }
        }
        Action::Hotkey => format!("press {}{place}", step.keys.as_deref().unwrap_or_default()),
        Action::Scroll => format!("scroll in {target}{place}"),
        Action::Wait => format!("wait {} ms", step.wait_ms.unwrap_or_default()),
        Action::Launch => format!("open {}", window.map(|w| w.process.as_str()).unwrap_or("the app")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(name: &str) -> Element {
        Element { role: "Button".into(), name: name.into(), automation_id: None, states: vec!["enabled"], window: None }
    }

    fn pick(n: usize, name_len: usize) -> Question {
        Question::Pick(PickInput {
            intent: "Bấm Lưu".into(),
            action: Action::Click,
            window_title: "Hoá đơn".into(),
            process: "EXCEL.EXE".into(),
            recorded: Target { role: "Button".into(), name: "Lưu".into(), automation_id: Some("FileSave".into()) },
            candidates: (0..n).map(|i| el(&format!("{i}{}", "x".repeat(name_len)))).collect(),
        })
    }

    #[test]
    fn templates_parse_into_system_and_examples() {
        for k in Kind::ALL {
            let m = base_messages(k);
            assert_eq!(m[0].role, "system");
            assert!(m.len() >= 3 && m.len() % 2 == 1, "{k:?}");
            assert!(m[1..].chunks(2).all(|p| p[0].role == "user" && p[1].role == "assistant"));
            assert!(m.iter().all(|x| !x.content.is_empty() && !x.content.contains("###")));
        }
    }

    #[test]
    fn renders_contract_format() {
        let b = build(&pick(2, 0), &Redactor::default()).unwrap();
        assert_eq!(
            b.user,
            "STEP: Bấm Lưu\nACTION: click\nWINDOW: \"Hoá đơn\" (EXCEL.EXE)\nRECORDED TARGET: role=Button name=\"Lưu\" automation_id=FileSave\nCANDIDATES:\n1. Button \"0\" [enabled]\n2. Button \"1\" [enabled]\n"
                .to_owned()
                + answer_line(Kind::PickElement)
        );
        assert_eq!(count_options(&b.user), 2);
    }

    #[test]
    fn trims_from_the_end_until_it_fits() {
        let b = build(&pick(40, 200), &Redactor::default()).unwrap();
        assert!(b.options < 40 && b.options > 0);
        assert!(tokens(&b.messages) + retry_reserve(Kind::PickElement).div_ceil(4) <= MAX_TOKENS);
        assert!(b.user.contains("\n1. Button \"0") && !b.user.contains(&format!("\n{}. ", b.options + 1)));
        assert_eq!(build(&pick(3, 9000), &Redactor::default()), None);
        assert_eq!(build(&pick(0, 0), &Redactor::default()), None);
    }

    #[test]
    fn redacts_user_part() {
        let r = Redactor::new(["KHACH-HANG-ABC"], []);
        let mut q = pick(1, 0);
        if let Question::Pick(p) = &mut q {
            p.window_title = "Hoá đơn khach-hang-abc".into();
        }
        let b = build(&q, &r).unwrap();
        assert!(!b.user.to_lowercase().contains("khach-hang-abc") && b.user.contains(super::super::redact::MASK));
    }
}
