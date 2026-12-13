//! End to end against a real Mailstack server, over a real overlay.
//!
//! A `mailstack serve` child process runs on loopback with a throwaway data folder. A second overlay node exposes its
//! HTTP port as the service `mailstack`; the app's node pairs with it and the mail service reaches the server only
//! through the overlay (no address of the server is known to the service). The test pairs with a code, sends and
//! reads mail, queues sends while the server is stopped, and receives texts through the server's simulated phone.
//!
//! It needs the server binary: set `MAILSTACK_BIN` to a built `mailstack` (from the Email-SMS repository:
//! `cargo build -p mailstack`). Without it the test says so and passes without running, so a checkout that does not
//! have the server is not blocked; CI that has it sets the variable.
#![allow(clippy::unwrap_used, clippy::panic)]

use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use transferd_mail::{http, MailService, MemorySecret, SecretStore};
use transferd_overlay::{NodeIdentity, OverlayConfig, OverlayNode};

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

struct Server {
    bin: PathBuf,
    config: PathBuf,
    http: SocketAddr,
    child: Option<Child>,
}

impl Server {
    fn setup(bin: PathBuf, dir: &Path) -> Server {
        let (http_port, mx, sub, imap) = (free_port(), free_port(), free_port(), free_port());
        let data = dir.join("data");
        std::fs::create_dir_all(data.join("secrets")).unwrap();
        let config = dir.join("mailstack.toml");
        std::fs::write(
            &config,
            format!(
                "hostname = \"mail.example.test\"\ndata_dir = {:?}\nhttp_listen = \"127.0.0.1:{http_port}\"\nmx_listen = \"127.0.0.1:{mx}\"\nsubmission_listen = \"127.0.0.1:{sub}\"\nimap_listen = \"127.0.0.1:{imap}\"\n",
                data.to_string_lossy()
            ),
        )
        .unwrap();
        let s = Server {
            bin,
            config,
            http: format!("127.0.0.1:{http_port}").parse().unwrap(),
            child: None,
        };
        s.cli(&["domain", "add", "example.test"], None);
        s.cli(
            &["user", "add", "alice@example.test", "--admin"],
            Some("alice-password-1"),
        );
        s.cli(
            &["user", "add", "bob@example.test"],
            Some("bob-password-22"),
        );
        s
    }

    fn cli(&self, args: &[&str], password: Option<&str>) {
        let mut c = Command::new(&self.bin);
        c.args(args)
            .arg("--config")
            .arg(&self.config)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(p) = password {
            c.env("MAILSTACK_PASSWORD", p);
        }
        assert!(c.status().unwrap().success(), "mailstack {args:?}");
    }

