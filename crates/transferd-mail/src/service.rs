//! The mail and SMS service: one per daemon. It reaches the server over the overlay, keeps the offline queue,
//! syncs, and turns what is new into notices the window shows as notifications.

use crate::error::{MailError, Result};
use crate::http::{self, Response};
use crate::outbox::Outbox;
use crate::secret::SecretStore;
use crate::settings::{MailSettings, Mode};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use transferd_overlay::OverlayNode;

const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_REPLY: usize = 16 * 1024 * 1024;
/// Notices kept for a window that attaches late.
const KEEP_NOTICES: usize = 100;
/// The most new messages one sync names one by one; more are summarised.
const NAME_AT_MOST: usize = 5;

/// Something new, for a notification.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Notice {
    pub seq: u64,
    /// `mail` or `sms`.
    pub kind: String,
    pub title: String,
    pub body: String,
    pub ts: u64,
}

#[derive(Default)]
struct Live {
    online: Option<bool>,
    last_ok: Option<u64>,
    last_error: String,
    fingerprint: Option<String>,
    mail_max: Option<i64>,
    sms_ts: Option<i64>,
    mail_unread: i64,
    sms_unread: i64,
    seq: u64,
    notices: VecDeque<Notice>,
    account: Option<String>,
}

pub struct MailService {
    dir: PathBuf,
    settings: Mutex<MailSettings>,
    secret: Arc<dyn SecretStore>,
    /// The token as last read or written, so a status poll does not unseal the file each time.
    token: Mutex<Option<Option<String>>>,
    overlay: Option<Arc<OverlayNode>>,
    outbox: tokio::sync::Mutex<Outbox>,
    flushing: tokio::sync::Mutex<()>,
    live: Mutex<Live>,
    wake: tokio::sync::Notify,
}

/// Remote operations a window may reach, by the name it uses. Nothing administrative is on the list: the app holds
/// a client token, and the server would refuse anyway.
const PASSTHROUGH: &[(&str, &str)] = &[
    ("mail.mailboxes", "mail.mailboxes"),
    ("mail.list", "mail.list"),
    ("mail.thread", "mail.thread"),
    ("mail.search", "mail.search"),
    ("mail.mark", "mail.mark"),
    ("mail.move", "mail.move"),
    ("mail.delete", "mail.delete"),
    ("mail.outbox", "mail.outbox"),
    ("mail.undo_send", "mail.undo_send"),
    ("mail.sms_threads", "sms.threads"),
    ("mail.sms_thread", "sms.thread"),
    ("mail.sms_search", "sms.search"),
    ("mail.sms_segments", "sms.segments"),
    ("mail.sms_gateways", "sms.gateways"),
    ("mail.conversations", "conv.list"),
    ("mail.contacts", "contacts.list"),
    ("mail.notify", "notify.send"),
    ("mail.account", "account.me"),
];

