//! A stand-in for the Mailstack HTTP surface the client uses, on a real loopback socket. It speaks the same paths,
//! bearer check, error shape and `client_id` de-duplication as the real server; the real one is exercised in
//! `e2e_mailstack.rs`.
#![allow(dead_code, clippy::unwrap_used, clippy::panic)]

use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub const TOKEN: &str = "ms_faketoken";
pub const CODE: &str = "ABCDE12345";

#[derive(Default)]
pub struct Fake {
    pub sent_mail: Vec<Value>,
    pub sent_sms: Vec<Value>,
    pub seen: HashMap<String, Value>,
    pub inbox: Vec<Value>,
    pub threads: Vec<Value>,
    pub pairs_used: u32,
    pub revoked: bool,
    /// Answer a send, record it, then cut the connection without a reply (a lost answer).
    pub drop_reply_once: bool,
    /// Answer every send with this refusal.
    pub refuse_sends: Option<(u16, String)>,
    pub html_body: Option<String>,
    pub attachment: Option<(String, Vec<u8>)>,
    pub next_id: i64,
}

pub struct FakeServer {
    pub addr: SocketAddr,
    pub state: Arc<parking_lot::Mutex<Fake>>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeServer {
    pub async fn start() -> FakeServer {
        Self::bind(
            "127.0.0.1:0".parse().unwrap(),
            Arc::new(parking_lot::Mutex::new(Fake::default())),
        )
        .await
    }

    /// Start on a given address with existing state (a server that came back).
    pub async fn bind(addr: SocketAddr, state: Arc<parking_lot::Mutex<Fake>>) -> FakeServer {
        let listener = TcpListener::bind(addr).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let st = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((s, _)) = listener.accept().await else {
                    break;
                };
                let st = st.clone();
                tokio::spawn(async move { serve(s, st).await });
            }
        });
        FakeServer { addr, state, task }
    }

    /// Stop listening (the port is free again when this returns).
    pub async fn stop(self) -> (SocketAddr, Arc<parking_lot::Mutex<Fake>>) {
        self.task.abort();
        let _ = self.task.await;
        (self.addr, self.state)
    }
}

async fn serve(mut s: tokio::net::TcpStream, st: Arc<parking_lot::Mutex<Fake>>) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let (head_end, len) = loop {
        let n = s.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(p) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..p]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            break (p + 4, len);
        }
    };
    while raw.len() < head_end + len {
        let n = s.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
    let body: Value = serde_json::from_slice(&raw[head_end..head_end + len]).unwrap_or(Value::Null);
    let mut first = head.lines().next().unwrap_or("").split_whitespace();
    let (method, path) = (
        first.next().unwrap_or("").to_string(),
        first.next().unwrap_or("").to_string(),
    );
    let bearer = head
        .lines()
        .find_map(|l| l.strip_prefix("Authorization: Bearer "))
        .map(str::to_string);
    let authed = bearer.as_deref() == Some(TOKEN);

    let mut extra_headers = String::new();
    let reply: Option<(u16, Vec<u8>)> = {
        let mut f = st.lock();
        route(&mut f, &method, &path, authed, &body, &mut extra_headers)
    };
    let Some((status, payload)) = reply else {
        return; // cut the connection: no answer
    };
    let ct = if extra_headers.contains("Content-Disposition") {
        "application/octet-stream"
    } else {
        "application/json"
    };
    let head = format!("HTTP/1.1 {status} X\r\nContent-Type: {ct}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n", payload.len());
    let _ = s.write_all(head.as_bytes()).await;
    let _ = s.write_all(&payload).await;
}

fn err(status: u16, code: &str, message: &str) -> Option<(u16, Vec<u8>)> {
    Some((
        status,
        json!({"error": {"code": code, "message": message}})
            .to_string()
            .into_bytes(),
    ))
}

fn ok(v: Value) -> Option<(u16, Vec<u8>)> {
    Some((200, v.to_string().into_bytes()))
}

fn route(
    f: &mut Fake,
    method: &str,
    path: &str,
    authed: bool,
    body: &Value,
    extra: &mut String,
) -> Option<(u16, Vec<u8>)> {
    if method == "POST" && path == "/api/v1/pair" {
        if body["code"] == CODE && f.pairs_used == 0 {
            f.pairs_used += 1;
            return ok(
                json!({"token": TOKEN, "account": {"address": "alice@example.test"}, "hostname": "mail.example.test"}),
            );
        }
        return err(403, "forbidden", "unknown or used pairing code");
    }
    if !authed {
        return err(401, "unauthorized", "sign in");
    }
    if path == "/api/v1/logout" {
        f.revoked = true;
        return ok(json!({"ok": true}));
    }
    if method == "GET" && path.starts_with("/api/v1/mail/") && path.contains("/attachment/") {
        let (name, bytes) = f.attachment.clone()?;
        extra.push_str(&format!(
            "Content-Disposition: attachment; filename=\"{name}\"\r\n"
        ));
        return Some((200, bytes));
    }
    let Some(op) = path.strip_prefix("/api/v1/ops/") else {
        return err(404, "not_found", "no such route");
    };
    match op {
        "account.me" => {
            ok(json!({"account": {"address": "alice@example.test"}, "scopes": ["mail:read"]}))
        }
        "sync.state" => {
            let mail_max = f
                .inbox
                .iter()
                .map(|m| m["id"].as_i64().unwrap_or(0))
                .max()
                .unwrap_or(0);
            let sms_max = f
                .threads
                .iter()
                .map(|t| t["last_ts"].as_i64().unwrap_or(0))
                .max()
                .unwrap_or(0);
            ok(
                json!({"mail_max_id": mail_max, "mail_unread": f.inbox.len(), "sms_max_id": sms_max, "sms_unread": 0, "fingerprint": format!("{mail_max}:{sms_max}:{}", f.sent_mail.len())}),
            )
        }
        "mail.list" => {
            let mut v = f.inbox.clone();
            v.sort_by_key(|m| std::cmp::Reverse(m["id"].as_i64().unwrap_or(0)));
            ok(json!(v))
        }
        "sms.threads" => ok(json!(f.threads)),
        "mail.get" => {
            let text = if f.html_body.is_some() {
                ""
            } else {
                "plain body"
            };
            ok(
                json!({"summary": {"id": body["id"]}, "view": {"text": text, "html": f.html_body, "attachments": []}}),
            )
        }
        "mail.send" | "sms.send" => {
            if let Some((s, m)) = f.refuse_sends.clone() {
                return err(s, "rejected", &m);
            }
            if let Some(cid) = body["client_id"].as_str() {
                if let Some(done) = f.seen.get(cid) {
                    return ok(done.clone());
                }
            }
            f.next_id += 1;
            let result = json!({"id": f.next_id});
            if let Some(cid) = body["client_id"].as_str() {
                f.seen.insert(cid.to_string(), result.clone());
            }
            if op == "mail.send" {
                f.sent_mail.push(body.clone());
            } else {
                f.sent_sms.push(body.clone());
            }
            if f.drop_reply_once {
                f.drop_reply_once = false;
                return None;
            }
            ok(result)
        }
        "admin.stats" => err(403, "forbidden", "this token lacks the 'admin' scope"),
        _ => err(404, "unknown_op", "unknown operation"),
    }
}
