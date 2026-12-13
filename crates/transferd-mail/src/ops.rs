//! The `mail.*` operations on the control hub. Names and arguments match the Mailstack server's own, so a
//! script or agent drives both the same way.

use crate::error::{MailError, Result};
use crate::service::MailService;
use crate::settings;
use serde_json::{json, Value};

type Op = (&'static str, &'static str, bool, Value, Value);

fn obj(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required})
}

fn any() -> Value {
    json!({"type": "object"})
}

/// (id, summary, changes something, input schema, output schema)
pub fn operations() -> Vec<Op> {
    let strs = json!({"type": "array", "items": {"type": "string"}});
    vec![
        ("mail.status", "Mail and SMS: on or off, paired, online, unread counts, the offline queue; server=true also asks the server for its counters (needs the admin scope)", false, obj(json!({"server": {"type": "boolean"}}), &[]), any()),
        ("mail.settings_get", "The mail and SMS settings", false, obj(json!({}), &[]), settings::schema()),
        ("mail.settings_set", "Change mail and SMS settings (only the keys given): enabled, mode, node, service, direct_addr, sync_mail, sync_sms, notify_mail, notify_sms, poll_secs, offline_queue, max_download_mb, pevv_sign_in", true, settings::schema(), settings::schema()),
        ("mail.pair", "Pair this app with the mail server using a one-use code from the server (15 minutes)", true, obj(json!({"code": {"type": "string"}, "name": {"type": "string", "description": "How this device shows up on the server."}}), &["code"]), any()),
        ("mail.set_token", "Use an API token made on the server instead of a pairing code (it is checked first and kept sealed)", true, obj(json!({"token": {"type": "string"}}), &["token"]), any()),
        ("mail.unpair", "Forget the server token here and ask the server to revoke it", true, obj(json!({}), &[]), any()),
        ("mail.account", "The signed-in mail account and the token's scopes", false, obj(json!({}), &[]), any()),
        ("mail.mailboxes", "The mailboxes and labels, with unread counts", false, obj(json!({}), &[]), any()),
        ("mail.list", "Messages in a mailbox, newest first", false, obj(json!({"mailbox": {"type": "string", "description": "Mailbox name, default INBOX."}, "limit": {"type": "integer"}, "offset": {"type": "integer"}}), &[]), any()),
        ("mail.get", "One message: headers and plain text (HTML is turned into text, never shown raw; images are never loaded) and the attachment list. Marks it read unless peek", false, obj(json!({"id": {"type": "integer"}, "peek": {"type": "boolean"}}), &["id"]), any()),
        ("mail.thread", "All messages of a conversation", false, obj(json!({"thread_id": {"type": "integer"}}), &["thread_id"]), any()),
        ("mail.search", "Search mail by words and operators (from:, to:, subject:, has:attachment, is:unread, before:, after:, label:)", false, obj(json!({"query": {"type": "string"}, "limit": {"type": "integer"}}), &["query"]), any()),
        ("mail.send", "Send an email. If the server cannot be reached the send is queued and retried (queued: true); a refusal is returned as an error", true,
            obj(json!({"to": strs, "cc": strs, "bcc": strs, "subject": {"type": "string"}, "text": {"type": "string"}, "html": {"type": "string"}, "in_reply_to": {"type": "string"}, "references": {"type": "string"}, "attachments": {"type": "array"}, "undo_secs": {"type": "integer"}, "send_at": {"type": "integer"}, "draft": {"type": "boolean"}, "read_receipt": {"type": "boolean"}, "client_id": {"type": "string"}}), &["to", "subject", "text"]), any()),
        ("mail.mark", "Add or remove flags (\\Seen, \\Flagged) on a message", true, obj(json!({"id": {"type": "integer"}, "add": strs, "remove": strs}), &["id"]), any()),
        ("mail.move", "Move a message to a mailbox", true, obj(json!({"id": {"type": "integer"}, "to": {"type": "string"}}), &["id", "to"]), any()),
        ("mail.delete", "Delete a message (to Trash; from Trash for good)", true, obj(json!({"id": {"type": "integer"}}), &["id"]), any()),
        ("mail.outbox", "Delivery state of sent messages, on the server", false, obj(json!({"limit": {"type": "integer"}}), &[]), any()),
        ("mail.undo_send", "Cancel a message still inside its undo window", true, obj(json!({"queue_id": {"type": "integer"}}), &["queue_id"]), any()),
        ("mail.attachment", "Download an attachment into this app's folder (it is never opened or run) and say where it is", true, obj(json!({"id": {"type": "integer"}, "n": {"type": "integer"}}), &["id", "n"]), any()),
        ("mail.conversations", "The unified inbox: email threads and SMS conversations by last activity", false, obj(json!({"limit": {"type": "integer"}}), &[]), any()),
        ("mail.contacts", "Contacts", false, obj(json!({"q": {"type": "string"}}), &[]), any()),
        ("mail.sms_threads", "The text-message conversations, newest first", false, obj(json!({"limit": {"type": "integer"}}), &[]), any()),
        ("mail.sms_thread", "The messages of one text conversation (marks them read unless peek)", false, obj(json!({"id": {"type": "integer"}, "peek": {"type": "boolean"}}), &["id"]), any()),
        ("mail.sms_search", "Search text messages", false, obj(json!({"query": {"type": "string"}}), &["query"]), any()),
        ("mail.sms_segments", "How many SMS segments a text needs and which encoding", false, obj(json!({"text": {"type": "string"}}), &["text"]), any()),
        ("mail.sms_gateways", "The phones that send this account's texts, with their SIM lines", false, obj(json!({}), &[]), any()),
        ("mail.sms_send", "Send a text through one of your own phones. If the server cannot be reached it is queued and retried", true, obj(json!({"to": strs, "body": {"type": "string"}, "line": {"type": "integer"}, "client_id": {"type": "string"}}), &["to", "body"]), any()),
        ("mail.notify", "Send a notification by email or text; a repeated dedupe_key within dedupe_secs sends nothing", true, obj(json!({"channel": {"type": "string", "enum": ["email", "sms"]}, "to": {"type": "string"}, "subject": {"type": "string"}, "body": {"type": "string"}, "dedupe_key": {"type": "string"}, "dedupe_secs": {"type": "integer"}}), &["channel", "to", "body"]), any()),
        ("mail.queue", "The offline queue: sends waiting for the server, and ones it refused", false, obj(json!({}), &[]), any()),
        ("mail.queue_retry", "Put a refused send back in line and try the queue now", true, obj(json!({"id": {"type": "string"}}), &["id"]), any()),
        ("mail.queue_discard", "Remove a send from the offline queue without sending it", true, obj(json!({"id": {"type": "string"}}), &["id"]), any()),
        ("mail.flush", "Try the offline queue now", true, obj(json!({}), &[]), any()),
        ("mail.sync", "Check the server for new mail and texts now; returns the notices this made", true, obj(json!({}), &[]), any()),
        ("mail.notices", "Notices (new mail, new texts) after since_seq, for notifications; last_seq is the newest number", false, obj(json!({"since_seq": {"type": "integer"}}), &[]), any()),
    ]
}

