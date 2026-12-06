//! Mô-đun model duy nhất (contracts/model-protocol.md): HTTP kiểu OpenAI, vòng hỏi lại một lần, log `model_call`.
pub mod parse;
pub mod prompt;
pub mod proxy;
pub mod redact;

use crate::secrets::{self, Account};
use crate::store::ModelSettings;
use parse::{Answer, Kind, ParseError};
use prompt::{Built, Message, Question};
use redact::Redactor;
use serde::Serialize;
use serde_json::{Value, json};
use std::fmt;
use std::time::{Duration, Instant};
use ureq::tls::{RootCerts, TlsConfig};
use ureq::{Agent, Proxy};

pub const MAX_BODY_BYTES: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelError {
    NotConfigured,
    /// FR-037: chưa chấp nhận thông báo dữ liệu.
    NoticeNotAccepted,
    /// FR-035: `base_url` không được phép.
    UrlRefused,
    NoApiKey,
    /// HTTP 401/403.
    Auth,
    /// Máy chủ báo không có model đó (HTTP 400/404 nhắc tới model).
    ModelNotFound,
    /// Mạng, timeout, 5xx, 429, mã HTTP khác. Chuỗi là mã cố định, không chứa nội dung máy chủ trả về.
    Unavailable(&'static str),
}

impl ModelError {
    pub fn code(self) -> &'static str {
        match self {
            ModelError::NotConfigured => "model_not_configured",
            ModelError::NoticeNotAccepted => "model_notice_not_accepted",
            ModelError::UrlRefused => "model_url_refused",
            ModelError::NoApiKey => "model_no_api_key",
            ModelError::Auth => "auth_error",
            ModelError::ModelNotFound => "model_not_found",
            ModelError::Unavailable(_) => "unavailable",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            ModelError::Unavailable(d) => d,
            other => other.code(),
        }
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ModelError::Unavailable(d) => write!(f, "unavailable ({d})"),
            other => f.write_str(other.code()),
        }
    }
}

/// FR-035: `https://`; `http://` tới loopback, hoặc tới máy bất kỳ khi `allow_plain_http`. Không nhận thông tin đăng nhập trong URL.
fn url_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    (!host.is_empty()).then_some(host)
}

pub fn allowed_base_url(url: &str, allow_plain_http: bool) -> bool {
    let (rest, plain) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
        (Some(r), _) => (r, false),
        (_, Some(r)) => (r, true),
        _ => return false,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') || rest.contains('\\') || rest.contains(char::is_whitespace) {
        return false;
    }
    if !plain || allow_plain_http {
        return true;
    }
    let host = url_host(url).unwrap_or_default();
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// Có dữ liệu lấy từ giao diện người dùng: cần đã chấp nhận thông báo dữ liệu.
    UiData,
    /// Nội dung cố định tổng hợp (`test_connection`, `probe-model`) — FR-037 cho phép trước khi chấp nhận.
    Synthetic,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub base_url: String,
    pub model: String,
    pub timeout: Duration,
    pub allow_plain_http: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thinking {
    None,
    Tag,
    Field,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    /// `choices[0].message.content`; `Err` khi thân quá 256 KB hoặc không có trường đó (coi là sai định dạng).
    pub content: Result<String, ParseError>,
    pub thinking: Thinking,
    pub ms: u64,
}

/// Một dòng `model_call` (contracts/storage-files.md). Bên gọi thêm `step` và ghi vào `run.jsonl` / `label_log.jsonl`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CallLog {
    #[serde(rename = "type")]
    pub ty: &'static str,
    pub kind: &'static str,
    pub prompt_version: u32,
    /// Phần user đúng như đã gửi (đã lọc); lần hỏi lại kèm câu hỏi lại sau một dòng trống.
    pub request: String,
    /// Câu trả lời đã qua `Redactor`.
    pub response: String,
    pub parsed: Option<Value>,
    pub valid: bool,
    pub ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Answer(Answer),
    /// Sai cả lần hỏi lại → `none` (pick_element) / `ask_user` (diagnose) / nhãn tất định (label_step).
    Invalid,
    /// Không còn ứng viên nào vừa giới hạn 2.000 → như `Invalid`, không gửi gì.
    NoRoom,
}

pub struct Client {
    agent: Agent,
    endpoint: Endpoint,
    api_key: String,
    json_schema: bool,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client").field("endpoint", &self.endpoint).field("api_key", &"***").finish()
    }
}

