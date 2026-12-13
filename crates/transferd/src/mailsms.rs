//! Email and SMS inside the daemon: the `transferd-mail` service, with its token sealed like the daemon's other
//! secrets, and its `mail.*` operations plugged into the control hub next to the overlay's.
//!
//! The service lives in `<data dir>/mail/`: `settings.json`, `queue.json` (sends waiting for the server),
//! `attachments/` (downloaded, never opened) and `token` (sealed by the TPM or DPAPI on Windows, an owner-only file
//! elsewhere; see `phrase_cache`). It is off until the user turns it on.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;
use transferd_control::catalog::{extension_op, Operation};
use transferd_control::hub::{Extension, ExtensionCall, Hub};
use transferd_mail::{MailService, SecretStore};
use transferd_overlay::OverlayNode;

/// The server token, sealed with the same protection as the node key.
struct SealedToken(PathBuf);

impl SecretStore for SealedToken {
    fn get(&self) -> Option<String> {
        if !self.0.exists() {
            return None;
        }
        crate::phrase_cache::read(&self.0).filter(|t| !t.trim().is_empty())
    }
    fn set(&self, value: &str) -> std::io::Result<()> {
        if let Some(dir) = self.0.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::phrase_cache::write(&self.0, value)
    }
    fn clear(&self) -> std::io::Result<()> {
        match std::fs::remove_file(&self.0) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// Start the service, plug its operations into `hub` and run its background loop. The loop does nothing while mail
/// is off or the app is not paired.
pub fn start(hub: &Arc<Hub>, overlay: Option<Arc<OverlayNode>>) -> Arc<MailService> {
    start_in(
        hub,
        transferd_control::client::data_dir().join("mail"),
        overlay,
    )
}

/// [`start`] with the service's folder chosen (tests use a temporary one).
pub fn start_in(
    hub: &Arc<Hub>,
    dir: PathBuf,
    overlay: Option<Arc<OverlayNode>>,
) -> Arc<MailService> {
    let service = MailService::new(
        dir.join("data"),
        Arc::new(SealedToken(dir.join("token"))),
        overlay,
    );
    hub.add_extension(Arc::new(Ops(service.clone())));
    service.spawn();
    service
}

struct Ops(Arc<MailService>);

impl Extension for Ops {
    fn operations(&self) -> Vec<Operation> {
        transferd_mail::ops::operations()
            .into_iter()
            .map(|(id, summary, mutating, input, output)| {
                extension_op(id, summary, mutating, false, input, output)
            })
            .collect()
    }

    fn call<'a>(&'a self, op: &'a str, args: Value) -> ExtensionCall<'a> {
        Box::pin(async move {
            transferd_mail::ops::call(&self.0, op, args)
                .await
                .map_err(|e| (e.code().to_string(), e.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_is_sealed_on_disk_and_read_back() {
        let dir = tempfile::tempdir().expect("dir");
        let store = SealedToken(dir.path().join("mail").join("token"));
        assert!(store.get().is_none());
        store.set("ms_secret_token").expect("written");
        assert_eq!(store.get().as_deref(), Some("ms_secret_token"));
        store.clear().expect("cleared");
        assert!(store.get().is_none());
        store.clear().expect("clearing twice is fine");
    }

    #[test]
    fn the_operations_are_listed_as_extensions() {
        let ops: Vec<_> = transferd_mail::ops::operations()
            .into_iter()
            .map(|(id, summary, mutating, input, output)| {
                extension_op(id, summary, mutating, false, input, output)
            })
            .collect();
        assert!(ops.iter().any(|o| o.id == "mail.send" && o.mutating));
        assert!(ops
            .iter()
            .all(|o| o.kind == "extension" && o.group == "mail"));
    }

    /// The operations are reachable through the hub like any other, and the hub's status codes fit what went wrong.
    #[tokio::test]
    async fn the_hub_runs_mail_operations_and_maps_their_errors() {
        use transferd_control::hub::HubConfig;
        let dir = tempfile::tempdir().expect("dir");
        let hub = Hub::new(HubConfig {
            grpc_url: "http://127.0.0.1:1".into(),
            grpc_token: None,
            bind: "127.0.0.1:0".parse().expect("addr"),
            version: "test".into(),
            facts: Default::default(),
        });
        let service = start_in(&hub, dir.path().join("mail"), None);
        let listed = hub.operations();
        assert!(listed.iter().any(|o| o.id == "mail.sms_send"));

        let settings = hub
            .call("mail.settings_get", serde_json::json!({}))
            .await
            .expect("settings");
        assert_eq!(settings["enabled"], false, "off until the user turns it on");
        let status = hub
            .call("mail.status", serde_json::json!({}))
            .await
            .expect("status");
        assert_eq!(
            (status["enabled"].as_bool(), status["paired"].as_bool()),
            (Some(false), Some(false))
        );

        // Off: reading mail says what is wrong, as a state the user can fix rather than a server failure.
        let err = hub
            .call("mail.list", serde_json::json!({}))
            .await
            .expect_err("off");
        let shown = format!("{err:?}");
        assert!(
            shown.contains("not_configured") && shown.contains("turned off"),
            "{shown}"
        );

        service
            .set_settings(&serde_json::json!({"enabled": true}))
            .expect("on");
        let err = hub
            .call("mail.list", serde_json::json!({}))
            .await
            .expect_err("unpaired");
        assert!(format!("{err:?}").contains("not paired"), "{err:?}");
        let err = hub
            .call("mail.sms_segments", serde_json::json!("not an object"))
            .await
            .expect_err("bad args");
        assert!(format!("{err:?}").contains("bad_arguments"), "{err:?}");
    }
}