    async fn start(&mut self) {
        let child = Command::new(&self.bin)
            .args(["serve", "--config"])
            .arg(&self.config)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);
        for _ in 0..100 {
            if let Ok(r) = http::request(
                self.http,
                "GET",
                "/api/v1/health",
                None,
                None,
                Duration::from_secs(2),
                4096,
            )
            .await
            {
                if r.status == 200 {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the server did not start");
    }

    /// Stop the server process we started (by its own handle).
    fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    async fn op(&self, token: &str, name: &str, args: Value) -> Value {
        let r = http::request(
            self.http,
            "POST",
            &format!("/api/v1/ops/{name}"),
            Some(token),
            Some(&args),
            Duration::from_secs(10),
            8 << 20,
        )
        .await
        .unwrap();
        assert!(
            r.status < 300,
            "{name}: {} {}",
            r.status,
            String::from_utf8_lossy(&r.body)
        );
        r.json()
    }

    async fn login(&self, who: &str, pw: &str) -> String {
        let r = http::request(
            self.http,
            "POST",
            "/api/v1/login",
            None,
            Some(&json!({"address": who, "password": pw})),
            Duration::from_secs(10),
            1 << 20,
        )
        .await
        .unwrap();
        assert_eq!(r.status, 200);
        r.json()["token"].as_str().unwrap().to_string()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn node(name: &str) -> Arc<OverlayNode> {
    let config = OverlayConfig {
        listen: "127.0.0.1:0".parse().ok(),
        ..OverlayConfig::local(NodeIdentity::generate(name))
    };
    OverlayNode::start(config).await.unwrap()
}

fn list_len(v: &Value) -> usize {
    v.as_array()
        .map(Vec::len)
        .or_else(|| v["messages"].as_array().map(Vec::len))
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_app_pairs_sends_receives_and_queues_through_the_overlay_against_a_real_server() {
    let Some(bin) = std::env::var_os("MAILSTACK_BIN").map(PathBuf::from) else {
        eprintln!(
            "MAILSTACK_BIN is not set: the end-to-end test against a real mail server was not run"
        );
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::setup(bin.clone(), dir.path());
    server.start().await;

    // The server's own node exposes the HTTP port as an overlay service; the app's node pairs with it.
    let srv_node = node("server").await;
    let app_node = node("laptop").await;
    srv_node.set_direct(srv_node.listener_addr().unwrap().to_string());
    app_node.set_direct(app_node.listener_addr().unwrap().to_string());
    app_node
        .invite_accept(&srv_node.invite_create(600), Some("server".into()))
        .unwrap();
    srv_node
        .invite_accept(&app_node.invite_create(600), Some("laptop".into()))
        .unwrap();
    srv_node
        .expose("mailstack", server.http, vec!["*paired".into()], "")
        .unwrap();

    let secret = Arc::new(MemorySecret::default());
    let svc = MailService::new(
        dir.path().join("app"),
        secret.clone(),
        Some(app_node.clone()),
    );
    svc.set_settings(&json!({"enabled": true, "mode": "overlay", "node": "server", "service": "mailstack", "poll_secs": 5})).unwrap();

    // Pair with a one-use code the account made on the server.
    let alice_web = server.login("alice@example.test", "alice-password-1").await;
    let code = server
        .op(&alice_web, "pair.code", json!({"name": "laptop"}))
        .await["code"]
        .as_str()
        .unwrap()
        .to_string();
    let paired = svc.pair(&code, "TransferDaemon test").await.unwrap();
    assert_eq!(paired["account"], "alice@example.test");
    assert!(secret.get().is_some());
    assert!(
        svc.pair(&code, "again").await.is_err(),
        "the code works once"
    );

    // Mail: send to bob, who reads it on the server; the first sync only records the baseline.
    svc.sync().await.unwrap();
    let sent = svc.send("mail", json!({"to": ["bob@example.test"], "subject": "Hello over the overlay", "text": "plain words", "undo_secs": 0})).await.unwrap();
    assert_eq!(sent["queued"], false, "{sent}");
    let bob = server.login("bob@example.test", "bob-password-22").await;
    let inbox = server
        .op(&bob, "mail.list", json!({"mailbox": "INBOX"}))
        .await;
    assert_eq!(list_len(&inbox), 1, "{inbox}");

    // Mail to the app's account: it shows up in the app's inbox, is announced once, and reads as text.
    server.op(&bob, "mail.send", json!({"to": ["alice@example.test"], "subject": "Reply from Bob", "text": "hello alice <b>no markup</b>", "undo_secs": 0})).await;
    let notices = svc.sync().await.unwrap();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(
        (notices[0].kind.as_str(), notices[0].body.as_str()),
        ("mail", "Reply from Bob")
    );
    assert!(svc.sync().await.unwrap().is_empty());
    let list = svc
        .passthrough("mail.list", &json!({"mailbox": "INBOX"}))
        .await
        .unwrap();
    let id = list[0]["id"].as_i64().unwrap();
    let msg = svc.get_message(&json!({"id": id})).await.unwrap();
    assert!(msg["view"]["text"]
        .as_str()
        .unwrap()
        .contains("hello alice"));
    assert!(msg["view"].get("html").is_none());
    let search = svc
        .passthrough("mail.search", &json!({"query": "subject:Reply"}))
        .await
        .unwrap();
    assert_eq!(list_len(&search), 1);

    // SMS: with no phone the text waits on the server (the queue is the server's); a simulated phone then takes it.
    let sms = svc
        .send(
            "sms",
            json!({"to": ["+15550123"], "body": "text from the app"}),
        )
        .await
        .unwrap();
    assert_eq!(sms["queued"], false, "{sms}");
    let enrol = server
        .op(&alice_web, "sms.enrol_code", json!({"name": "sim"}))
        .await["code"]
        .as_str()
        .unwrap()
        .to_string();
    let mut phone = Command::new(&bin)
        .args([
            "sim-phone",
            "--url",
            &format!("http://{}", server.http),
            "--code",
            &enrol,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut delivered = false;
    for _ in 0..60 {
        let threads = svc
            .passthrough("mail.sms_threads", &json!({}))
            .await
            .unwrap();
        if let Some(id) = threads[0]["id"].as_i64() {
            let msgs = svc
                .passthrough("mail.sms_thread", &json!({"id": id, "peek": true}))
                .await
                .unwrap();
            if msgs.to_string().contains("delivered") {
                delivered = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let _ = phone.kill();
    let _ = phone.wait();
    assert!(
        delivered,
        "the simulated phone delivered the text sent from the app"
    );

    // Offline: stop the server; sends are queued; start it again; the queue is delivered once.
    server.stop();
    let q1 = svc.send("mail", json!({"to": ["bob@example.test"], "subject": "Sent while away", "text": "queued", "undo_secs": 0})).await.unwrap();
    let q2 = svc
        .send("sms", json!({"to": ["+15550124"], "body": "queued text"}))
        .await
        .unwrap();
    assert_eq!(
        (q1["queued"].as_bool(), q2["queued"].as_bool()),
        (Some(true), Some(true)),
        "{q1} {q2}"
    );
    assert_eq!(svc.queue().await["pending"], 2);
    assert_eq!(svc.status(false).await["online"], false);
    server.start().await;
    // The overlay forwards to the same address again; the first flush may need the route to settle.
    let mut flushed = json!({});
    for _ in 0..20 {
        flushed = svc.flush().await.unwrap();
        if flushed["remaining"] == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(flushed["remaining"], 0, "{flushed}");
    let bob = server.login("bob@example.test", "bob-password-22").await;
    let inbox = server
        .op(&bob, "mail.list", json!({"mailbox": "INBOX"}))
        .await;
    let away = inbox.to_string().matches("Sent while away").count();
    assert_eq!(away, 1, "delivered exactly once: {inbox}");

    // Unpairing revokes the token on the server.
    let token = secret.get().unwrap();
    assert_eq!(svc.unpair().await.unwrap()["revoked_on_server"], true);
    let r = http::request(
        server.http,
        "POST",
        "/api/v1/ops/account.me",
        Some(&token),
        Some(&json!({})),
        Duration::from_secs(5),
        1 << 20,
    )
    .await
    .unwrap();
    assert_eq!(r.status, 401, "the revoked token no longer works");
}
