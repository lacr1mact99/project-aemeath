//! Kiểm tra model bằng bộ câu hỏi mẫu (FR-036, data-model §Offline eval case) và dấu vân tay eval (Constitution VI).
use crate::fold;
use crate::model::parse::{Answer, Kind};
use crate::model::prompt::{PROMPT_VERSION, Question};
use crate::model::redact::Redactor;
use crate::model::{Client, ModelError, Outcome};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_CASES: &str = include_str!("../assets/eval/default.jsonl");
pub const PASS_RATE: f64 = 0.9;

/// Thành phần quyết định câu hỏi và cách đọc câu trả lời (data-model §Kết quả có dấu vân tay).
const FINGERPRINTED: [(&str, &str); 10] = [
    ("assets/prompts/pick_element.txt", include_str!("../assets/prompts/pick_element.txt")),
    ("assets/prompts/diagnose.txt", include_str!("../assets/prompts/diagnose.txt")),
    ("assets/prompts/label_step.txt", include_str!("../assets/prompts/label_step.txt")),
    ("src/model/prompt.rs", include_str!("model/prompt.rs")),
    ("src/model/parse.rs", include_str!("model/parse.rs")),
    ("src/model/redact.rs", include_str!("model/redact.rs")),
    ("src/runner/candidates.rs", include_str!("runner/candidates.rs")),
    ("assets/eval/default.jsonl", DEFAULT_CASES),
    ("src/eval.rs", include_str!("eval.rs")),
    ("PROMPT_VERSION", ""),
];

pub fn fingerprint() -> String {
    let mut bytes = Vec::new();
    for (name, text) in FINGERPRINTED {
        bytes.extend_from_slice(name.as_bytes());
        bytes.push(0);
        let text = if name == "PROMPT_VERSION" { PROMPT_VERSION.to_string() } else { text.replace("\r\n", "\n") };
        bytes.extend_from_slice(text.as_bytes());
        bytes.push(0);
    }
    format!("{:016x}", crate::fnv1a64(&bytes))
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    pub kind: String,
    pub input: String,
    pub expected: Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct LabelRules {
    language: String,
    #[serde(default)]
    must_contain: Vec<String>,
    #[serde(default)]
    must_not_contain: Vec<String>,
}

/// Mỗi dòng một ca; dòng trống bỏ qua. Lỗi nêu nguồn và số dòng.
pub fn parse_cases(source: &str, text: &str) -> Result<Vec<Case>, String> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let c: Case = serde_json::from_str(line).map_err(|e| format!("{source}:{}: {e}", i + 1))?;
        if Kind::from_code(&c.kind).is_none() {
            return Err(format!("{source}:{}: unknown kind {}", i + 1, c.kind));
        }
        out.push(c);
    }
    Ok(out)
}

/// Văn bản ngoài dấu ngoặc kép (tên phần tử giữ nguyên ngôn ngữ gốc nên không tính vào ngôn ngữ câu).
fn unquoted(s: &str) -> String {
    s.split('"').step_by(2).collect::<Vec<_>>().join(" ")
}

fn language_of(s: &str) -> &'static str {
    let plain = unquoted(s);
    if fold(&plain) != plain.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ") { "vi" } else { "en" }
}

