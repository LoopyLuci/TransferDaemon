//! The user's settings for mail and SMS. Every one has a control in the window (Mail, Settings tab).
//!
//! The server token is not here: it is a secret and lives in the [`crate::SecretStore`].

use crate::error::{MailError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::Path;

/// How the app reaches the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Through the overlay to a paired node that exposes the server (no open port anywhere).
    Overlay,
    /// A loopback address on this machine (the server runs here, or a tunnel ends here).
    Direct,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MailSettings {
    /// Mail and SMS on or off. Off: nothing connects, nothing syncs, nothing is sent.
    pub enabled: bool,
    pub mode: Mode,
    /// The paired node that runs the server: its name, a node id or an id prefix, or a service group.
    pub node: String,
    /// The overlay service the server is exposed under.
    pub service: String,
    /// `host:port` on this machine, for [`Mode::Direct`].
    pub direct_addr: String,
    pub sync_mail: bool,
    pub sync_sms: bool,
    pub notify_mail: bool,
    pub notify_sms: bool,
    /// Seconds between syncs.
    pub poll_secs: u64,
    /// Keep a send that cannot be delivered now and retry it (otherwise it fails at once).
    pub offline_queue: bool,
    /// The biggest attachment that will be downloaded, in MB.
    pub max_download_mb: u64,
    /// Sign in with PEVV ID instead of a pairing code. Not available yet: the switch is kept so the setting exists.
    pub pevv_sign_in: bool,
}

impl Default for MailSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: Mode::Overlay,
            node: String::new(),
            service: "mailstack".into(),
            direct_addr: "127.0.0.1:8480".into(),
            sync_mail: true,
            sync_sms: true,
            notify_mail: true,
            notify_sms: true,
            poll_secs: 30,
            offline_queue: true,
            max_download_mb: 25,
            pevv_sign_in: false,
        }
    }
}

/// Every setting name, for the error text and the schema.
pub const KEYS: &[&str] = &[
    "enabled",
    "mode",
    "node",
    "service",
    "direct_addr",
    "sync_mail",
    "sync_sms",
    "notify_mail",
    "notify_sms",
    "poll_secs",
    "offline_queue",
    "max_download_mb",
    "pevv_sign_in",
];

impl MailSettings {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<MailSettings>(&b).ok())
            .map(|s| s.checked().unwrap_or_default())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        crate::fsutil::write_atomic(path, self.to_json().to_string().as_bytes())
    }

    /// Apply a patch of known keys. Unknown keys and wrong types are refused (a misspelt setting must not be
    /// ignored), and the result must be valid; nothing changes on error.
    pub fn patched(&self, patch: &Value) -> Result<Self> {
        let map = patch
            .as_object()
            .ok_or_else(|| MailError::Invalid("settings must be a JSON object".into()))?;
        let mut cur = self.to_json();
        for (k, v) in map {
            if !KEYS.contains(&k.as_str()) {
                return Err(MailError::Invalid(format!(
                    "there is no setting '{k}' (settings: {})",
                    KEYS.join(", ")
                )));
            }
            cur[k] = v.clone();
        }
        let next: MailSettings = serde_json::from_value(cur).map_err(|e| {
            MailError::Invalid(format!("a setting has the wrong type or value: {e}"))
        })?;
        next.checked()
    }

    /// Reject values that are not allowed.
    pub fn checked(self) -> Result<Self> {
        if !(5..=600).contains(&self.poll_secs) {
            return Err(MailError::Invalid("poll_secs must be 5 to 600".into()));
        }
        if !(1..=100).contains(&self.max_download_mb) {
            return Err(MailError::Invalid(
                "max_download_mb must be 1 to 100".into(),
            ));
        }
        let ok_name = |s: &str, max: usize| {
            s.len() <= max && s.chars().all(|c| !c.is_control() && c != '/' && c != ' ')
        };
        if !ok_name(&self.node, 128) {
            return Err(MailError::Invalid(
                "node must be a node name or id without spaces".into(),
            ));
        }
        if self.service.is_empty()
            || self.service.len() > 63
            || !self
                .service
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(MailError::Invalid(
                "service must be letters, digits, '-' or '_'".into(),
            ));
        }
        if !self.direct_addr.is_empty() {
            self.direct_socket()?;
        }
        Ok(self)
    }

    /// The direct address, which must be on this machine: the app sends its token in plain HTTP, and only the
    /// overlay (or the loopback) is a safe road for that.
    pub fn direct_socket(&self) -> Result<SocketAddr> {
        let a: SocketAddr = self
            .direct_addr
            .parse()
            .map_err(|_| MailError::Invalid("direct_addr must look like 127.0.0.1:8480".into()))?;
        if !a.ip().is_loopback() {
            return Err(MailError::Invalid(
                "direct_addr must be a loopback address; to reach a server on another machine, use the overlay".into(),
            ));
        }
        Ok(a)
    }
}

/// JSON Schema of the settings, for the control hub.
pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "enabled": {"type": "boolean"},
            "mode": {"type": "string", "enum": ["overlay", "direct"]},
            "node": {"type": "string"},
            "service": {"type": "string"},
            "direct_addr": {"type": "string"},
            "sync_mail": {"type": "boolean"},
            "sync_sms": {"type": "boolean"},
            "notify_mail": {"type": "boolean"},
            "notify_sms": {"type": "boolean"},
            "poll_secs": {"type": "integer", "minimum": 5, "maximum": 600},
            "offline_queue": {"type": "boolean"},
            "max_download_mb": {"type": "integer", "minimum": 1, "maximum": 100},
            "pevv_sign_in": {"type": "boolean"}
        }
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_off_and_safe() {
        let s = MailSettings::default();
        assert!(!s.enabled && !s.pevv_sign_in);
        assert_eq!(s.mode, Mode::Overlay);
        assert!(s.clone().checked().is_ok());
    }

    #[test]
    fn a_patch_changes_only_what_it_names() {
        let s = MailSettings::default()
            .patched(&json!({"enabled": true, "poll_secs": 60}))
            .unwrap();
        assert!(s.enabled);
        assert_eq!(s.poll_secs, 60);
        assert_eq!(s.service, "mailstack");
    }

    #[test]
    fn unknown_keys_wrong_types_and_bad_values_are_refused() {
        let d = MailSettings::default();
        assert!(d.patched(&json!({"enable": true})).is_err());
        assert!(d.patched(&json!({"enabled": "yes"})).is_err());
        assert!(d.patched(&json!({"poll_secs": 1})).is_err());
        assert!(d.patched(&json!({"max_download_mb": 0})).is_err());
        assert!(d.patched(&json!({"service": "a/b"})).is_err());
        assert!(d.patched(&json!({"mode": "carrier-pigeon"})).is_err());
        assert!(d.patched(&json!(["enabled"])).is_err());
    }

    #[test]
    fn a_direct_address_off_this_machine_is_refused() {
        let d = MailSettings::default();
        assert!(d
            .patched(&json!({"direct_addr": "192.168.1.5:8480"}))
            .is_err());
        assert!(d
            .patched(&json!({"direct_addr": "mail.example.org:8480"}))
            .is_err());
        assert!(d.patched(&json!({"direct_addr": "[::1]:8480"})).is_ok());
    }

    #[test]
    fn settings_survive_a_restart_and_a_damaged_file_means_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        let s = MailSettings::default()
            .patched(&json!({"enabled": true, "node": "server"}))
            .unwrap();
        s.save(&p).unwrap();
        assert_eq!(MailSettings::load(&p), s);
        std::fs::write(&p, b"{not json").unwrap();
        assert_eq!(MailSettings::load(&p), MailSettings::default());
    }
}