impl Client {
    pub fn new(endpoint: Endpoint, api_key: String) -> Result<Client, ModelError> {
        if endpoint.base_url.is_empty() || endpoint.model.is_empty() {
            return Err(ModelError::NotConfigured);
        }
        if !allowed_base_url(&endpoint.base_url, endpoint.allow_plain_http) {
            return Err(ModelError::UrlRefused);
        }
        if api_key.is_empty() {
            return Err(ModelError::NoApiKey);
        }
        let proxy = Proxy::try_from_env().or_else(|| {
            let host = url_host(&endpoint.base_url)?;
            proxy::SystemProxy::read().for_host(host).and_then(|u| Proxy::new(&u).ok())
        });
        let config = Agent::config_builder()
            .tls_config(TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build())
            .proxy(proxy)
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(endpoint.timeout))
            .build();
        Ok(Client { agent: Agent::new_with_config(config), endpoint, api_key, json_schema: false })
    }

    /// Từ cài đặt + API key trong Credential Manager. Kiểm thông báo dữ liệu trước khi đọc khoá.
    pub fn from_settings(s: &ModelSettings, purpose: Purpose) -> Result<Client, ModelError> {
        if s.base_url.is_empty() || s.name.is_empty() {
            return Err(ModelError::NotConfigured);
        }
        if purpose == Purpose::UiData && !s.data_notice_accepted {
            return Err(ModelError::NoticeNotAccepted);
        }
        let key = secrets::get(Account::ModelApiKey).map_err(|_| ModelError::NoApiKey)?.ok_or(ModelError::NoApiKey)?;
        let endpoint = Endpoint {
            base_url: s.base_url.clone(),
            model: s.name.clone(),
            timeout: Duration::from_secs(u64::from(s.timeout_seconds.max(1))),
            allow_plain_http: s.allow_plain_http,
        };
        Ok(Client::new(endpoint, key)?.with_json_schema(s.use_json_schema))
    }

    pub fn with_json_schema(self, on: bool) -> Client {
        Client { json_schema: on, ..self }
    }

    pub fn model_name(&self) -> &str {
        &self.endpoint.model
    }

    /// Một lời gọi `POST {base_url}/chat/completions`; không tự thử lại.
    pub fn send(&self, messages: &[Message], response_format: Option<Value>) -> Result<Reply, ModelError> {
        let url = format!("{}/chat/completions", self.endpoint.base_url.trim_end_matches('/'));
        let mut body = json!({"model": self.endpoint.model, "temperature": 0, "stream": false, "messages": messages});
        if let Some(rf) = response_format {
            body["response_format"] = rf;
        }
        let started = Instant::now();
        let mut resp = self
            .agent
            .post(&url)
            .header("Authorization", &format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json")
            .send(body.to_string())
            .map_err(transport_error)?;
        let status = resp.status().as_u16();
        let text = resp.body_mut().with_config().limit(MAX_BODY_BYTES).read_to_string();
        let ms = started.elapsed().as_millis() as u64;
        let text = match text {
            Ok(t) => t,
            Err(ureq::Error::BodyExceedsLimit(_)) if (200..300).contains(&status) => {
                return Ok(Reply { content: Err(ParseError::TooLong), thinking: Thinking::None, ms });
            }
            Err(ureq::Error::BodyExceedsLimit(_)) => String::new(),
            Err(e) => return Err(transport_error(e)),
        };
        match status {
            200..=299 => {}
            401 | 403 => return Err(ModelError::Auth),
            400 | 404 if mentions_model(&text) => return Err(ModelError::ModelNotFound),
            429 => return Err(ModelError::Unavailable("http_429")),
            500..=599 => return Err(ModelError::Unavailable("http_5xx")),
            300..=399 => return Err(ModelError::Unavailable("http_redirect")),
            _ => return Err(ModelError::Unavailable("http_4xx")),
        }
        let message = serde_json::from_str::<Value>(&text).ok().and_then(|v| v.pointer("/choices/0/message").cloned());
        let content = message.as_ref().and_then(|m| m.get("content")).and_then(Value::as_str).map(str::to_owned);
        let field = message.as_ref().is_some_and(|m| {
            ["reasoning_content", "reasoning", "thinking"]
                .iter()
                .any(|k| m.get(*k).is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty())))
        });
        let thinking = match &content {
            Some(c) if c.contains("<think>") || c.contains("<thinking>") => Thinking::Tag,
            _ if field => Thinking::Field,
            _ => Thinking::None,
        };
        Ok(Reply { content: content.ok_or(ParseError::BadJson), thinking, ms })
    }

    /// Hỏi một câu theo contract: dựng + lọc + cắt (≤ 2.000), gửi, phân tích, hỏi lại đúng một lần khi sai.
    /// `log` nhận một dòng cho mỗi lần gửi (kể cả lần lỗi mạng); số lần gọi `log` = số lần gửi.
    pub fn ask(&self, q: &Question, redactor: &Redactor, log: &mut dyn FnMut(CallLog)) -> Result<Outcome, ModelError> {
        let Some(built) = prompt::build(q, redactor) else { return Ok(Outcome::NoRoom) };
        let mut retry: Option<ParseError> = None;
        for _ in 0..2 {
            let (messages, request) = with_retry(&built, retry);
            let mut entry = CallLog {
                ty: "model_call",
                kind: built.kind.code(),
                prompt_version: prompt::PROMPT_VERSION,
                request,
                response: String::new(),
                parsed: None,
                valid: false,
                ms: 0,
                error: None,
            };
            let format = self.json_schema.then(|| prompt::response_format(built.kind, built.options));
            let reply = match self.send(&messages, format) {
                Ok(r) => r,
                Err(e) => {
                    entry.error = Some(e.code());
                    log(entry);
                    return Err(e);
                }
            };
            entry.ms = reply.ms;
            let parsed = reply.content.as_deref().map_err(|e| *e).and_then(|c| {
                entry.response = redactor.apply(c);
                parse::parse(built.kind, c, built.options)
            });
            match parsed {
                Ok(answer) => {
                    entry.parsed = Some(redact_value(answer.to_json(), redactor));
                    entry.valid = true;
                    log(entry);
                    return Ok(Outcome::Answer(redact_answer(answer, redactor)));
                }
                Err(e) => {
                    entry.error = Some(e.code());
                    log(entry);
                    retry = Some(e);
                }
            }
        }
        Ok(Outcome::Invalid)
    }

    /// Kiểm tra kết nối (FR-036): nội dung cố định, không ghi log nội dung.
    pub fn test_connection(&self) -> Result<(), ModelError> {
        let msg = [Message { role: "user", content: "Reply with the single word: ok".into() }];
        let reply = self.send(&msg, None)?;
        reply.content.map(|_| ()).map_err(|_| ModelError::Unavailable("not_openai_compatible"))
    }
}

