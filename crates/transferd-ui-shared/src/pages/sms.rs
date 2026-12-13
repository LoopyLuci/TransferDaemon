//! SMS: conversations, a conversation's messages with their delivery state, and a compose bar with the segment
//! counter. Texts go through the owner's own phones (SMS gateways) attached to the mail server; the settings that
//! apply (sync, notifications, offline queue) are on the Mail page's Settings tab.
//!
//! Messages are shown as plain text and nothing in them is clickable.

use crate::design::{self, DesignTokens};
use crate::hub::{self, Calls};
use crate::pages::mail::fmt_time;
use egui::{RichText, ScrollArea};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const REFRESH_EVERY: Duration = Duration::from_secs(10);

type Reply = Result<Value, String>;

/// One conversation in the list.
#[derive(Clone, Debug, PartialEq)]
pub struct Thread {
    pub id: i64,
    pub who: String,
    pub snippet: String,
    pub last_ts: i64,
    pub unread: i64,
}

impl Thread {
    pub fn parse(v: &Value) -> Option<Thread> {
        let who: Vec<&str> = v["participants"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str())
            .collect();
        Some(Thread {
            id: v["id"].as_i64()?,
            who: if who.is_empty() {
                "(unknown)".into()
            } else {
                who.join(", ")
            },
            snippet: v["snippet"].as_str().unwrap_or("").to_string(),
            last_ts: v["last_ts"].as_i64().unwrap_or(0),
            unread: v["unread"].as_i64().unwrap_or(0),
        })
    }
}

/// One message in a conversation.
#[derive(Clone, Debug, PartialEq)]
pub struct Msg {
    pub outgoing: bool,
    pub body: String,
    pub state: String,
    pub error: String,
    pub ts: i64,
}

impl Msg {
    pub fn parse(v: &Value) -> Msg {
        Msg {
            outgoing: v["direction"] == "out",
            body: v["body"].as_str().unwrap_or("").to_string(),
            state: v["state"].as_str().unwrap_or("").to_string(),
            error: v["error"].as_str().unwrap_or("").to_string(),
            ts: v["created"].as_i64().unwrap_or(0),
        }
    }

    /// What the delivery state means to a person.
    pub fn state_text(&self) -> String {
        match self.state.as_str() {
            "queued" => "Waiting for a phone".into(),
            "sending" => "Sending".into(),
            "sent" => "Sent".into(),
            "delivered" => "Delivered".into(),
            "failed" if self.error.is_empty() => "Failed".into(),
            "failed" => format!("Failed: {}", self.error),
            _ => String::new(),
        }
    }
}

