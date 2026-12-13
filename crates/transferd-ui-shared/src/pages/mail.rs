//! Mail: inbox, reader with the conversation, compose, the offline queue and the settings, over the daemon's
//! `mail.*` operations (which reach the mail server over the overlay).
//!
//! Safety rules, the same as the server's own web client:
//! * mail is shown as plain text; HTML is turned into text by the daemon and never reaches this window raw;
//! * nothing in a message is clickable and no remote image is ever fetched;
//! * an attachment is saved to the app's folder and never opened or run from here.
//!
//! Every setting has a control on the Settings tab. Calls run on their own threads, so a slow or absent server never
//! holds up a frame.

use crate::design::{self, DesignTokens};
use crate::hub::{self, Calls};
use egui::{RichText, ScrollArea};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const REFRESH_EVERY: Duration = Duration::from_secs(20);
const WATCH_EVERY: Duration = Duration::from_secs(8);

type Reply = Result<Value, String>;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Sub {
    #[default]
    Inbox,
    Compose,
    Queue,
    Settings,
}

/// One line of the inbox.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: i64,
    pub thread_id: i64,
    pub from: String,
    pub subject: String,
    pub preview: String,
    pub date: i64,
    pub unread: bool,
    pub attachments: bool,
}

impl Row {
    pub fn parse(v: &Value) -> Option<Row> {
        let id = v["id"].as_i64()?;
        let from = v["from_name"]
            .as_str()
            .filter(|n| !n.trim().is_empty())
            .or_else(|| v["from_addr"].as_str())
            .unwrap_or("(unknown)")
            .to_string();
        let seen = v["flags"]
            .as_array()
            .map(|f| f.iter().filter_map(|x| x.as_str()).any(|f| f == "\\Seen"))
            .unwrap_or(false);
        Some(Row {
            id,
            thread_id: v["thread_id"].as_i64().unwrap_or(0),
            from,
            subject: v["subject"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("(no subject)")
                .to_string(),
            preview: v["preview"].as_str().unwrap_or("").to_string(),
            date: v["date"].as_i64().unwrap_or(0),
            unread: !seen,
            attachments: v["has_attachments"].as_bool().unwrap_or(false),
        })
    }
}

/// A message that is open.
struct Open {
    row: Row,
    from_addr: String,
    to: String,
    text: String,
    html_only: bool,
    message_id: Option<String>,
    /// (index, name, content type, size)
    attachments: Vec<(i64, String, String, i64)>,
    thread: Vec<Row>,
}

#[derive(Default)]
struct Compose {
    to: String,
    cc: String,
    subject: String,
    body: String,
    in_reply_to: Option<String>,
}

/// Split an address box ("a@x, b@y; c@z") into addresses, dropping empties.
pub fn split_addresses(s: &str) -> Vec<String> {
    s.split([',', ';', '\n'])
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether every address looks like one (one `@`, something on each side). The server checks for real.
pub fn addresses_look_valid(list: &[String]) -> bool {
    !list.is_empty()
        && list.iter().all(|a| {
            let mut p = a.splitn(2, '@');
            let (l, d) = (p.next().unwrap_or(""), p.next().unwrap_or(""));
            !l.is_empty() && d.contains('.') && !d.contains('@') && !a.contains(char::is_whitespace)
        })
}

/// A reply's quoted text.
pub fn reply_text(from: &str, date: &str, original: &str) -> String {
    let quoted: String = original
        .lines()
        .take(200)
        .map(|l| format!("> {l}\n"))
        .collect();
    format!("\n\nOn {date}, {from} wrote:\n{quoted}")
}

pub fn reply_subject(s: &str) -> String {
    if s.len() >= 3 && s.is_char_boundary(3) && s[..3].eq_ignore_ascii_case("re:") {
        s.to_string()
    } else {
        format!("Re: {s}")
    }
}

/// `YYYY-MM-DD HH:MM:SS` (UTC) for a Unix time in seconds; empty for none.
pub fn fmt_time(secs: i64) -> String {
    if secs <= 0 {
        return String::new();
    }
    transferd_control::terminal::format_utc(secs as u64 * 1000)
}

pub struct MailPage {
    calls: Calls<Reply>,
    sub: Sub,
    status: Option<Value>,
    offline_error: Option<String>,
    mailbox: String,
    mailboxes: Vec<(String, i64)>,
    rows: Vec<Row>,
    search: String,
    open: Option<Open>,
    compose: Compose,
    queue: Vec<Value>,
    note: Option<(bool, String)>,
    settings: Value,
    node_text: String,
    service_text: String,
    direct_text: String,
    pair_code: String,
    token_text: String,
    last_refresh: Option<Instant>,
    asked_settings: bool,
}

impl Default for MailPage {
    fn default() -> Self {
        Self {
            calls: Calls::new(),
            sub: Sub::Inbox,
            status: None,
            offline_error: None,
            mailbox: "INBOX".into(),
            mailboxes: vec![],
            rows: vec![],
            search: String::new(),
            open: None,
            compose: Compose::default(),
            queue: vec![],
            note: None,
            settings: Value::Null,
            node_text: String::new(),
            service_text: String::new(),
            direct_text: String::new(),
            pair_code: String::new(),
            token_text: String::new(),
            last_refresh: None,
            asked_settings: false,
        }
    }
}

impl MailPage {
    pub fn show(&mut self, ui: &mut egui::Ui) {
        let tokens = DesignTokens::current();
        self.pump();
        if !self.asked_settings {
            self.asked_settings = true;
            self.call("settings", "mail.settings_get", json!({}));
        }
        if self
            .last_refresh
            .map(|t| t.elapsed() >= REFRESH_EVERY)
            .unwrap_or(true)
            && !self.settings.is_null()
        {
            self.refresh();
        }
        ui.ctx().request_repaint_after(Duration::from_secs(2));

        ui.add_space(tokens.spacing.sm);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Mail")
                    .size(20.0)
                    .strong()
                    .color(tokens.palette.text_primary),
            );
            for (sub, name) in [
                (Sub::Inbox, "Inbox"),
                (Sub::Compose, "Compose"),
                (Sub::Queue, "Outbox queue"),
                (Sub::Settings, "Settings"),
            ] {
                let label = match (sub, self.pending_count()) {
                    (Sub::Queue, n) if n > 0 => format!("{name} ({n})"),
                    _ => name.to_string(),
                };
                if ui.selectable_label(self.sub == sub, label).clicked() {
                    self.sub = sub;
                    if sub == Sub::Queue {
                        self.call("queue", "mail.queue", json!({}));
                    }
                }
            }
        });
        self.status_line(ui, &tokens);
        if let Some((good, text)) = self.note.clone() {
            ui.horizontal(|ui| {
                let color = if good {
                    tokens.palette.success
                } else {
                    tokens.palette.error
                };
                ui.label(RichText::new(text).size(12.0).color(color));
                if ui.small_button("Dismiss").clicked() {
                    self.note = None;
                }
            });
        }
        ui.add_space(tokens.spacing.xs);
        match self.sub {
            Sub::Inbox => self.inbox(ui, &tokens),
            Sub::Compose => self.compose_view(ui, &tokens),
            Sub::Queue => self.queue_view(ui, &tokens),
            Sub::Settings => self.settings_view(ui, &tokens),
        }
    }

    fn enabled(&self) -> bool {
        self.settings["enabled"].as_bool().unwrap_or(false)
    }

    fn paired(&self) -> bool {
        self.status
            .as_ref()
            .map(|s| s["paired"].as_bool().unwrap_or(false))
            .unwrap_or(false)
    }

    fn ready(&self) -> bool {
        self.enabled() && self.paired()
    }

    fn pending_count(&self) -> i64 {
        self.status
            .as_ref()
            .and_then(|s| s["queue"]["pending"].as_i64())
            .unwrap_or(0)
    }

    fn call(&mut self, label: &str, op: &'static str, args: Value) {
        self.calls.start(label, move || hub::call(op, args));
    }

    fn refresh(&mut self) {
        self.last_refresh = Some(Instant::now());
        self.call("status", "mail.status", json!({}));
        if self.ready() {
            self.call("mailboxes", "mail.mailboxes", json!({}));
            self.reload_list();
        }
    }

    fn reload_list(&mut self) {
        let q = self.search.trim().to_string();
        if q.is_empty() {
            let mailbox = self.mailbox.clone();
            self.call(
                "list",
                "mail.list",
                json!({"mailbox": mailbox, "limit": 100}),
            );
        } else {
            self.call("list", "mail.search", json!({"query": q, "limit": 100}));
        }
    }

    fn open_message(&mut self, row: &Row) {
        self.call("get", "mail.get", json!({"id": row.id}));
        self.call("thread", "mail.thread", json!({"thread_id": row.thread_id}));
        self.open = Some(Open {
            row: row.clone(),
            from_addr: String::new(),
            to: String::new(),
            text: "Loading...".into(),
            html_only: false,
            message_id: None,
            attachments: vec![],
            thread: vec![],
        });
    }

    /// Take finished calls and apply them.
    fn pump(&mut self) {
        for (label, result) in self.calls.drain() {
            match (label.as_str(), result) {
                ("status", Ok(v)) => {
                    self.offline_error = None;
                    self.status = Some(v);
                }
                ("status", Err(e)) => self.offline_error = Some(e),
                ("settings", Ok(v)) => {
                    self.node_text = v["node"].as_str().unwrap_or("").to_string();
                    self.service_text = v["service"].as_str().unwrap_or("").to_string();
                    self.direct_text = v["direct_addr"].as_str().unwrap_or("").to_string();
                    self.settings = v;
                    self.last_refresh = None;
                }
                ("mailboxes", Ok(v)) => {
                    self.mailboxes = v
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|m| {
                            Some((
                                m["name"].as_str()?.to_string(),
                                m["unread"].as_i64().unwrap_or(0),
                            ))
                        })
                        .collect();
                }
                ("list", Ok(v)) => {
                    self.rows = v
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Row::parse)
                        .collect();
                }
                ("get", Ok(v)) => self.apply_message(&v),
                ("thread", Ok(v)) => {
                    if let Some(o) = &mut self.open {
                        o.thread = v
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Row::parse)
                            .collect();
                    }
                }
                ("queue", Ok(v)) => self.queue = v["items"].as_array().cloned().unwrap_or_default(),
                ("send", Ok(v)) => {
                    let text = if v["queued"].as_bool().unwrap_or(false) {
                        "The mail server is not reachable, so the message is queued and will be sent when it is."
                    } else {
                        "Sent."
                    };
                    self.note = Some((true, text.into()));
                    self.compose = Compose::default();
                    self.sub = Sub::Inbox;
                    self.last_refresh = None;
                }
                ("action", Ok(_)) | ("flush", Ok(_)) | ("queue-act", Ok(_)) => {
                    self.last_refresh = None;
                    self.call("queue", "mail.queue", json!({}));
                }
                ("attachment", Ok(v)) => {
                    self.note = Some((
                        true,
                        format!(
                            "Saved to {} (it is not opened).",
                            v["saved_to"].as_str().unwrap_or("the app folder")
                        ),
                    ));
                }
                ("pair", Ok(v)) => {
                    self.pair_code.clear();
                    self.note = Some((
                        true,
                        format!(
                            "Paired as {}.",
                            v["account"].as_str().unwrap_or("your account")
                        ),
                    ));
                    self.last_refresh = None;
                }
                ("token", Ok(v)) => {
                    self.token_text.clear();
                    self.note = Some((
                        true,
                        format!(
                            "Token accepted for {}.",
                            v["account"].as_str().unwrap_or("your account")
                        ),
                    ));
                    self.last_refresh = None;
                }
                ("unpair", Ok(_)) => {
                    self.note = Some((
                        true,
                        "Unpaired. The token is forgotten on this device.".into(),
                    ));
                    self.rows.clear();
                    self.open = None;
                    self.last_refresh = None;
                }
                ("setting", Ok(v)) => {
                    self.settings = v;
                    self.last_refresh = None;
                }
                (_, Err(e)) => {
                    self.note = Some((false, e));
                }
                _ => {}
            }
        }
    }

    fn apply_message(&mut self, v: &Value) {
        let Some(o) = &mut self.open else { return };
        let view = &v["view"];
        o.text = view["text"].as_str().unwrap_or("").to_string();
        o.html_only = view["html_only"].as_bool().unwrap_or(false);
        o.message_id = view["message_id"].as_str().map(str::to_string);
        o.from_addr = v["summary"]["from_addr"].as_str().unwrap_or("").to_string();
        o.to = v["summary"]["to"].as_str().unwrap_or("").to_string();
        o.attachments = view["attachments"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| {
                (
                    a["index"].as_i64().unwrap_or(0),
                    a["name"].as_str().unwrap_or("attachment").to_string(),
                    a["content_type"].as_str().unwrap_or("").to_string(),
                    a["size"].as_i64().unwrap_or(0),
                )
            })
            .collect();
        o.row.unread = false;
        let id = o.row.id;
        if let Some(r) = self.rows.iter_mut().find(|r| r.id == id) {
            r.unread = false;
        }
    }

    fn status_line(&mut self, ui: &mut egui::Ui, tokens: &DesignTokens) {
        let (text, color, fix) = if let Some(e) = &self.offline_error {
            (
                format!("TransferDaemon is not reachable: {e}"),
                tokens.palette.warning,
                false,
            )
        } else if self.settings.is_null() {
            (
                "Loading...".to_string(),
                tokens.palette.text_secondary,
                false,
            )
        } else if !self.enabled() {
            (
                "Mail and SMS are off. Turn them on in Settings.".to_string(),
                tokens.palette.text_secondary,
                true,
            )
        } else if !self.paired() {
            (
                "Not paired with a mail server yet. Pair in Settings.".to_string(),
                tokens.palette.text_secondary,
                true,
            )
        } else {
            match self.status.as_ref().and_then(|s| s["online"].as_bool()) {
                Some(false) => {
                    let why = self
                        .status
                        .as_ref()
                        .and_then(|s| s["last_error"].as_str())
                        .unwrap_or("")
                        .to_string();
                    (
                        format!("Server not reachable ({why}). Sends are queued."),
                        tokens.palette.warning,
                        false,
                    )
                }
                _ => {
                    let who = self
                        .status
                        .as_ref()
                        .and_then(|s| s["account"].as_str())
                        .unwrap_or("")
                        .to_string();
                    let text = if who.is_empty() {
                        "Connected.".to_string()
                    } else {
                        format!("Connected as {who}.")
                    };
                    (text, tokens.palette.text_secondary, false)
                }
            }
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(text).size(12.0).color(color));
            if fix && ui.small_button("Open Settings").clicked() {
                self.sub = Sub::Settings;
            }
        });
    }

    // ---- inbox ------------------------------------------------------------

    fn inbox(&mut self, ui: &mut egui::Ui, tokens: &DesignTokens) {
        if !self.ready() {
            return;
        }
        ui.horizontal(|ui| {
            let mut changed = false;
            egui::ComboBox::from_id_source("mail_mailbox")
                .selected_text(self.mailbox.clone())
                .show_ui(ui, |ui| {
                    let boxes = if self.mailboxes.is_empty() {
                        vec![("INBOX".to_string(), 0)]
                    } else {
                        self.mailboxes.clone()
                    };
                    for (name, unread) in boxes {
                        let label = if unread > 0 {
                            format!("{name} ({unread})")
                        } else {
                            name.clone()
                        };
                        if ui
                            .selectable_value(&mut self.mailbox, name, label)
                            .clicked()
                        {
                            changed = true;
                        }
                    }
                });
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Search (from: subject: is:unread has:attachment)")
                    .desired_width(260.0),
            );
            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                changed = true;
            }
            if ui.button("Search").clicked() {
                changed = true;
            }
            if !self.search.is_empty() && ui.button("Clear").clicked() {
                self.search.clear();
                changed = true;
            }
            if ui.button("Refresh").clicked() {
                self.refresh();
            }
            if changed {
                self.open = None;
                self.reload_list();
            }
        });
        ui.add_space(tokens.spacing.xs);
        let wide = ui.available_width() > 720.0;
        let height = ui.available_height();
        if wide {
            ui.horizontal_top(|ui| {
                let list_w = (ui.available_width() * 0.42).clamp(260.0, 420.0);
                ui.allocate_ui(egui::vec2(list_w, height), |ui| {
                    self.list(ui, tokens, height)
                });
                ui.separator();
                ui.allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
                    self.reader(ui, tokens, height)
                });
            });
        } else if self.open.is_some() {
            if ui.button("< Back to the list").clicked() {
                self.open = None;
            }
            self.reader(ui, tokens, height - 30.0);
        } else {
            self.list(ui, tokens, height);
        }
    }

    fn list(&mut self, ui: &mut egui::Ui, tokens: &DesignTokens, height: f32) {
        let mut to_open: Option<Row> = None;
        ScrollArea::vertical()
            .id_source("mail_list")
            .max_height(height)
            .show(ui, |ui| {
                if self.rows.is_empty() {
                    ui.label(RichText::new("Nothing here.").color(tokens.palette.text_disabled));
                }
                for r in &self.rows {
                    let selected = self
                        .open
                        .as_ref()
                        .map(|o| o.row.id == r.id)
                        .unwrap_or(false);
                    let fill = if selected {
                        tokens.palette.accent_subtle
                    } else {
                        tokens.palette.surface
                    };
                    let resp = design::card_frame(tokens)
                        .fill(fill)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let name = RichText::new(&r.from)
                                    .size(13.0)
                                    .color(tokens.palette.text_primary);
                                ui.label(if r.unread { name.strong() } else { name });
                                if r.attachments {
                                    ui.label(RichText::new("📎").size(12.0));
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let when = fmt_time(r.date);
                                        ui.label(
                                            RichText::new(when.get(..10).unwrap_or(""))
                                                .size(11.0)
                                                .color(tokens.palette.text_disabled),
                                        );
                                    },
                                );
                            });
                            let subject = RichText::new(&r.subject)
                                .size(13.0)
                                .color(tokens.palette.text_primary);
                            ui.label(if r.unread { subject.strong() } else { subject });
                            ui.label(
                                RichText::new(r.preview.chars().take(90).collect::<String>())
                                    .size(11.0)
                                    .color(tokens.palette.text_secondary),
                            );
                        })
                        .response
                        .interact(egui::Sense::click());
                    if resp.clicked() {
                        to_open = Some(r.clone());
                    }
                }
            });
        if let Some(r) = to_open {
            self.open_message(&r);
        }
    }

    fn reader(&mut self, ui: &mut egui::Ui, tokens: &DesignTokens, height: f32) {
        let Some(o) = &self.open else {
            ui.label(RichText::new("Select a message.").color(tokens.palette.text_disabled));
            return;
        };
        let row = o.row.clone();
        let (from_addr, to, text, html_only) = (
            o.from_addr.clone(),
            o.to.clone(),
            o.text.clone(),
            o.html_only,
        );
        let message_id = o.message_id.clone();
        let attachments = o.attachments.clone();
        let thread = o.thread.clone();
        let mut action: Option<&'static str> = None;
        let mut open_other: Option<Row> = None;
        let mut save: Option<(i64, i64)> = None;
        ScrollArea::vertical()
            .id_source("mail_reader")
            .max_height(height)
            .show(ui, |ui| {
                ui.label(
                    RichText::new(&row.subject)
                        .size(17.0)
                        .strong()
                        .color(tokens.palette.text_primary),
                );
                ui.label(
                    RichText::new(format!("From {} <{}>", row.from, from_addr))
                        .size(12.0)
                        .color(tokens.palette.text_secondary),
                );
                ui.label(
                    RichText::new(format!("To {to}    {}", fmt_time(row.date)))
                        .size(12.0)
                        .color(tokens.palette.text_secondary),
                );
                ui.horizontal(|ui| {
                    if ui.button("Reply").clicked() {
                        action = Some("reply");
                    }
                    if ui.button("Mark unread").clicked() {
                        action = Some("unread");
                    }
                    if ui.button("Delete").clicked() {
                        action = Some("delete");
                    }
                });
                if html_only {
                    ui.label(
                        RichText::new("This message is HTML only. It is shown as plain text; images and links are not loaded.")
                            .size(11.0)
                            .color(tokens.palette.warning),
                    );
                }
                ui.add_space(tokens.spacing.xs);
                design::card_frame(tokens).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(&text)
                            .size(13.0)
                            .color(tokens.palette.text_primary),
                    );
                });
                for (n, name, ct, size) in &attachments {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("📎 {name}  ({ct}, {} KB)", (size + 1023) / 1024))
                                .size(12.0)
                                .color(tokens.palette.text_secondary),
                        );
                        if ui.small_button("Save").clicked() {
                            save = Some((row.id, *n));
                        }
                    });
                }
                if thread.len() > 1 {
                    ui.add_space(tokens.spacing.sm);
                    ui.label(
                        RichText::new(format!("Conversation ({} messages)", thread.len()))
                            .size(13.0)
                            .strong()
                            .color(tokens.palette.text_primary),
                    );
                    for t in &thread {
                        let here = t.id == row.id;
                        let when = fmt_time(t.date);
                        let label = format!(
                            "{}  {}  {}",
                            when.get(..16).unwrap_or(""),
                            t.from,
                            t.subject
                        );
                        if ui.selectable_label(here, label).clicked() && !here {
                            open_other = Some(t.clone());
                        }
                    }
                }
            });
        if let Some((id, n)) = save {
            self.call("attachment", "mail.attachment", json!({"id": id, "n": n}));
        }
        if let Some(t) = open_other {
            self.open_message(&t);
        }
        match action {
            Some("reply") => {
                self.compose = Compose {
                    to: from_addr,
                    cc: String::new(),
                    subject: reply_subject(&row.subject),
                    body: reply_text(&row.from, &fmt_time(row.date), &text),
                    in_reply_to: message_id,
                };
                self.sub = Sub::Compose;
            }
            Some("unread") => {
                self.call(
                    "action",
                    "mail.mark",
                    json!({"id": row.id, "remove": ["\\Seen"]}),
                );
                self.open = None;
            }
            Some("delete") => {
                self.call("action", "mail.delete", json!({"id": row.id}));
                self.open = None;
            }
            _ => {}
        }
    }

    // ---- compose ----------------------------------------------------------

    fn compose_view(&mut self, ui: &mut egui::Ui, tokens: &DesignTokens) {
        if !self.ready() {
            return;
        }
        design::card_frame(tokens).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("To").size(12.0).color(tokens.palette.text_secondary));
            ui.add(
                egui::TextEdit::singleline(&mut self.compose.to)
                    .hint_text("name@example.org, another@example.org")
                    .desired_width(f32::INFINITY),
            );
            ui.label(RichText::new("Cc").size(12.0).color(tokens.palette.text_secondary));
            ui.add(egui::TextEdit::singleline(&mut self.compose.cc).desired_width(f32::INFINITY));
            ui.label(
                RichText::new("Subject")
                    .size(12.0)
                    .color(tokens.palette.text_secondary),
            );
            ui.add(
                egui::TextEdit::singleline(&mut self.compose.subject).desired_width(f32::INFINITY),
            );
            ui.add(
                egui::TextEdit::multiline(&mut self.compose.body)
                    .desired_rows(12)
                    .desired_width(f32::INFINITY)
                    .hint_text("Write your message"),
            );
            let to = split_addresses(&self.compose.to);
            let cc = split_addresses(&self.compose.cc);
            let valid = addresses_look_valid(&to) && (cc.is_empty() || addresses_look_valid(&cc));
            if !self.compose.to.trim().is_empty() && !valid {
                ui.label(
                    RichText::new("One of the addresses does not look right.")
                        .size(12.0)
                        .color(tokens.palette.warning),
                );
            }
            ui.horizontal(|ui| {
                let busy = self.calls.busy("send");
                if ui
                    .add_enabled(valid && !busy, egui::Button::new("Send"))
                    .clicked()
                {
                    let mut args = json!({"to": to, "subject": self.compose.subject, "text": self.compose.body, "undo_secs": 10});
                    if !cc.is_empty() {
                        args["cc"] = json!(cc);
                    }
                    if let Some(r) = &self.compose.in_reply_to {
                        args["in_reply_to"] = json!(r);
                    }
                    self.call("send", "mail.send", args);
                }
                if ui.button("Discard").clicked() {
                    self.compose = Compose::default();
                }
                if busy {
                    ui.spinner();
                }
            });
            ui.label(
                RichText::new("The server holds a sent message for 10 seconds so it can be undone. If the server is not reachable the message is queued.")
                    .size(11.0)
                    .color(tokens.palette.text_disabled),
            );
        });
    }

    // ---- queue ------------------------------------------------------------

    fn queue_view(&mut self, ui: &mut egui::Ui, tokens: &DesignTokens) {
        ui.horizontal(|ui| {
            if ui.button("Try now").clicked() {
                self.call("flush", "mail.flush", json!({}));
            }
            if ui.button("Refresh").clicked() {
                self.call("queue", "mail.queue", json!({}));
            }
        });
        if self.queue.is_empty() {
            ui.label(
                RichText::new("Nothing is waiting to be sent.").color(tokens.palette.text_disabled),
            );
        }
        let mut act: Option<(&'static str, String)> = None;
        for item in &self.queue {
            let id = item["id"].as_str().unwrap_or("").to_string();
            design::card_frame(tokens).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let to = item["to"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                let what = if item["kind"] == "sms" {
                    "Text"
                } else {
                    "Mail"
                };
                ui.label(
                    RichText::new(format!("{what} to {to}"))
                        .strong()
                        .color(tokens.palette.text_primary),
                );
                let subject = item["subject"]
                    .as_str()
                    .or(item["preview"].as_str())
                    .unwrap_or("");
                ui.label(
                    RichText::new(subject)
                        .size(12.0)
                        .color(tokens.palette.text_secondary),
                );
                let state = item["state"].as_str().unwrap_or("");
                if state == "failed" {
                    ui.label(
                        RichText::new(format!(
                            "The server refused it: {}",
                            item["error"].as_str().unwrap_or("")
                        ))
                        .size(12.0)
                        .color(tokens.palette.error),
                    );
                } else {
                    ui.label(
                        RichText::new(format!(
                            "Waiting for the server. Attempts: {}",
                            item["attempts"]
                        ))
                        .size(12.0)
                        .color(tokens.palette.text_disabled),
                    );
                }
                ui.horizontal(|ui| {
                    let retry = if state == "failed" {
                        "Retry"
                    } else {
                        "Send now"
                    };
                    if ui.small_button(retry).clicked() {
                        act = Some(("mail.queue_retry", id.clone()));
                    }
                    if ui.small_button("Discard").clicked() {
                        act = Some(("mail.queue_discard", id.clone()));
                    }
                });
            });
        }
        if let Some((op, id)) = act {
            self.call("queue-act", op, json!({"id": id}));
        }
    }

    // ---- settings ---------------------------------------------------------

    fn set(&mut self, patch: Value) {
        self.call("setting", "mail.settings_set", patch);
    }

    fn settings_view(&mut self, ui: &mut egui::Ui, tokens: &DesignTokens) {
        if self.settings.is_null() {
            ui.label("Loading...");
            return;
        }
        ScrollArea::vertical()
            .id_source("mail_settings")
            .show(ui, |ui| {
                design::card_frame(tokens).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("Mail and SMS")
                            .strong()
                            .color(tokens.palette.text_primary),
                    );
                    self.toggle(
                        ui,
                        "enabled",
                        "Turn on mail and SMS",
                        "Off: nothing connects, syncs or sends.",
                    );
                    ui.horizontal(|ui| {
                        ui.label("Reach the server");
                        let mode = self.settings["mode"].as_str().unwrap_or("overlay").to_string();
                        if ui
                            .selectable_label(mode == "overlay", "Through the overlay")
                            .clicked()
                            && mode != "overlay"
                        {
                            self.set(json!({"mode": "overlay"}));
                        }
                        if ui
                            .selectable_label(mode == "direct", "On this computer")
                            .clicked()
                            && mode != "direct"
                        {
                            self.set(json!({"mode": "direct"}));
                        }
                    });
                    if self.settings["mode"] == "direct" {
                        ui.horizontal(|ui| {
                            ui.label("Address");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.direct_text).desired_width(180.0),
                            );
                            if ui.button("Apply").clicked() {
                                let v = self.direct_text.clone();
                                self.set(json!({"direct_addr": v}));
                            }
                        });
                        ui.label(
                            RichText::new("Must be an address on this computer (127.0.0.1:8480). A server on another machine is reached through the overlay.")
                                .size(11.0)
                                .color(tokens.palette.text_disabled),
                        );
                    } else {
                        ui.horizontal(|ui| {
                            ui.label("Paired node");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.node_text)
                                    .hint_text("the name you gave it")
                                    .desired_width(180.0),
                            );
                            ui.label("Service");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.service_text).desired_width(120.0),
                            );
                            if ui.button("Apply").clicked() {
                                let (n, s) = (self.node_text.clone(), self.service_text.clone());
                                self.set(json!({"node": n, "service": s}));
                            }
                        });
                        ui.label(
                            RichText::new("Pair the node first (Network, overlay invite), then run `transferd-cli overlay expose mailstack 127.0.0.1:8480` on it. No port is opened on any router.")
                                .size(11.0)
                                .color(tokens.palette.text_disabled),
                        );
                    }
                });
                ui.add_space(tokens.spacing.xs);
                design::card_frame(tokens).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("Sign in")
                            .strong()
                            .color(tokens.palette.text_primary),
                    );
                    if self.paired() {
                        let who = self
                            .status
                            .as_ref()
                            .and_then(|s| s["account"].as_str())
                            .unwrap_or("your account")
                            .to_string();
                        ui.label(format!("Paired as {who}. The token is kept sealed on this device."));
                        if ui.button("Unpair this device").clicked() {
                            self.call("unpair", "mail.unpair", json!({}));
                        }
                    } else {
                        ui.label("Make a pairing code on the server (pair.code in its web client or API) and enter it here. It works once, for 15 minutes.");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.pair_code)
                                    .hint_text("pairing code")
                                    .desired_width(180.0),
                            );
                            let ok = !self.pair_code.trim().is_empty() && !self.calls.busy("pair");
                            if ui.add_enabled(ok, egui::Button::new("Pair")).clicked() {
                                let code = self.pair_code.clone();
                                self.call(
                                    "pair",
                                    "mail.pair",
                                    json!({"code": code, "name": "TransferDaemon"}),
                                );
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.token_text)
                                    .password(true)
                                    .hint_text("or paste an API token")
                                    .desired_width(260.0),
                            );
                            let ok = !self.token_text.trim().is_empty() && !self.calls.busy("token");
                            if ui.add_enabled(ok, egui::Button::new("Use token")).clicked() {
                                let t = self.token_text.clone();
                                self.call("token", "mail.set_token", json!({"token": t}));
                            }
                        });
                    }
                    self.toggle(
                        ui,
                        "pevv_sign_in",
                        "Sign in with PEVV ID (not available yet)",
                        "Reserved: the switch is kept, but pairing codes and tokens are the only ways in for now.",
                    );
                });
                ui.add_space(tokens.spacing.xs);
                design::card_frame(tokens).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("Sync and notifications")
                            .strong()
                            .color(tokens.palette.text_primary),
                    );
                    self.toggle(ui, "sync_mail", "Sync mail", "Check for new mail in the background.");
                    self.toggle(ui, "sync_sms", "Sync text messages", "Check for new texts in the background.");
                    self.toggle(ui, "notify_mail", "Notify me of new mail", "A desktop notification for each new message.");
                    self.toggle(ui, "notify_sms", "Notify me of new texts", "A desktop notification for each new text.");
                    let mut secs = self.settings["poll_secs"].as_u64().unwrap_or(30);
                    ui.horizontal(|ui| {
                        ui.label("Check every");
                        let r = ui.add(egui::DragValue::new(&mut secs).range(5..=600).suffix(" s"));
                        if r.drag_stopped() || (r.changed() && !r.dragged()) {
                            self.set(json!({"poll_secs": secs}));
                        }
                    });
                    self.toggle(
                        ui,
                        "offline_queue",
                        "Keep sends when the server is away",
                        "Queue mail and texts and send them when the server is reachable. Off: a send fails at once.",
                    );
                    let mut mb = self.settings["max_download_mb"].as_u64().unwrap_or(25);
                    ui.horizontal(|ui| {
                        ui.label("Largest attachment to download");
                        let r = ui.add(egui::DragValue::new(&mut mb).range(1..=100).suffix(" MB"));
                        if r.drag_stopped() || (r.changed() && !r.dragged()) {
                            self.set(json!({"max_download_mb": mb}));
                        }
                    });
                });
                ui.label(
                    RichText::new("Mail is shown as plain text. Images and links in messages are never loaded or opened.")
                        .size(11.0)
                        .color(tokens.palette.text_disabled),
                );
            });
    }

    /// A checkbox bound to a boolean setting: changing it saves it at once.
    fn toggle(&mut self, ui: &mut egui::Ui, key: &'static str, label: &str, hint: &str) {
        let mut on = self.settings[key].as_bool().unwrap_or(false);
        let r = ui.checkbox(&mut on, label).on_hover_text(hint);
        if r.changed() {
            self.set(json!({ key: on }));
        }
    }
}