/// Chấm một ca. `pick_element`/`diagnose`: JSON sau phân tích bằng `expected`. `label_step`: quy tắc data-model.
pub fn score(case: &Case, answer: Option<&Answer>) -> bool {
    let Some(answer) = answer else { return false };
    match Kind::from_code(&case.kind) {
        Some(Kind::PickElement | Kind::Diagnose) => answer.to_json() == case.expected,
        Some(Kind::LabelStep) => {
            let (Answer::Intent(s), Ok(rules)) = (answer, serde_json::from_value::<LabelRules>(case.expected.clone()))
            else {
                return false;
            };
            let lower = s.to_lowercase();
            language_of(s) == rules.language
                && rules.must_contain.iter().all(|m| lower.contains(&m.to_lowercase()))
                && !rules.must_not_contain.iter().any(|m| lower.contains(&m.to_lowercase()))
        }
        None => false,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Scores {
    pub pick_element: f64,
    pub diagnose: f64,
    pub label_step: f64,
    pub total: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaseResult {
    pub id: String,
    pub ok: bool,
}

/// Kết quả có dấu vân tay: chỉ tên model, điểm và id ca — không câu hỏi, câu trả lời hay địa chỉ máy chủ.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub fingerprint: String,
    pub model_name: String,
    pub prompt_version: u32,
    pub release_set: bool,
    pub scores: Scores,
    pub cases: Vec<CaseResult>,
    pub at: String,
}

impl Report {
    pub fn passes(&self) -> bool {
        let s = &self.scores;
        [s.pick_element, s.diagnose, s.label_step, s.total].iter().all(|v| *v >= PASS_RATE)
    }

    /// Đủ điều kiện `--publish` (contracts/storage-files.md §Câu hỏi mẫu).
    pub fn publishable(&self) -> bool {
        self.release_set && self.passes() && !self.model_name.is_empty() && self.fingerprint == fingerprint()
    }
}

fn rate(results: &[(Kind, bool)], kind: Option<Kind>) -> f64 {
    let picked: Vec<bool> = results.iter().filter(|(k, _)| kind.is_none_or(|x| x == *k)).map(|(_, ok)| *ok).collect();
    if picked.is_empty() { 0.0 } else { picked.iter().filter(|ok| **ok).count() as f64 / picked.len() as f64 }
}

/// Chạy từng ca, gọi `progress(done, total)` sau mỗi ca. Lỗi xác thực / không có model / chưa cấu hình dừng ngay
/// (mọi ca sau cũng sẽ lỗi); lỗi mạng chỉ làm trượt ca đó.
pub fn run(
    client: &Client,
    cases: &[Case],
    release_set: bool,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Report, ModelError> {
    let redactor = Redactor::default();
    let mut results = Vec::with_capacity(cases.len());
    let mut per_case = Vec::with_capacity(cases.len());
    for (i, c) in cases.iter().enumerate() {
        let kind = Kind::from_code(&c.kind).unwrap_or(Kind::PickElement);
        let q = Question::Raw { kind, user: c.input.clone() };
        let answer = match client.ask(&q, &redactor, &mut |_| {}) {
            Ok(Outcome::Answer(a)) => Some(a),
            Ok(Outcome::Invalid | Outcome::NoRoom) | Err(ModelError::Unavailable(_)) => None,
            Err(e) => return Err(e),
        };
        let ok = score(c, answer.as_ref());
        results.push((kind, ok));
        per_case.push(CaseResult { id: c.id.clone(), ok });
        progress(i + 1, cases.len());
    }
    Ok(Report {
        fingerprint: fingerprint(),
        model_name: client.model_name().to_owned(),
        prompt_version: PROMPT_VERSION,
        release_set,
        scores: Scores {
            pick_element: rate(&results, Some(Kind::PickElement)),
            diagnose: rate(&results, Some(Kind::Diagnose)),
            label_step: rate(&results, Some(Kind::LabelStep)),
            total: rate(&results, None),
        },
        cases: per_case,
        at: chrono::Local::now().to_rfc3339(),
    })
}

/// Tên file kết quả: `<model>-<YYYYMMDD-HHMMSS>.json`, ký tự không hợp lệ cho tên file đổi thành `_`.
pub fn result_file_name(model: &str, now: chrono::DateTime<chrono::Local>) -> String {
    let safe: String = model.chars().map(|c| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' }).collect();
    format!("{safe}-{}.json", now.format("%Y%m%d-%H%M%S"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_set_is_valid_and_big_enough() {
        let cases = parse_cases("default.jsonl", DEFAULT_CASES).unwrap();
        let count = |k: &str| cases.iter().filter(|c| c.kind == k).count();
        assert!(count("pick_element") >= 20 && count("diagnose") >= 10 && count("label_step") >= 10);
        let mut ids: Vec<_> = cases.iter().map(|c| &c.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), cases.len());
        for c in cases.iter().filter(|c| c.kind == "label_step") {
            serde_json::from_value::<LabelRules>(c.expected.clone()).unwrap();
        }
    }

    #[test]
    fn label_rules() {
        let c = Case {
            id: "l".into(),
            kind: "label_step".into(),
            input: String::new(),
            expected: serde_json::json!({"language":"vi","must_contain":["File name:"],"must_not_contain":["BaoCao"]}),
        };
        assert!(score(&c, Some(&Answer::Intent("Nhập tên vào ô \"File name:\"".into()))));
        assert!(!score(&c, Some(&Answer::Intent("Type into \"File name:\"".into()))), "wrong language");
        assert!(!score(&c, Some(&Answer::Intent("Nhập BaoCao vào ô \"File name:\"".into()))), "forbidden string");
        assert!(!score(&c, Some(&Answer::Intent("Nhập tên tệp".into()))), "missing element name");
        assert!(!score(&c, None));
        assert_eq!(language_of("Click \"Lưu\" in the toolbar"), "en");
    }

    #[test]
    fn fingerprint_is_stable_hex() {
        assert_eq!(fingerprint(), fingerprint());
        assert_eq!(fingerprint().len(), 16);
    }
}
