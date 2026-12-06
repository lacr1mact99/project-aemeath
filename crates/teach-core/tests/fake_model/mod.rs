//! Máy chủ model giả trên 127.0.0.1 (std `TcpListener`): trả lời theo kịch bản, ghi lại mọi request.
#![allow(dead_code)]
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone, Debug)]
pub enum Resp {
    /// 200 với `choices[0].message.content` = chuỗi này.
    Content(String),
    /// 200 với `content` và `reasoning_content`.
    WithReasoning(String),
    Status(u16, String),
    /// Mã trạng thái, thân lỗi vọng lại toàn bộ header request (kể cả `Authorization`).
    EchoHeaders(u16),
    /// 200 với thân dài `n` byte.
    Huge(usize),
    Delay(Duration, Box<Resp>),
}

#[derive(Clone, Debug)]
pub struct Request {
    pub path: String,
    pub headers: String,
    pub body: String,
}

impl Request {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).expect("request body is JSON")
    }

    /// Nội dung message `user` cuối cùng.
    pub fn last_user(&self) -> String {
        let v = self.json();
        let msgs = v["messages"].as_array().cloned().unwrap_or_default();
        msgs.iter()
            .rev()
            .find(|m| m["role"] == "user")
            .and_then(|m| m["content"].as_str())
            .unwrap_or_default()
            .to_owned()
    }
}

pub struct FakeModel {
    pub base_url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

pub fn chat_body(content: &str, reasoning: Option<&str>) -> String {
    let mut msg = serde_json::json!({"role": "assistant", "content": content});
    if let Some(r) = reasoning {
        msg["reasoning_content"] = r.into();
    }
    serde_json::json!({"choices": [{"index": 0, "message": msg}]}).to_string()
}

impl FakeModel {
    /// Hết kịch bản → 500.
    pub fn start(script: Vec<Resp>) -> FakeModel {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://127.0.0.1:{}/v1", listener.local_addr().unwrap().port());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(script.into_iter()));
        let recorded = requests.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let recorded = recorded.clone();
                let next = script.lock().unwrap().next();
                thread::spawn(move || serve(stream, next, &recorded));
            }
        });
        FakeModel { base_url, requests }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

fn serve(stream: TcpStream, resp: Option<Resp>, recorded: &Mutex<Vec<Request>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut head = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    let len = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))
        })
        .unwrap_or(0);
    let mut body = vec![0; len];
    _ = reader.read_exact(&mut body);
    let path = head.split_whitespace().nth(1).unwrap_or_default().to_owned();
    recorded.lock().unwrap().push(Request {
        path,
        headers: head.clone(),
        body: String::from_utf8_lossy(&body).into_owned(),
    });
    respond(stream, resp.unwrap_or(Resp::Status(500, "script exhausted".into())), &head);
}

fn respond(mut stream: TcpStream, resp: Resp, head: &str) {
    let (status, body) = match resp {
        Resp::Content(c) => (200, chat_body(&c, None)),
        Resp::WithReasoning(c) => (200, chat_body(&c, Some("let me think"))),
        Resp::Status(s, b) => (s, b),
        Resp::EchoHeaders(s) => (s, format!("{{\"error\":\"bad request\",\"headers\":{:?}}}", head)),
        Resp::Huge(n) => (200, format!("{{\"pad\":\"{}\"}}", "x".repeat(n))),
        Resp::Delay(d, r) => {
            thread::sleep(d);
            return respond(stream, *r, head);
        }
    };
    let out = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    _ = stream.write_all(out.as_bytes());
}