fn with_retry(built: &Built, retry: Option<ParseError>) -> (Vec<Message>, String) {
    let mut messages = built.messages.clone();
    let mut request = built.user.clone();
    if let Some(e) = retry {
        let again = prompt::retry_message(built.kind, e);
        request.push_str("\n\n");
        request.push_str(&again);
        messages.push(Message { role: "user", content: again });
    }
    (messages, request)
}

fn redact_answer(a: Answer, r: &Redactor) -> Answer {
    match a {
        Answer::Intent(s) => Answer::Intent(r.apply(&s)),
        other => other,
    }
}

fn redact_value(v: Value, r: &Redactor) -> Value {
    match v {
        Value::String(s) => Value::String(r.apply(&s)),
        Value::Object(m) => Value::Object(m.into_iter().map(|(k, v)| (k, redact_value(v, r))).collect()),
        other => other,
    }
}

fn mentions_model(body: &str) -> bool {
    body.to_ascii_lowercase().contains("model")
}

fn transport_error(e: ureq::Error) -> ModelError {
    ModelError::Unavailable(match e {
        ureq::Error::Timeout(_) => "timeout",
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => "tls",
        ureq::Error::HostNotFound => "host_not_found",
        ureq::Error::ConnectionFailed => "connection_failed",
        ureq::Error::Io(_) => "network",
        _ => "network",
    })
}

impl Kind {
    pub fn fallback(self) -> Option<Answer> {
        match self {
            Kind::PickElement => Some(Answer::NoChoice),
            Kind::Diagnose => Some(Answer::AskUser),
            Kind::LabelStep => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_rules() {
        for (url, plain, ok) in [
            ("https://llm.corp/v1", false, true),
            ("http://127.0.0.1:8080/v1", false, true),
            ("http://localhost/v1", false, true),
            ("http://[::1]:9/v1", false, true),
            ("http://llm.corp/v1", false, false),
            ("http://llm.corp/v1", true, true),
            ("https://user:pw@llm.corp/v1", false, false),
            ("http://u@127.0.0.1/v1", true, false),
            ("ftp://x", true, false),
            ("https://", false, false),
            ("http://127.0.0.1.evil/v1", false, false),
        ] {
            assert_eq!(allowed_base_url(url, plain), ok, "{url} plain={plain}");
        }
    }

    #[test]
    fn client_never_debug_prints_key() {
        let ep = Endpoint {
            base_url: "https://x/v1".into(),
            model: "m".into(),
            timeout: Duration::from_secs(1),
            allow_plain_http: false,
        };
        let c = Client::new(ep, "S3cret!xyz".into()).unwrap();
        assert!(!format!("{c:?}").contains("S3cret"));
    }
}