fn int(a: &Value, k: &str) -> Result<i64> {
    a.get(k)
        .and_then(|v| v.as_i64())
        .ok_or_else(|| MailError::Invalid(format!("'{k}' (a number) is required")))
}

fn text<'a>(a: &'a Value, k: &str) -> Result<&'a str> {
    a.get(k)
        .and_then(|v| v.as_str())
        .ok_or_else(|| MailError::Invalid(format!("'{k}' (text) is required")))
}

/// Run one operation.
pub async fn call(svc: &MailService, op: &str, args: Value) -> Result<Value> {
    let args = if args.is_null() { json!({}) } else { args };
    if !args.is_object() {
        return Err(MailError::Invalid("arguments must be a JSON object".into()));
    }
    match op {
        "mail.status" => Ok(svc.status(args["server"].as_bool().unwrap_or(false)).await),
        "mail.settings_get" => Ok(svc.settings().to_json()),
        "mail.settings_set" => Ok(svc.set_settings(&args)?.to_json()),
        "mail.pair" => {
            svc.pair(
                text(&args, "code")?,
                args["name"].as_str().unwrap_or("TransferDaemon"),
            )
            .await
        }
        "mail.set_token" => svc.set_token(text(&args, "token")?).await,
        "mail.unpair" => svc.unpair().await,
        "mail.get" => svc.get_message(&args).await,
        "mail.send" => svc.send("mail", args).await,
        "mail.sms_send" => svc.send("sms", args).await,
        "mail.attachment" => {
            let n = int(&args, "n")?;
            svc.save_attachment(
                int(&args, "id")?,
                usize::try_from(n)
                    .map_err(|_| MailError::Invalid("'n' must not be negative".into()))?,
            )
            .await
        }
        "mail.queue" => Ok(svc.queue().await),
        "mail.queue_retry" => {
            let r = svc.queue_retry(text(&args, "id")?).await?;
            svc.wake();
            Ok(r)
        }
        "mail.queue_discard" => svc.queue_discard(text(&args, "id")?).await,
        "mail.flush" => svc.flush().await,
        "mail.sync" => Ok(json!({"notices": svc.sync().await?})),
        "mail.notices" => Ok(svc.notices(args["since_seq"].as_u64().unwrap_or(0))),
        other => svc.passthrough(other, &args).await,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn every_passthrough_operation_is_in_the_catalog_and_the_other_way_round() {
        let listed: Vec<&str> = operations().iter().map(|o| o.0).collect();
        for name in MailService::passthrough_names() {
            assert!(listed.contains(&name), "{name} is reachable but not listed");
        }
        let special = [
            "mail.status",
            "mail.settings_get",
            "mail.settings_set",
            "mail.pair",
            "mail.set_token",
            "mail.unpair",
            "mail.get",
            "mail.send",
            "mail.sms_send",
            "mail.attachment",
            "mail.queue",
            "mail.queue_retry",
            "mail.queue_discard",
            "mail.flush",
            "mail.sync",
            "mail.notices",
        ];
        for name in &listed {
            assert!(
                special.contains(name) || MailService::passthrough_names().any(|p| p == *name),
                "{name} is listed but nothing runs it"
            );
        }
    }

    #[test]
    fn the_names_match_the_servers_own_bridge_names() {
        let listed: Vec<&str> = operations().iter().map(|o| o.0).collect();
        for cf in [
            "mail.status",
            "mail.mailboxes",
            "mail.list",
            "mail.get",
            "mail.search",
            "mail.send",
            "mail.sms_threads",
            "mail.sms_thread",
            "mail.sms_send",
            "mail.notify",
        ] {
            assert!(listed.contains(&cf), "{cf}");
        }
    }

    #[test]
    fn nothing_administrative_is_offered() {
        for o in operations() {
            assert!(
                !o.0.contains("admin") && !o.0.contains("token_create"),
                "{}",
                o.0
            );
        }
    }
}
