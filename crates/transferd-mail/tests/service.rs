//! The service against a stand-in server on a real socket: pairing, sending, the offline queue, sync and notices.
#![allow(clippy::unwrap_used, clippy::panic)]

mod fake;

use fake::{FakeServer, CODE, TOKEN};
use serde_json::{json, Value};
use std::sync::Arc;
use transferd_mail::{ops, MailError, MailService, MemorySecret, SecretStore};

struct Rig {
    svc: Arc<MailService>,
    secret: Arc<MemorySecret>,
    dir: tempfile::TempDir,
}

fn rig(addr: std::net::SocketAddr) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let secret = Arc::new(MemorySecret::default());
    let svc = MailService::new(dir.path().join("mail"), secret.clone(), None);
    svc.set_settings(&json!({"enabled": true, "mode": "direct", "direct_addr": addr.to_string()}))
        .unwrap();
    Rig { svc, secret, dir }
}

async fn paired(addr: std::net::SocketAddr) -> Rig {
    let r = rig(addr);
    r.svc.pair(CODE, "test").await.unwrap();
    r
}

#[tokio::test]
async fn pairing_stores_the_token_once_and_a_wrong_code_does_nothing() {
    let srv = FakeServer::start().await;
    let r = rig(srv.addr);
    assert!(!r.svc.paired());
    let e = r.svc.pair("WRONG", "x").await.unwrap_err();
    assert!(matches!(e, MailError::Remote { status: 403, .. }), "{e}");
    assert!(!r.svc.paired());
    let v = r.svc.pair(CODE, "Laptop").await.unwrap();
    assert_eq!(v["account"], "alice@example.test");
    assert_eq!(r.secret.get().as_deref(), Some(TOKEN));
    // The code was one-use.
    assert!(r.svc.pair(CODE, "again").await.is_err());
    assert!(!r
        .dir
        .path()
        .join("mail")
        .join("settings.json")
        .read_to_string_contains(TOKEN));
}

trait Contains {
    fn read_to_string_contains(&self, s: &str) -> bool;
}
impl Contains for std::path::PathBuf {
    fn read_to_string_contains(&self, s: &str) -> bool {
        std::fs::read_to_string(self)
            .map(|t| t.contains(s))
            .unwrap_or(false)
    }
}

#[tokio::test]
async fn nothing_connects_while_mail_is_off_or_unpaired() {
    let srv = FakeServer::start().await;
    let r = rig(srv.addr);
    r.svc.set_settings(&json!({"enabled": false})).unwrap();
    assert!(matches!(
        r.svc
            .send("mail", json!({"to": ["b@x"], "subject": "s", "text": "t"}))
            .await,
        Err(MailError::NotConfigured(_))
    ));
    r.svc.set_settings(&json!({"enabled": true})).unwrap();
    assert!(matches!(
        r.svc.passthrough("mail.list", &json!({})).await,
        Err(MailError::NotConfigured(_))
    ));
}

#[tokio::test]
async fn a_send_while_the_server_is_away_is_queued_and_goes_out_once_when_it_returns() {
    let srv = FakeServer::start().await;
    let r = paired(srv.addr).await;
    let (addr, state) = srv.stop().await;
    let a = r
        .svc
        .send(
            "mail",
            json!({"to": ["bob@example.test"], "subject": "later", "text": "hello"}),
        )
        .await
        .unwrap();
    assert_eq!(a["queued"], true);
    let b = r
        .svc
        .send("sms", json!({"to": ["+15550100"], "body": "text later"}))
        .await
        .unwrap();
    assert_eq!(b["queued"], true);
    assert_eq!(r.svc.queue().await["pending"], 2);
    // Still away: a flush changes nothing.
    let f = r.svc.flush().await.unwrap();
    assert_eq!(
        (f["sent"].as_i64(), f["remaining"].as_i64()),
        (Some(0), Some(2))
    );
    // It comes back (same address, same data).
    let back = FakeServer::bind(addr, state.clone()).await;
    let f = r.svc.flush().await.unwrap();
    assert_eq!(
        (f["sent"].as_i64(), f["remaining"].as_i64()),
        (Some(2), Some(0)),
        "{f}"
    );
    let (mails, texts) = {
        let s = back.state.lock();
        (s.sent_mail.len(), s.sent_sms.len())
    };
    assert_eq!((mails, texts), (1, 1));
    // A second flush sends nothing more.
    r.svc.flush().await.unwrap();
    assert_eq!(back.state.lock().sent_mail.len(), 1);
}