impl MailService {
    pub fn new(
        dir: PathBuf,
        secret: Arc<dyn SecretStore>,
        overlay: Option<Arc<OverlayNode>>,
    ) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&dir);
        let settings = MailSettings::load(&dir.join("settings.json"));
        let outbox = Outbox::open(dir.join("queue.json"));
        Arc::new(Self {
            dir,
            settings: Mutex::new(settings),
            secret,
            token: Mutex::new(None),
            overlay,
            outbox: tokio::sync::Mutex::new(outbox),
            flushing: tokio::sync::Mutex::new(()),
            live: Mutex::new(Live::default()),
            wake: tokio::sync::Notify::new(),
        })
    }

    // ---- settings ---------------------------------------------------------

    pub fn settings(&self) -> MailSettings {
        self.settings.lock().clone()
    }

    pub fn set_settings(&self, patch: &Value) -> Result<MailSettings> {
        let next = self.settings.lock().patched(patch)?;
        next.save(&self.dir.join("settings.json"))?;
        *self.settings.lock() = next.clone();
        self.wake.notify_one();
        Ok(next)
    }

    pub fn paired(&self) -> bool {
        self.token().is_some()
    }

    fn token(&self) -> Option<String> {
        let mut cached = self.token.lock();
        if cached.is_none() {
            *cached = Some(self.secret.get());
        }
        cached.clone().flatten()
    }

    /// Keep (or forget, with `None`) the token, in the sealed store and in the cache.
    fn store_token(&self, token: Option<&str>) -> Result<()> {
        match token {
            Some(t) => self.secret.set(t)?,
            None => self.secret.clear()?,
        }
        *self.token.lock() = Some(token.map(str::to_string));
        Ok(())
    }

    // ---- reaching the server ---------------------------------------------

    async fn endpoint(&self) -> Result<SocketAddr> {
        let s = self.settings();
        if !s.enabled {
            return Err(MailError::NotConfigured(
                "Mail and SMS are turned off in the settings".into(),
            ));
        }
        match s.mode {
            Mode::Direct => s.direct_socket(),
            Mode::Overlay => {
                let node = self.overlay.as_ref().ok_or_else(|| {
                    MailError::NotConfigured("the overlay is not running on this daemon".into())
                })?;
                if s.node.trim().is_empty() {
                    return Err(MailError::NotConfigured(
                        "choose the paired node that runs the mail server".into(),
                    ));
                }
                node.connect(s.node.trim(), &s.service)
                    .await
                    .map(|(addr, _route)| addr)
                    .map_err(|e| MailError::Offline(e.to_string()))
            }
        }
    }

    fn note(&self, result: &Result<Response>) {
        let mut l = self.live.lock();
        match result {
            Ok(_) => {
                l.online = Some(true);
                l.last_ok = Some(crate::now());
                l.last_error.clear();
            }
            Err(MailError::Offline(e)) => {
                l.online = Some(false);
                l.last_error = e.clone();
            }
            Err(_) => {}
        }
    }

    async fn http(
        &self,
        method: &str,
        path: &str,
        authed: bool,
        body: Option<&Value>,
        max: usize,
    ) -> Result<Response> {
        if !self.settings().enabled {
            return Err(MailError::NotConfigured(
                "Mail and SMS are turned off in the settings".into(),
            ));
        }
        let token = if authed {
            Some(self.token().ok_or_else(|| {
                MailError::NotConfigured("this app is not paired with a mail server yet".into())
            })?)
        } else {
            None
        };
        let addr = match self.endpoint().await {
            Ok(a) => a,
            Err(e) => {
                if let MailError::Offline(m) = &e {
                    let mut l = self.live.lock();
                    l.online = Some(false);
                    l.last_error = m.clone();
                }
                return Err(e);
            }
        };
        let r = http::request(
            addr,
            method,
            path,
            token.as_deref(),
            body,
            CALL_TIMEOUT,
            max,
        )
        .await;
        self.note(&r);
        r
    }

    /// One server operation. A 5xx from the proxy side counts as offline; any other refusal is final.
    pub async fn remote(&self, op: &str, args: &Value) -> Result<Value> {
        let r = self
            .http(
                "POST",
                &format!("/api/v1/ops/{op}"),
                true,
                Some(args),
                MAX_REPLY,
            )
            .await?;
        reply(r)
    }

    // ---- pairing ----------------------------------------------------------

    /// Trade a one-use pairing code (made in the server's web client or admin tools) for this app's token.
    pub async fn pair(&self, code: &str, name: &str) -> Result<Value> {
        if code.trim().is_empty() {
            return Err(MailError::Invalid("enter the pairing code".into()));
        }
        let r = self
            .http(
                "POST",
                "/api/v1/pair",
                false,
                Some(&json!({"code": code.trim(), "name": name})),
                MAX_REPLY,
            )
            .await?;
        let v = reply(r)?;
        let token = v["token"]
            .as_str()
            .ok_or_else(|| MailError::Invalid("the server sent no token".into()))?;
        self.store_token(Some(token))?;
        self.live.lock().account = v["account"]["address"].as_str().map(str::to_string);
        self.wake.notify_one();
        Ok(json!({"paired": true, "account": v["account"]["address"], "hostname": v["hostname"]}))
    }

    /// Use a token the user already has (made on the server with `tokens.create`). It is checked first.
    pub async fn set_token(&self, token: &str) -> Result<Value> {
        let token = token.trim();
        if token.is_empty() {
            return Err(MailError::Invalid("the token is empty".into()));
        }
        if token.bytes().any(|b| b <= b' ' || b == 0x7f) {
            return Err(MailError::Invalid(
                "the token has a space or control character".into(),
            ));
        }
        let previous = self.token();
        self.store_token(Some(token))?;
        match self.remote("account.me", &json!({})).await {
            Ok(me) => {
                self.live.lock().account = me["account"]["address"].as_str().map(str::to_string);
                self.wake.notify_one();
                Ok(json!({"paired": true, "account": me["account"]["address"]}))
            }
            Err(e) => {
                // Put back what was there: a wrong token must not lock out a working one.
                self.store_token(previous.as_deref())?;
                Err(e)
            }
        }
    }

    /// Forget the token. The server is asked to revoke it when it can be reached; either way it is gone here.
    pub async fn unpair(&self) -> Result<Value> {
        let revoked = self
            .http("POST", "/api/v1/logout", true, Some(&json!({})), MAX_REPLY)
            .await
            .map(|r| r.status < 300)
            .unwrap_or(false);
        self.store_token(None)?;
        let mut l = self.live.lock();
        *l = Live::default();
        Ok(json!({"paired": false, "revoked_on_server": revoked}))
    }

    // ---- reading and acting ----------------------------------------------

    /// A message, made safe to show: no raw HTML, a text body even when the mail is HTML only.
    pub async fn get_message(&self, args: &Value) -> Result<Value> {
        let mut v = self.remote("mail.get", args).await?;
        if let Some(view) = v.get_mut("view").and_then(|x| x.as_object_mut()) {
            let html = view
                .remove("html")
                .and_then(|h| h.as_str().map(str::to_string));
            let text_empty = view
                .get("text")
                .and_then(|t| t.as_str())
                .is_none_or(|t| t.trim().is_empty());
            if let Some(h) = html {
                view.insert("html_only".into(), json!(text_empty));
                if text_empty {
                    view.insert("text".into(), json!(crate::text::html_to_text(&h)));
                }
            }
        }
        Ok(v)
    }

    /// Run a passthrough operation by its app-side name.
    pub async fn passthrough(&self, op: &str, args: &Value) -> Result<Value> {
        let remote = PASSTHROUGH
            .iter()
            .find(|(n, _)| *n == op)
            .map(|(_, r)| *r)
            .ok_or_else(|| MailError::Invalid(format!("there is no operation named {op}")))?;
        self.remote(remote, args).await
    }

    pub fn passthrough_names() -> impl Iterator<Item = &'static str> {
        PASSTHROUGH.iter().map(|(n, _)| *n)
    }

    /// Download an attachment to this app's folder (never opened, never run) and say where it is.
    pub async fn save_attachment(&self, id: i64, n: usize) -> Result<Value> {
        let max = self.settings().max_download_mb as usize * 1024 * 1024;
        let r = self
            .http(
                "GET",
                &format!("/api/v1/mail/{id}/attachment/{n}"),
                true,
                None,
                max,
            )
            .await?;
        if r.status >= 300 {
            return reply(r);
        }
        let dir = self.dir.join("attachments");
        std::fs::create_dir_all(&dir)?;
        let name = crate::text::safe_file_name(&disposition_name(&r.disposition));
        let mut path = dir.join(format!("{id}-{n}-{name}"));
        let mut k = 1;
        while path.exists() {
            path = dir.join(format!("{id}-{n}-{k}-{name}"));
            k += 1;
        }
        std::fs::write(&path, &r.body)?;
        Ok(
            json!({"saved_to": path.to_string_lossy(), "name": name, "size": r.body.len(), "content_type": r.content_type}),
        )
    }

    // ---- sending, with the offline queue ----------------------------------

    /// Send an email (`kind` is `mail`) or a text (`sms`). If the server cannot be reached the send is queued and
    /// retried; if it refuses, that is returned and nothing is queued.
    pub async fn send(&self, kind: &str, mut args: Value) -> Result<Value> {
        let op = match kind {
            "mail" => "mail.send",
            "sms" => "sms.send",
            _ => return Err(MailError::Invalid("kind must be mail or sms".into())),
        };
        let obj = args
            .as_object_mut()
            .ok_or_else(|| MailError::Invalid("arguments must be a JSON object".into()))?;
        if kind == "mail" && obj.get("draft").and_then(|d| d.as_bool()).unwrap_or(false) {
            return self.remote(op, &args).await;
        }
        let client_id = match obj.get("client_id").and_then(|c| c.as_str()) {
            Some(c) if !c.is_empty() => c.to_string(),
            _ => {
                let id = new_client_id();
                obj.insert("client_id".into(), json!(id));
                id
            }
        };
        match self.remote(op, &args).await {
            Ok(mut v) => {
                if let Some(o) = v.as_object_mut() {
                    o.insert("queued".into(), json!(false));
                    o.insert("client_id".into(), json!(client_id));
                }
                Ok(v)
            }
            Err(MailError::Offline(why)) if self.settings().offline_queue => {
                let mut q = self.outbox.lock().await;
                q.push(kind, args)?;
                Ok(
                    json!({"queued": true, "client_id": client_id, "queue": q.pending(), "reason": why}),
                )
            }
            Err(e) => Err(e),
        }
    }

    pub async fn queue(&self) -> Value {
        let q = self.outbox.lock().await;
        json!({"items": q.items().iter().map(|i| i.summary()).collect::<Vec<_>>(), "pending": q.pending()})
    }

    pub async fn queue_retry(&self, id: &str) -> Result<Value> {
        let found = self.outbox.lock().await.retry(id)?;
        if found {
            self.wake.notify_one();
        }
        Ok(json!({"found": found}))
    }

    pub async fn queue_discard(&self, id: &str) -> Result<Value> {
        Ok(json!({"removed": self.outbox.lock().await.remove(id)?}))
    }

    /// Try every queued send once, oldest first. Stops at the first one that cannot reach the server.
    pub async fn flush(&self) -> Result<Value> {
        let _one_at_a_time = self.flushing.lock().await;
        let todo: Vec<crate::outbox::Item> = self
            .outbox
            .lock()
            .await
            .items()
            .iter()
            .filter(|i| i.state == "queued")
            .cloned()
            .collect();
        let (mut sent, mut failed) = (0, 0);
        let mut offline = None;
        for item in todo {
            let op = if item.kind == "mail" {
                "mail.send"
            } else {
                "sms.send"
            };
            match self.remote(op, &item.args).await {
                Ok(_) => {
                    self.outbox.lock().await.remove(&item.id)?;
                    sent += 1;
                }
                Err(MailError::Offline(e)) => {
                    self.outbox
                        .lock()
                        .await
                        .note_attempt(&item.id, Some((&e, false)))?;
                    offline = Some(e);
                    break;
                }
                Err(MailError::NotConfigured(e)) => {
                    offline = Some(e);
                    break;
                }
                Err(e) => {
                    self.outbox
                        .lock()
                        .await
                        .note_attempt(&item.id, Some((&e.to_string(), true)))?;
                    failed += 1;
                }
            }
        }
        let remaining = self.outbox.lock().await.pending();
        Ok(json!({"sent": sent, "failed": failed, "remaining": remaining, "offline": offline}))
    }

    // ---- sync and notices -------------------------------------------------

    /// Look for what is new since the last sync. The first sync only records where things stand, so opening the app
    /// never announces the whole inbox. Returns the notices this sync made.
    pub async fn sync(&self) -> Result<Vec<Notice>> {
        let s = self.settings();
        if !s.sync_mail && !s.sync_sms {
            return Ok(vec![]);
        }
        let st = self.remote("sync.state", &json!({})).await?;
        let fp = st["fingerprint"].as_str().unwrap_or("").to_string();
        let (mail_max, sms_max) = (
            st["mail_max_id"].as_i64().unwrap_or(0),
            st["sms_max_id"].as_i64().unwrap_or(0),
        );
        {
            let mut l = self.live.lock();
            l.mail_unread = st["mail_unread"].as_i64().unwrap_or(0);
            l.sms_unread = st["sms_unread"].as_i64().unwrap_or(0);
            if l.fingerprint.as_deref() == Some(fp.as_str()) {
                return Ok(vec![]);
            }
        }
        let (prev_mail, prev_sms_ts) = {
            let l = self.live.lock();
            (l.mail_max, l.sms_ts)
        };
        let mut fresh: Vec<(String, String, String)> = Vec::new();
        let mut new_mail_max = prev_mail;
        if s.sync_mail {
            if let Some(prev) = prev_mail {
                if mail_max > prev {
                    let list = self
                        .remote("mail.list", &json!({"mailbox": "INBOX", "limit": 20}))
                        .await?;
                    let mut news: Vec<&Value> = list
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|m| m["id"].as_i64().unwrap_or(0) > prev)
                        .collect();
                    news.sort_by_key(|m| m["id"].as_i64().unwrap_or(0));
                    fresh.extend(summarise(news.iter().map(|m| {
                        let who = m["from_name"]
                            .as_str()
                            .filter(|n| !n.is_empty())
                            .or(m["from_addr"].as_str())
                            .unwrap_or("someone");
                        (
                            "mail".to_string(),
                            who.to_string(),
                            m["subject"].as_str().unwrap_or("(no subject)").to_string(),
                        )
                    })));
                }
            }
            new_mail_max = Some(mail_max);
        }
        let mut new_sms_ts = prev_sms_ts;
        if s.sync_sms {
            let threads = self.remote("sms.threads", &json!({"limit": 30})).await?;
            let all: Vec<&Value> = threads.as_array().into_iter().flatten().collect();
            let newest = all
                .iter()
                .map(|t| t["last_ts"].as_i64().unwrap_or(0))
                .max()
                .unwrap_or(0);
            if let Some(prev) = prev_sms_ts {
                let mut news: Vec<&&Value> = all
                    .iter()
                    .filter(|t| {
                        t["last_ts"].as_i64().unwrap_or(0) > prev
                            && t["unread"].as_i64().unwrap_or(0) > 0
                    })
                    .collect();
                news.sort_by_key(|t| t["last_ts"].as_i64().unwrap_or(0));
                fresh.extend(summarise(news.iter().map(|t| {
                    let who: Vec<&str> = t["participants"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|p| p.as_str())
                        .collect();
                    (
                        "sms".to_string(),
                        who.join(", "),
                        t["snippet"].as_str().unwrap_or("").to_string(),
                    )
                })));
            }
            new_sms_ts = Some(newest.max(prev_sms_ts.unwrap_or(0)));
        }
        let _ = sms_max;
        let mut l = self.live.lock();
        l.fingerprint = Some(fp);
        l.mail_max = new_mail_max;
        l.sms_ts = new_sms_ts;
        let mut made = Vec::new();
        for (kind, title, body) in fresh {
            let wanted = if kind == "mail" {
                s.notify_mail
            } else {
                s.notify_sms
            };
            if !wanted {
                continue;
            }
            l.seq += 1;
            let n = Notice {
                seq: l.seq,
                kind,
                title,
                body,
                ts: crate::now(),
            };
            l.notices.push_back(n.clone());
            while l.notices.len() > KEEP_NOTICES {
                l.notices.pop_front();
            }
            made.push(n);
        }
        Ok(made)
    }

    /// Notices after `since_seq`, oldest first, and the newest sequence number.
    pub fn notices(&self, since_seq: u64) -> Value {
        let l = self.live.lock();
        json!({"notices": l.notices.iter().filter(|n| n.seq > since_seq).collect::<Vec<_>>(), "last_seq": l.seq})
    }

    // ---- state ------------------------------------------------------------

    pub async fn status(&self, ask_server: bool) -> Value {
        let s = self.settings();
        let (pending, total) = {
            let q = self.outbox.lock().await;
            (q.pending(), q.len())
        };
        let server = if ask_server && s.enabled && self.paired() {
            self.remote("admin.stats", &json!({})).await.ok()
        } else {
            None
        };
        let l = self.live.lock();
        json!({
            "enabled": s.enabled, "mode": s.mode, "paired": self.paired(), "account": l.account,
            "overlay": self.overlay.is_some(), "online": l.online, "last_ok": l.last_ok, "last_error": l.last_error,
            "unread": {"mail": l.mail_unread, "sms": l.sms_unread},
            "queue": {"pending": pending, "total": total},
            "pevv_sign_in": if s.pevv_sign_in { "not available yet" } else { "off" },
            "server": server,
        })
    }

    /// Ask the loop to run now.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// The background loop: flush what is queued, then sync, every `poll_secs` (sooner when woken). Stops when the
    /// returned handle is aborted.
    pub fn spawn(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                let s = me.settings();
                if s.enabled && me.paired() {
                    if me.outbox.lock().await.pending() > 0 {
                        if let Err(e) = me.flush().await {
                            tracing::debug!("[mail] flush: {e}");
                        }
                    }
                    if let Err(e) = me.sync().await {
                        tracing::debug!("[mail] sync: {e}");
                    }
                }
                let wait = Duration::from_secs(me.settings().poll_secs);
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = me.wake.notified() => {}
                }
            }
        })
    }
}