/// Watches for new mail and texts and says what is new, whichever page is open. Keep one for the whole window and
/// call [`MailWatch::poll`] each frame.
#[derive(Default)]
pub struct MailWatch {
    calls: Calls<Reply>,
    last_seq: u64,
    last_poll: Option<Instant>,
    started: bool,
}

impl MailWatch {
    /// Notices to show now, as `(title, detail)`.
    pub fn poll(&mut self, ctx: &egui::Context) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (_, result) in self.calls.drain() {
            if let Ok(reply) = result {
                out.extend(self.take(&reply));
            }
        }
        let due = self
            .last_poll
            .map(|t| t.elapsed() >= WATCH_EVERY)
            .unwrap_or(true);
        if due && !self.calls.busy("notices") {
            self.last_poll = Some(Instant::now());
            let since = self.last_seq;
            self.calls.start("notices", move || {
                hub::call("mail.notices", json!({"since_seq": since}))
            });
        }
        ctx.request_repaint_after(WATCH_EVERY);
        out
    }

    fn take(&mut self, reply: &Value) -> Vec<(String, String)> {
        let last = reply["last_seq"].as_u64().unwrap_or(0);
        let first = !self.started;
        self.started = true;
        // A daemon that started its numbering again, or the window's first look: do not replay old notices.
        if first || last < self.last_seq {
            self.last_seq = last;
            return vec![];
        }
        self.last_seq = last;
        reply["notices"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|n| {
                let kind = if n["kind"] == "sms" {
                    "New text"
                } else {
                    "New mail"
                };
                (
                    format!("{kind} from {}", n["title"].as_str().unwrap_or("")),
                    n["body"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_list_entry_is_read_with_its_unread_state() {
        let r = Row::parse(&json!({"id": 4, "thread_id": 2, "flags": ["\\Flagged"], "subject": "", "from_name": "", "from_addr": "a@b.c", "date": 100, "has_attachments": true})).unwrap();
        assert_eq!(
            (r.from.as_str(), r.subject.as_str(), r.unread, r.attachments),
            ("a@b.c", "(no subject)", true, true)
        );
        let read = Row::parse(&json!({"id": 5, "flags": ["\\Seen"], "from_name": "Ann"})).unwrap();
        assert!(!read.unread);
        assert_eq!(read.from, "Ann");
        assert!(Row::parse(&json!({"subject": "no id"})).is_none());
    }

    #[test]
    fn address_boxes_split_and_validate() {
        assert_eq!(
            split_addresses("a@x.org, b@y.org;\n c@z.org ,"),
            vec!["a@x.org", "b@y.org", "c@z.org"]
        );
        assert!(addresses_look_valid(&split_addresses("a@x.org, b@y.org")));
        for bad in ["", "plain", "a@b", "@x.org", "a@b@c.org", "a b@x.org"] {
            assert!(!addresses_look_valid(&split_addresses(bad)), "{bad}");
        }
    }

    #[test]
    fn a_reply_quotes_and_keeps_one_re() {
        assert_eq!(reply_subject("Lunch"), "Re: Lunch");
        assert_eq!(reply_subject("RE: Lunch"), "RE: Lunch");
        assert_eq!(reply_subject("é"), "Re: é");
        let t = reply_text("Ann", "2026-12-13", "line1\nline2");
        assert!(t.contains("> line1\n> line2\n") && t.contains("Ann wrote"));
    }

    #[test]
    fn the_watch_skips_the_backlog_and_then_reports_each_notice_once() {
        let mut w = MailWatch::default();
        let old = json!({"notices": [{"seq": 1, "kind": "mail", "title": "Old", "body": "x"}], "last_seq": 1});
        assert!(
            w.take(&old).is_empty(),
            "the first look only learns where things stand"
        );
        let new = json!({"notices": [{"seq": 2, "kind": "sms", "title": "+1555", "body": "hi"}], "last_seq": 2});
        let got = w.take(&new);
        assert_eq!(
            got,
            vec![("New text from +1555".to_string(), "hi".to_string())]
        );
        assert!(w.take(&json!({"notices": [], "last_seq": 2})).is_empty());
        // The daemon restarted: numbering starts again, nothing is replayed.
        assert!(w
            .take(&json!({"notices": [{"seq": 1, "kind": "mail", "title": "A", "body": "b"}], "last_seq": 1}))
            .is_empty());
        assert_eq!(
            w.take(&json!({"notices": [{"seq": 2, "kind": "mail", "title": "B", "body": "c"}], "last_seq": 2}))
                .len(),
            1
        );
    }

    #[test]
    fn times_show_as_dates() {
        assert_eq!(fmt_time(0), "");
        assert!(fmt_time(1_700_000_000).starts_with("2023-11-14"));
    }
}