#[tokio::test]
async fn the_queue_survives_a_restart_of_the_service() {
    let srv = FakeServer::start().await;
    let r = paired(srv.addr).await;
    let (addr, state) = srv.stop().await;
    r.svc
        .send("sms", json!({"to": ["+15550100"], "body": "keep me"}))
        .await
        .unwrap();
    let again = MailService::new(r.dir.path().join("mail"), r.secret.clone(), None);
    assert_eq!(again.queue().await["pending"], 1);
    let back = FakeServer::bind(addr, state).await;
    again.flush().await.unwrap();
    assert_eq!(back.state.lock().sent_sms.len(), 1);
}

#[tokio::test]
async fn a_lost_answer_does_not_send_twice() {
    let srv = FakeServer::start().await;
    let r = paired(srv.addr).await;
    srv.state.lock().drop_reply_once = true;
    // The server recorded the mail but the answer never came: the client queues it, then retries with the same id.
    let a = r
        .svc
        .send(
            "mail",
            json!({"to": ["bob@example.test"], "subject": "once", "text": "x"}),
        )
        .await
        .unwrap();
    assert_eq!(a["queued"], true);
    assert_eq!(srv.state.lock().sent_mail.len(), 1);
    let f = r.svc.flush().await.unwrap();
    assert_eq!(f["sent"], 1);
    assert_eq!(
        srv.state.lock().sent_mail.len(),
        1,
        "the server recognised the repeat"
    );
}

#[tokio::test]
async fn a_refusal_is_returned_not_queued_and_a_refused_queued_item_is_kept_visible() {
    let srv = FakeServer::start().await;
    let r = paired(srv.addr).await;
    srv.state.lock().refuse_sends = Some((422, "no such domain".into()));
    let e = r
        .svc
        .send(
            "mail",
            json!({"to": ["x@nowhere.invalid"], "subject": "s", "text": "t"}),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&e, MailError::Remote { status: 422, .. })
            && e.to_string().contains("no such domain"),
        "{e}"
    );
    assert_eq!(r.svc.queue().await["pending"], 0);

    // One queued while away, refused when the server returns.
    srv.state.lock().refuse_sends = None;
    let (addr, state) = srv.stop().await;
    r.svc.send("mail", json!({"to": ["x@nowhere.invalid"], "subject": "s", "text": "t", "client_id": "c-keep"})).await.unwrap();
    state.lock().refuse_sends = Some((422, "no such domain".into()));
    let _back = FakeServer::bind(addr, state).await;
    let f = r.svc.flush().await.unwrap();
    assert_eq!(
        (f["failed"].as_i64(), f["remaining"].as_i64()),
        (Some(1), Some(0))
    );
    let q = r.svc.queue().await;
    assert_eq!(q["items"][0]["state"], "failed");
    assert!(q["items"][0]["error"]
        .as_str()
        .unwrap()
        .contains("no such domain"));
    // Retrying puts it back in line; discarding removes it.
    assert_eq!(r.svc.queue_retry("c-keep").await.unwrap()["found"], true);
    assert_eq!(r.svc.queue().await["pending"], 1);
    assert_eq!(
        r.svc.queue_discard("c-keep").await.unwrap()["removed"],
        true
    );
}

#[tokio::test]
async fn with_the_queue_off_an_unreachable_server_is_an_error() {
    let srv = FakeServer::start().await;
    let r = paired(srv.addr).await;
    r.svc
        .set_settings(&json!({"offline_queue": false}))
        .unwrap();
    srv.stop().await;
    let e = r
        .svc
        .send("sms", json!({"to": ["+15550100"], "body": "x"}))
        .await
        .unwrap_err();
    assert!(matches!(e, MailError::Offline(_)), "{e}");
    assert_eq!(r.svc.queue().await["pending"], 0);
}