/// Up to [`NAME_AT_MOST`] items one by one, the rest as one line.
fn summarise(
    items: impl Iterator<Item = (String, String, String)>,
) -> Vec<(String, String, String)> {
    let all: Vec<_> = items.collect();
    if all.len() <= NAME_AT_MOST {
        return all;
    }
    let kind = all[0].0.clone();
    let mut out: Vec<_> = all[..NAME_AT_MOST - 1].to_vec();
    out.push((
        kind.clone(),
        format!("{} more", all.len() - (NAME_AT_MOST - 1)),
        if kind == "mail" {
            "new messages".into()
        } else {
            "new conversations".into()
        },
    ));
    out
}

fn new_client_id() -> String {
    let mut b = [0u8; 12];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut b);
    format!("td-{}", hex::encode(b))
}

/// The JSON of a success, or the error the server described.
fn reply(r: Response) -> Result<Value> {
    if r.status < 300 {
        return Ok(r.json());
    }
    let v = r.json();
    let code = v["error"]["code"].as_str().unwrap_or("error").to_string();
    let message = v["error"]["message"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("the server answered {}", r.status));
    if matches!(r.status, 502..=504) {
        return Err(MailError::Offline(message));
    }
    Err(MailError::Remote {
        status: r.status,
        code,
        message,
    })
}

fn disposition_name(disposition: &str) -> String {
    disposition
        .split("filename=")
        .nth(1)
        .map(|s| {
            s.trim()
                .trim_matches('"')
                .split('"')
                .next()
                .unwrap_or("")
                .to_string()
        })
        .unwrap_or_default()
}
