//! Phân tích câu trả lời model (contracts/model-protocol.md §Phân tích câu trả lời). Chỉ logic thuần;
//! vòng hỏi lại nằm ở `model/mod.rs`.
use serde_json::Value;

pub const MAX_INTENT_CHARS: usize = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    PickElement,
    Diagnose,
    LabelStep,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::PickElement, Kind::Diagnose, Kind::LabelStep];

    pub fn code(self) -> &'static str {
        match self {
            Kind::PickElement => "pick_element",
            Kind::Diagnose => "diagnose",
            Kind::LabelStep => "label_step",
        }
    }

    pub fn from_code(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.code() == s)
    }

    /// Ví dụ cố định trong câu hỏi lại.
    pub fn example(self) -> &'static str {
        match self {
            Kind::PickElement => r#"{"choice": 2}"#,
            Kind::Diagnose => r#"{"action": "wait"}"#,
            Kind::LabelStep => r#"{"intent": "Click \"Save\" in the toolbar"}"#,
        }
    }
}

/// Mã lỗi cố định gửi lại cho model; không bao giờ chứa nội dung câu trả lời.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    NoJson,
    BadJson,
    OutOfRange,
    NotAllowed,
    TooLong,
}

impl ParseError {
    pub fn code(self) -> &'static str {
        match self {
            ParseError::NoJson => "no_json",
            ParseError::BadJson => "bad_json",
            ParseError::OutOfRange => "out_of_range",
            ParseError::NotAllowed => "not_allowed",
            ParseError::TooLong => "too_long",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// `pick_element`: số thứ tự ứng viên, từ 1.
    Choice(usize),
    /// `pick_element`: `{"choice": "none"}`.
    NoChoice,
    Wait,
    Retry,
    /// `diagnose`: số thứ tự trong NEW ELEMENTS, từ 1. Vai trò/nhãn nút do runner kiểm (FR-029).
    Dismiss(usize),
    AskUser,
    Intent(String),
}

impl Answer {
    /// Dạng JSON chuẩn — ghi vào log (`parsed`) và so với `expected` của câu hỏi mẫu.
    pub fn to_json(&self) -> Value {
        match self {
            Answer::Choice(n) => serde_json::json!({"choice": n}),
            Answer::NoChoice => serde_json::json!({"choice": "none"}),
            Answer::Wait => serde_json::json!({"action": "wait"}),
            Answer::Retry => serde_json::json!({"action": "retry"}),
            Answer::Dismiss(n) => serde_json::json!({"action": "dismiss", "choice": n}),
            Answer::AskUser => serde_json::json!({"action": "ask_user"}),
            Answer::Intent(s) => serde_json::json!({"intent": s}),
        }
    }
}

/// Xoá mọi khối `<think>…</think>` và `<thinking>…</thinking>`; khối không đóng → bỏ tới hết chuỗi.
pub fn strip_think(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    loop {
        let open = ["<think>", "<thinking>"].iter().filter_map(|t| rest.find(t).map(|i| (i, *t))).min();
        let Some((i, tag)) = open else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..i]);
        let close = if tag == "<think>" { "</think>" } else { "</thinking>" };
        match rest[i + tag.len()..].find(close) {
            Some(j) => rest = &rest[i + tag.len() + j + close.len()..],
            None => return out,
        }
    }
}

/// Đối tượng JSON cân bằng ngoặc đầu tiên; ngoặc trong chuỗi không tính.
pub fn first_json_object(s: &str) -> Option<&str> {
    let start = s.find('{')?;
    let (mut depth, mut in_str, mut esc) = (0usize, false, false);
    for (i, c) in s[start..].char_indices() {
        if in_str {
            match (esc, c) {
                (true, _) => esc = false,
                (_, '\\') => esc = true,
                (_, '"') => in_str = false,
                _ => {}
            }
        } else if c == '"' {
            in_str = true;
        } else if c == '{' {
            depth += 1;
        } else if c == '}' {
            depth -= 1;
            if depth == 0 {
                return Some(&s[start..start + i + 1]);
            }
        }
    }
    None
}