fn msg(id: i64, from: &str, subject: &str) -> Value {
    json!({"id": id, "from_name": from, "from_addr": format!("{from}@example.test"), "subject": subject})
}

#[tokio::test]
async fn sync_announces_only_what_is_new_and_respects_the_notify_switches() {
    let srv = FakeServer::start().await;
    srv.state.lock().inbox.push(msg(1, "old", "already here"));
    let r = paired(srv.addr).await;
    assert!(
        r.svc.sync().await.unwrap().is_empty(),
        "the first sync only records where things stand"
    );

    srv.state.lock().inbox.push(msg(2, "Carol", "Lunch?"));
    let n = r.svc.sync().await.unwrap();
    assert_eq!(n.len(), 1);
    assert_eq!(
        (n[0].kind.as_str(), n[0].title.as_str(), n[0].body.as_str()),
        ("mail", "Carol", "Lunch?")
    );
    assert!(
        r.svc.sync().await.unwrap().is_empty(),
        "nothing changed, nothing said"
    );

    srv.state.lock().threads.push(json!({"id": 1, "participants": ["+15550111"], "last_ts": 100, "snippet": "on my way", "unread": 1}));
    let n = r.svc.sync().await.unwrap();
    assert_eq!(
        (n.len(), n[0].kind.as_str(), n[0].body.as_str()),
        (1, "sms", "on my way")
    );

    r.svc.set_settings(&json!({"notify_mail": false})).unwrap();
    srv.state.lock().inbox.push(msg(3, "Dave", "quiet"));
    assert!(
        r.svc.sync().await.unwrap().is_empty(),
        "mail notifications are off"
    );
    r.svc
        .set_settings(&json!({"notify_mail": true, "sync_mail": false}))
        .unwrap();
    srv.state.lock().inbox.push(msg(4, "Eve", "not synced"));
    assert!(r.svc.sync().await.unwrap().is_empty(), "mail sync is off");

    let all = r.svc.notices(0);
    assert_eq!(all["notices"].as_array().unwrap().len(), 2);
    assert_eq!(
        r.svc.notices(all["last_seq"].as_u64().unwrap())["notices"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn a_flood_of_new_mail_is_summarised() {
    let srv = FakeServer::start().await;
    let r = paired(srv.addr).await;
    r.svc.sync().await.unwrap();
    for i in 1..=12 {
        srv.state
            .lock()
            .inbox
            .push(msg(i, "Sender", &format!("m{i}")));
    }
    let n = r.svc.sync().await.unwrap();
    assert_eq!(n.len(), 5);
    assert!(n[4].title.contains("more"), "{:?}", n[4]);
}

#[tokio::test]
async fn html_mail_comes_back_as_plain_text_with_nothing_to_run() {
    let srv = FakeServer::start().await;
    let r = paired(srv.addr).await;
    srv.state.lock().html_body = Some("<p>Hi <a href=\"https://evil.example\">click</a></p><script>x()</script><img src=\"https://t.example/p.gif\">".into());
    let v = r.svc.get_message(&json!({"id": 1})).await.unwrap();
    assert_eq!(v["view"]["text"], "Hi click");
    assert_eq!(v["view"]["html_only"], true);
    assert!(
        v["view"].get("html").is_none(),
        "raw HTML never reaches the window"
    );
}

#[tokio::test]
async fn an_attachment_is_saved_under_a_safe_name_and_never_outside_the_folder() {
    let srv = FakeServer::start().await;
    let r = paired(srv.addr).await;
    srv.state.lock().attachment = Some(("../../evil.exe".into(), b"MZ-not-run".to_vec()));
    let v = r.svc.save_attachment(7, 0).await.unwrap();
    let path = std::path::PathBuf::from(v["saved_to"].as_str().unwrap());
    assert!(
        path.starts_with(r.dir.path().join("mail").join("attachments")),
        "{path:?}"
    );
    assert_eq!(v["name"], "evil.exe");
    assert_eq!(std::fs::read(&path).unwrap(), b"MZ-not-run");
    // Saving it again does not overwrite.
    let again = r.svc.save_attachment(7, 0).await.unwrap();
    assert_ne!(again["saved_to"], v["saved_to"]);
    // Over the size limit: refused.
    r.svc.set_settings(&json!({"max_download_mb": 1})).unwrap();
    srv.state.lock().attachment = Some(("big.bin".into(), vec![0u8; 2 * 1024 * 1024]));
    assert!(r.svc.save_attachment(7, 1).await.is_err());
}

#[tokio::test]
async fn a_wrong_token_does_not_replace_a_working_one_and_unpair_forgets_it() {
    let srv = FakeServer::start().await;
    let r = paired(srv.addr).await;
    assert!(r.svc.set_token("ms_wrong").await.is_err());
    assert_eq!(
        r.secret.get().as_deref(),
        Some(TOKEN),
        "the working token is still there"
    );
    assert!(r.svc.set_token("has space").await.is_err());
    let v = r.svc.unpair().await.unwrap();
    assert_eq!(
        (v["paired"].as_bool(), v["revoked_on_server"].as_bool()),
        (Some(false), Some(true))
    );
    assert!(srv.state.lock().revoked);
    assert!(r.secret.get().is_none());
}

#[tokio::test]
async fn the_hub_operations_validate_and_dispatch() {
    let srv = FakeServer::start().await;
    let r = paired(srv.addr).await;
    assert!(ops::call(&r.svc, "mail.nonsense", json!({})).await.is_err());
    assert!(
        ops::call(&r.svc, "mail.settings_set", json!({"poll_secs": 1}))
            .await
            .is_err()
    );
    assert!(
        ops::call(&r.svc, "mail.settings_set", json!({"unknown": 1}))
            .await
            .is_err()
    );
    let s = ops::call(&r.svc, "mail.settings_set", json!({"poll_secs": 45}))
        .await
        .unwrap();
    assert_eq!(s["poll_secs"], 45);
    assert_eq!(
        ops::call(&r.svc, "mail.settings_get", json!({}))
            .await
            .unwrap()["poll_secs"],
        45
    );
    let list = ops::call(&r.svc, "mail.list", json!({})).await.unwrap();
    assert!(list.is_array());
    let st = ops::call(&r.svc, "mail.status", json!({"server": true}))
        .await
        .unwrap();
    assert_eq!(
        (st["paired"].as_bool(), st["online"].as_bool()),
        (Some(true), Some(true))
    );
    assert!(st["server"].is_null(), "no admin scope, no counters");
    assert!(
        ops::call(&r.svc, "mail.attachment", json!({"id": 1, "n": -1}))
            .await
            .is_err()
    );
    let sent = ops::call(
        &r.svc,
        "mail.sms_send",
        json!({"to": ["+15550100"], "body": "hi"}),
    )
    .await
    .unwrap();
    assert_eq!(sent["queued"], false);
}

#[tokio::test]
async fn settings_persist_across_a_new_service() {
    let srv = FakeServer::start().await;
    let r = rig(srv.addr);
    r.svc
        .set_settings(&json!({"notify_sms": false, "max_download_mb": 5}))
        .unwrap();
    let again = MailService::new(r.dir.path().join("mail"), r.secret.clone(), None);
    assert!(!again.settings().notify_sms);
    assert_eq!(again.settings().max_download_mb, 5);
}

#[tokio::test]
async fn the_background_loop_syncs_and_flushes_without_being_asked() {
    let srv = FakeServer::start().await;
    let r = paired(srv.addr).await;
    r.svc.set_settings(&json!({"poll_secs": 5})).unwrap();
    let handle = r.svc.spawn();
    // The first pass records the baseline; waking it again picks up new mail.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    srv.state.lock().inbox.push(msg(9, "Frank", "wake"));
    r.svc.wake();
    let mut got = false;
    for _ in 0..50 {
        if !r.svc.notices(0)["notices"].as_array().unwrap().is_empty() {
            got = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    handle.abort();
    assert!(got, "the loop announced the new mail");
}
