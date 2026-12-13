//! The offline queue: sends that could not be delivered yet. They are kept in a file, so a restart does not lose
//! them, and retried until the server takes them. Each carries a `client_id` the server uses to recognise a repeat,
//! so a send whose answer was lost is not sent twice.

use crate::error::{MailError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;

/// Most items the queue holds.
pub const MAX_ITEMS: usize = 500;
/// Largest queue file, in bytes (attachments travel inside it).
pub const MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    /// `mail` or `sms`.
    pub kind: String,
    /// The server operation's arguments, `client_id` included.
    pub args: Value,
    pub created: u64,
    pub attempts: u32,
    /// `queued` (will be retried) or `failed` (the server refused it; kept so the user can see why).
    pub state: String,
    pub error: String,
}

impl Item {
    /// What the window shows: a summary without the attachments' bytes.
    pub fn summary(&self) -> Value {
        let to = self.args.get("to").cloned().unwrap_or(Value::Null);
        json!({
            "id": self.id, "kind": self.kind, "to": to,
            "subject": self.args.get("subject").cloned().unwrap_or(Value::Null),
            "preview": self.args.get("text").or_else(|| self.args.get("body")).and_then(|v| v.as_str()).map(|s| s.chars().take(80).collect::<String>()),
            "created": self.created, "attempts": self.attempts, "state": self.state, "error": self.error,
        })
    }
}

pub struct Outbox {
    path: PathBuf,
    items: Vec<Item>,
}

impl Outbox {
    pub fn open(path: PathBuf) -> Self {
        let items = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self { path, items }
    }

    fn save(&self) -> Result<()> {
        crate::fsutil::write_atomic(
            &self.path,
            &serde_json::to_vec(&self.items).map_err(|e| MailError::Io(e.to_string()))?,
        )
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// How many will still be retried.
    pub fn pending(&self) -> usize {
        self.items.iter().filter(|i| i.state == "queued").count()
    }

    pub fn push(&mut self, kind: &str, args: Value) -> Result<Item> {
        if self.items.len() >= MAX_ITEMS {
            return Err(MailError::Invalid(
                "the offline queue is full; discard or retry some items".into(),
            ));
        }
        let size: usize = self
            .items
            .iter()
            .map(|i| i.args.to_string().len())
            .sum::<usize>()
            + args.to_string().len();
        if size > MAX_BYTES {
            return Err(MailError::Invalid(
                "the offline queue is full (too much data)".into(),
            ));
        }
        let item = Item {
            id: args
                .get("client_id")
                .and_then(|c| c.as_str())
                .unwrap_or_default()
                .to_string(),
            kind: kind.into(),
            args,
            created: crate::now(),
            attempts: 0,
            state: "queued".into(),
            error: String::new(),
        };
        if item.id.is_empty() {
            return Err(MailError::Invalid("a queued send needs a client_id".into()));
        }
        // The same client id again is the same send.
        if let Some(existing) = self.items.iter().find(|i| i.id == item.id) {
            return Ok(existing.clone());
        }
        self.items.push(item.clone());
        self.save()?;
        Ok(item)
    }

    pub fn remove(&mut self, id: &str) -> Result<bool> {
        let before = self.items.len();
        self.items.retain(|i| i.id != id);
        let changed = self.items.len() != before;
        if changed {
            self.save()?;
        }
        Ok(changed)
    }

    /// Record an attempt; `error` with `permanent` marks the item failed.
    pub fn note_attempt(&mut self, id: &str, error: Option<(&str, bool)>) -> Result<()> {
        if let Some(i) = self.items.iter_mut().find(|i| i.id == id) {
            i.attempts += 1;
            if let Some((e, permanent)) = error {
                i.error = e.chars().take(300).collect();
                if permanent {
                    i.state = "failed".into();
                }
            }
        }
        self.save()
    }

    /// Put a failed item back in line.
    pub fn retry(&mut self, id: &str) -> Result<bool> {
        let found = match self.items.iter_mut().find(|i| i.id == id) {
            Some(i) => {
                i.state = "queued".into();
                i.error.clear();
                true
            }
            None => false,
        };
        if found {
            self.save()?;
        }
        Ok(found)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn args(id: &str) -> Value {
        json!({"to": ["a@example.org"], "subject": "s", "text": "hello", "client_id": id})
    }

    #[test]
    fn items_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("queue.json");
        let mut q = Outbox::open(p.clone());
        q.push("mail", args("c1")).unwrap();
        q.push(
            "sms",
            json!({"to": ["+1555"], "body": "x", "client_id": "c2"}),
        )
        .unwrap();
        let again = Outbox::open(p);
        assert_eq!(again.len(), 2);
        assert_eq!(again.items()[0].id, "c1");
    }

    #[test]
    fn the_same_client_id_is_one_item() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = Outbox::open(dir.path().join("q.json"));
        q.push("mail", args("c1")).unwrap();
        q.push("mail", args("c1")).unwrap();
        assert_eq!(q.len(), 1);
        assert!(
            q.push("mail", json!({"to": []})).is_err(),
            "no client id, no queue entry"
        );
    }

    #[test]
    fn a_permanent_failure_is_kept_visible_and_can_be_retried() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = Outbox::open(dir.path().join("q.json"));
        q.push("mail", args("c1")).unwrap();
        q.note_attempt("c1", Some(("rejected: no such domain", true)))
            .unwrap();
        assert_eq!(
            (
                q.pending(),
                q.items()[0].state.as_str(),
                q.items()[0].attempts
            ),
            (0, "failed", 1)
        );
        assert!(q.retry("c1").unwrap());
        assert_eq!(q.pending(), 1);
        assert!(q.remove("c1").unwrap());
        assert!(!q.remove("c1").unwrap());
    }

    #[test]
    fn the_queue_has_a_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut q = Outbox::open(dir.path().join("q.json"));
        for n in 0..MAX_ITEMS {
            q.push(
                "sms",
                json!({"to": ["+1"], "body": "x", "client_id": format!("c{n}")}),
            )
            .unwrap();
        }
        assert!(q
            .push(
                "sms",
                json!({"to": ["+1"], "body": "x", "client_id": "over"})
            )
            .is_err());
    }

    #[test]
    fn the_summary_hides_attachment_bytes() {
        let i = Item {
            id: "c".into(),
            kind: "mail".into(),
            args: json!({"to": ["a@b"], "text": "hi", "attachments": [{"name": "f", "data": "AAAA"}]}),
            created: 0,
            attempts: 0,
            state: "queued".into(),
            error: String::new(),
        };
        assert!(!i.summary().to_string().contains("AAAA"));
    }
}