/// `options`: số ứng viên (`pick_element`) hoặc số dòng NEW ELEMENTS (`diagnose`); bỏ qua với `label_step`.
pub fn parse(kind: Kind, content: &str, options: usize) -> Result<Answer, ParseError> {
    let cleaned = strip_think(content);
    let obj = first_json_object(&cleaned).ok_or(ParseError::NoJson)?;
    let v: Value = serde_json::from_str(obj).map_err(|_| ParseError::BadJson)?;
    let index = |v: Option<&Value>| -> Result<usize, ParseError> {
        let n = v.and_then(Value::as_u64).ok_or(ParseError::NotAllowed)?;
        usize::try_from(n).ok().filter(|n| (1..=options).contains(n)).ok_or(ParseError::OutOfRange)
    };
    match kind {
        Kind::PickElement => match v.get("choice") {
            Some(Value::String(s)) if s == "none" => Ok(Answer::NoChoice),
            Some(Value::Number(_)) => index(v.get("choice")).map(Answer::Choice),
            _ => Err(ParseError::NotAllowed),
        },
        Kind::Diagnose => match v.get("action").and_then(Value::as_str) {
            Some("wait") => Ok(Answer::Wait),
            Some("retry") => Ok(Answer::Retry),
            Some("ask_user") => Ok(Answer::AskUser),
            Some("dismiss") => index(v.get("choice")).map(Answer::Dismiss),
            _ => Err(ParseError::NotAllowed),
        },
        Kind::LabelStep => {
            let s = v.get("intent").and_then(Value::as_str).ok_or(ParseError::NotAllowed)?.trim();
            if s.is_empty() || s.contains(['\n', '\r']) {
                return Err(ParseError::NotAllowed);
            }
            if s.chars().count() > MAX_INTENT_CHARS {
                return Err(ParseError::TooLong);
            }
            Ok(Answer::Intent(s.to_owned()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Kind::*;

    #[test]
    fn strips_thinking_and_extra_text() {
        assert_eq!(
            parse(PickElement, "<think>maybe {\"choice\": 1}</think>Answer: {\"choice\": 3} ok", 3),
            Ok(Answer::Choice(3))
        );
        assert_eq!(parse(PickElement, "<thinking>x</thinking>{\"choice\":\"none\"}", 3), Ok(Answer::NoChoice));
        assert_eq!(parse(PickElement, "<think>never closed {\"choice\": 1}", 3), Err(ParseError::NoJson));
        assert_eq!(first_json_object(r#"x {"a":"}{","b":{"c":1}} y"#), Some(r#"{"a":"}{","b":{"c":1}}"#));
    }

    #[test]
    fn allowed_sets() {
        assert_eq!(parse(PickElement, r#"{"choice": 4}"#, 3), Err(ParseError::OutOfRange));
        assert_eq!(parse(PickElement, r#"{"choice": 0}"#, 3), Err(ParseError::OutOfRange));
        assert_eq!(parse(PickElement, r#"{"choice": "2"}"#, 3), Err(ParseError::NotAllowed));
        assert_eq!(parse(PickElement, r#"{"choice": 2,}"#, 3), Err(ParseError::BadJson));
        assert_eq!(parse(Diagnose, r#"{"action":"dismiss","choice":2}"#, 5), Ok(Answer::Dismiss(2)));
        assert_eq!(parse(Diagnose, r#"{"action":"dismiss"}"#, 5), Err(ParseError::NotAllowed));
        assert_eq!(parse(Diagnose, r#"{"action":"click"}"#, 5), Err(ParseError::NotAllowed));
        assert_eq!(parse(LabelStep, r#"{"intent": " Lưu tệp "}"#, 0), Ok(Answer::Intent("Lưu tệp".into())));
        assert_eq!(parse(LabelStep, r#"{"intent": "a\nb"}"#, 0), Err(ParseError::NotAllowed));
        assert_eq!(parse(LabelStep, &format!(r#"{{"intent": "{}"}}"#, "x".repeat(121)), 0), Err(ParseError::TooLong));
        assert_eq!(parse(LabelStep, "no json", 0), Err(ParseError::NoJson));
    }
}