/// Split a recipient box into phone numbers, dropping empties.
pub fn split_numbers(s: &str) -> Vec<String> {
    s.split([',', ';', '\n'])
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether every entry looks like a phone number: optional `+`, then 5 to 15 digits (spaces, dashes, brackets
/// allowed). The server normalises and checks for real.
pub fn numbers_look_valid(list: &[String]) -> bool {
    !list.is_empty()
        && list.len() <= 20
        && list.iter().all(|n| {
            let digits = n.chars().filter(|c| c.is_ascii_digit()).count();
            (5..=15).contains(&digits)
                && n.chars()
                    .enumerate()
                    .all(|(i, c)| c.is_ascii_digit() || " -().".contains(c) || (c == '+' && i == 0))
        })
}

#[derive(Default)]
pub struct SmsPage {
    calls: Calls<Reply>,
    threads: Vec<Thread>,
    selected: Option<i64>,
    messages: Vec<Msg>,
    gateways: Vec<Value>,
    new_to: String,
    composing_new: bool,
    body: String,
    note: Option<(bool, String)>,
    error: Option<String>,
    last_refresh: Option<Instant>,
    settled: bool,
}

impl SmsPage {
    pub fn show(&mut self, ui: &mut egui::Ui) {
        let tokens = DesignTokens::current();
        self.pump();
        if self
            .last_refresh
            .map(|t| t.elapsed() >= REFRESH_EVERY)
            .unwrap_or(true)
        {
            self.refresh();
        }
        ui.ctx().request_repaint_after(Duration::from_secs(2));

        ui.add_space(tokens.spacing.sm);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("SMS")
                    .size(20.0)
                    .strong()
                    .color(tokens.palette.text_primary),
            );
            if ui.button("New conversation").clicked() {
                self.composing_new = true;
                self.selected = None;
                self.messages.clear();
            }
            if ui.button("Refresh").clicked() {
                self.refresh();
            }
        });
        if let Some(e) = &self.error {
            ui.label(RichText::new(e).size(12.0).color(tokens.palette.warning));
        } else if self.settled {
            self.gateway_line(ui, &tokens);
        }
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

        let wide = ui.available_width() > 640.0;
        let height = ui.available_height();
        if wide {
            ui.horizontal_top(|ui| {
                let list_w = (ui.available_width() * 0.38).clamp(220.0, 360.0);
                ui.allocate_ui(egui::vec2(list_w, height), |ui| {
                    self.thread_list(ui, &tokens, height)
                });
                ui.separator();
                ui.allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
                    self.conversation(ui, &tokens, height)
                });
            });
        } else if self.selected.is_some() || self.composing_new {
            if ui.button("< Back to conversations").clicked() {
                self.selected = None;
                self.composing_new = false;
            }
            self.conversation(ui, &tokens, height - 30.0);
        } else {
            self.thread_list(ui, &tokens, height);
        }
    }

    fn call(&mut self, label: &str, op: &'static str, args: Value) {
        self.calls.start(label, move || hub::call(op, args));
    }

    fn refresh(&mut self) {
        self.last_refresh = Some(Instant::now());
        self.call("threads", "mail.sms_threads", json!({"limit": 100}));
        self.call("gateways", "mail.sms_gateways", json!({}));
        if let Some(id) = self.selected {
            // peek: a poll must not mark a conversation read that is only on screen in the background.
            self.call("thread", "mail.sms_thread", json!({"id": id, "peek": true}));
        }
    }

    fn pump(&mut self) {
        for (label, result) in self.calls.drain() {
            match (label.as_str(), result) {
                ("threads", Ok(v)) => {
                    self.error = None;
                    self.threads = v
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Thread::parse)
                        .collect();
                }
                ("threads", Err(e)) => self.error = Some(e),
                ("gateways", Ok(v)) => {
                    self.settled = true;
                    self.gateways = v.as_array().cloned().unwrap_or_default();
                }
                ("thread", Ok(v)) => {
                    self.messages = v.as_array().into_iter().flatten().map(Msg::parse).collect();
                }
                ("send", Ok(v)) => {
                    let text = if v["queued"].as_bool().unwrap_or(false) {
                        "The server is not reachable, so the text is queued and will be sent when it is."
                    } else {
                        "Queued for your phone."
                    };
                    self.note = Some((true, text.into()));
                    self.body.clear();
                    if self.composing_new {
                        self.composing_new = false;
                        self.new_to.clear();
                        if let Some(id) = v["thread_id"].as_i64() {
                            self.selected = Some(id);
                        }
                    }
                    self.last_refresh = None;
                }
                (_, Err(e)) => self.note = Some((false, e)),
                _ => {}
            }
        }
    }

    fn gateway_line(&self, ui: &mut egui::Ui, tokens: &DesignTokens) {
        let live: Vec<&Value> = self
            .gateways
            .iter()
            .filter(|g| g["revoked"] != true && !g["last_seen"].is_null())
            .collect();
        let text = if live.is_empty() {
            "No phone is connected to send texts. They wait until one is.".to_string()
        } else {
            let lines: usize = live
                .iter()
                .map(|g| g["lines"].as_array().map(Vec::len).unwrap_or(0))
                .sum();
            format!("{} phone(s) connected, {} SIM line(s).", live.len(), lines)
        };
        ui.label(
            RichText::new(text)
                .size(12.0)
                .color(tokens.palette.text_secondary),
        );
    }

    fn thread_list(&mut self, ui: &mut egui::Ui, tokens: &DesignTokens, height: f32) {
        let mut pick: Option<i64> = None;
        ScrollArea::vertical()
            .id_source("sms_threads")
            .max_height(height)
            .show(ui, |ui| {
                if self.threads.is_empty() {
                    ui.label(
                        RichText::new("No conversations yet.").color(tokens.palette.text_disabled),
                    );
                }
                for t in &self.threads {
                    let fill = if self.selected == Some(t.id) {
                        tokens.palette.accent_subtle
                    } else {
                        tokens.palette.surface
                    };
                    let resp = design::card_frame(tokens)
                        .fill(fill)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let who = RichText::new(&t.who)
                                    .size(13.0)
                                    .color(tokens.palette.text_primary);
                                ui.label(if t.unread > 0 { who.strong() } else { who });
                                if t.unread > 0 {
                                    ui.label(
                                        RichText::new(format!("({})", t.unread))
                                            .size(12.0)
                                            .color(tokens.palette.accent),
                                    );
                                }
                            });
                            ui.label(
                                RichText::new(t.snippet.chars().take(80).collect::<String>())
                                    .size(11.0)
                                    .color(tokens.palette.text_secondary),
                            );
                            ui.label(
                                RichText::new(fmt_time(t.last_ts))
                                    .size(10.0)
                                    .color(tokens.palette.text_disabled),
                            );
                        })
                        .response
                        .interact(egui::Sense::click());
                    if resp.clicked() {
                        pick = Some(t.id);
                    }
                }
            });
        if let Some(id) = pick {
            self.selected = Some(id);
            self.composing_new = false;
            self.messages.clear();
            // Opening a conversation reads it.
            self.call("thread", "mail.sms_thread", json!({"id": id}));
            if let Some(t) = self.threads.iter_mut().find(|t| t.id == id) {
                t.unread = 0;
            }
        }
    }

    fn conversation(&mut self, ui: &mut egui::Ui, tokens: &DesignTokens, height: f32) {
        if self.selected.is_none() && !self.composing_new {
            ui.label(RichText::new("Select a conversation.").color(tokens.palette.text_disabled));
            return;
        }
        let title = if self.composing_new {
            "New conversation".to_string()
        } else {
            self.threads
                .iter()
                .find(|t| Some(t.id) == self.selected)
                .map(|t| t.who.clone())
                .unwrap_or_default()
        };
        ui.label(
            RichText::new(title)
                .size(16.0)
                .strong()
                .color(tokens.palette.text_primary),
        );
        let mut to: Vec<String> = vec![];
        if self.composing_new {
            ui.add(
                egui::TextEdit::singleline(&mut self.new_to)
                    .hint_text(
                        "Phone number(s), e.g. +15550100, +15550101 (several makes a group text)",
                    )
                    .desired_width(f32::INFINITY),
            );
            to = split_numbers(&self.new_to);
        } else if let Some(t) = self.threads.iter().find(|t| Some(t.id) == self.selected) {
            to = split_numbers(&t.who);
        }
        let reserve = 110.0;
        ScrollArea::vertical()
            .id_source("sms_messages")
            .max_height((height - reserve).max(120.0))
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for m in &self.messages {
                    let (align, fill) = if m.outgoing {
                        (egui::Align::Max, tokens.palette.accent_subtle)
                    } else {
                        (egui::Align::Min, tokens.palette.surface)
                    };
                    ui.with_layout(egui::Layout::top_down(align), |ui| {
                        egui::Frame::none()
                            .fill(fill)
                            .rounding(10.0)
                            .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                            .show(ui, |ui| {
                                ui.set_max_width(ui.available_width() * 0.8);
                                ui.label(
                                    RichText::new(&m.body)
                                        .size(13.0)
                                        .color(tokens.palette.text_primary),
                                );
                                let mut meta = fmt_time(m.ts);
                                if m.outgoing {
                                    let s = m.state_text();
                                    if !s.is_empty() {
                                        meta = format!("{meta}  {s}");
                                    }
                                }
                                let color = if m.state == "failed" {
                                    tokens.palette.error
                                } else {
                                    tokens.palette.text_disabled
                                };
                                ui.label(RichText::new(meta).size(10.0).color(color));
                            });
                    });
                }
            });
        ui.add_space(tokens.spacing.xs);
        ui.add(
            egui::TextEdit::multiline(&mut self.body)
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .hint_text("Write a text"),
        );
        let seg = transferd_mail::sms::segments(&self.body);
        ui.horizontal(|ui| {
            let valid = numbers_look_valid(&to) && !self.body.trim().is_empty();
            let busy = self.calls.busy("send");
            if ui
                .add_enabled(valid && !busy, egui::Button::new("Send"))
                .clicked()
            {
                let args = json!({"to": to, "body": self.body});
                self.call("send", "mail.sms_send", args);
            }
            let kind = if seg.encoding == "ucs2" {
                "Unicode (70 per part)"
            } else {
                "standard (160 per part)"
            };
            ui.label(
                RichText::new(format!(
                    "{} character(s), {} part(s), {kind}",
                    seg.units, seg.parts
                ))
                .size(11.0)
                .color(tokens.palette.text_disabled),
            );
            if busy {
                ui.spinner();
            }
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_conversation_and_a_message_are_read_from_the_server_shape() {
        let t = Thread::parse(&json!({"id": 3, "participants": ["+1555", "+1556"], "last_ts": 9, "snippet": "hi", "unread": 2})).unwrap();
        assert_eq!((t.who.as_str(), t.unread), ("+1555, +1556", 2));
        assert!(Thread::parse(&json!({"participants": []})).is_none());
        let m = Msg::parse(
            &json!({"direction": "out", "body": "yo", "state": "failed", "error": "no signal", "created": 5}),
        );
        assert!(m.outgoing);
        assert_eq!(m.state_text(), "Failed: no signal");
        assert_eq!(
            Msg::parse(&json!({"direction": "in", "state": "received"})).state_text(),
            ""
        );
        assert_eq!(
            Msg::parse(&json!({"direction": "out", "state": "queued"})).state_text(),
            "Waiting for a phone"
        );
    }

    #[test]
    fn phone_numbers_are_checked_loosely_and_groups_are_capped() {
        assert!(numbers_look_valid(&split_numbers(
            "+1 (555) 010-0100, 5550100"
        )));
        for bad in [
            "",
            "abc",
            "+1",
            "55 55",
            "5550100x",
            "++15550100",
            "1+5550100",
        ] {
            assert!(!numbers_look_valid(&split_numbers(bad)), "{bad}");
        }
        let many: Vec<String> = (0..21).map(|i| format!("+155501{i:04}")).collect();
        assert!(!numbers_look_valid(&many));
    }
}
