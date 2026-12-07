//! What the buttons do. The window and `adbctl` both call [`perform`], so what the window does is what the command
//! line does, and one set of tests covers both.

use crate::manager::{record_disabled, record_enabled, Manager};
use crate::settings::Settings;
use std::net::Ipv4Addr;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Switch ADB over Wi-Fi on for a device that is on USB (or change its port from the network).
    Enable {
        serial: String,
        model: String,
        port: u16,
    },
    /// Back to USB only. `usb` is the USB serial when it is plugged in; `addr` the network address when there is one.
    Disable {
        id: String,
        usb: Option<String>,
        addr: Option<String>,
    },
    /// Connect to a device whose ADB over Wi-Fi is on. `id` is the known device it belongs to, if any.
    Connect {
        id: Option<String>,
        ip: Ipv4Addr,
        port: u16,
    },
    /// Drop the network connection, and stop reconnecting it, but leave the device in network mode.
    Disconnect { id: Option<String>, addr: String },
    /// Remove a device from the settings.
    Forget { id: String },
}

/// Carry out one action and save what it changed. The answer is a sentence for the user either way.
pub fn perform(manager: &Manager, settings_path: &Path, action: Action) -> Result<String, String> {
    let save = |change: &dyn Fn(&mut Settings)| -> Result<(), String> {
        let mut settings = Settings::load(settings_path);
        change(&mut settings);
        settings.save(settings_path)
    };
    match action {
        Action::Enable {
            serial,
            model,
            port,
        } => {
            let on = manager
                .enable_wifi(&serial, port)
                .map_err(|e| e.to_string())?;
            save(&|s| record_enabled(s, &serial, &model, &on))?;
            Ok(format!(
                "ADB over Wi-Fi is on at {}. A command ran over the network to check it.",
                on.addr()
            ))
        }
        Action::Disable { id, usb, addr } => {
            manager
                .disable_wifi(usb.as_deref(), addr.as_deref())
                .map_err(|e| e.to_string())?;
            save(&|s| record_disabled(s, &id))?;
            Ok("ADB over Wi-Fi is off. The device is USB only.".to_string())
        }
        Action::Connect { id, ip, port } => {
            let addr = format!("{ip}:{port}");
            manager
                .connect(ip, port)
                .and_then(|_| manager.verify(&addr))
                .map_err(|e| e.to_string())?;
            if let Some(id) = id {
                save(&|s| {
                    let d = s.known_mut(&id);
                    d.ip = Some(ip.to_string());
                    d.port = port;
                    d.wifi = true;
                })?;
            }
            Ok(format!(
                "Connected to {addr}. A command ran over the network to check it."
            ))
        }
        Action::Disconnect { id, addr } => {
            manager.disconnect(&addr).map_err(|e| e.to_string())?;
            if let Some(id) = id {
                save(&|s| record_disabled(s, &id))?;
            }
            Ok(format!(
                "Disconnected from {addr}. It stays off until you connect it again."
            ))
        }
        Action::Forget { id } => {
            save(&|s| s.forget(&id))?;
            Ok("Removed from the list.".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::manager::fake::{manager, Fake};
    use crate::monitor::plan;
    use std::sync::Arc;

    fn path(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("transferd-adb-act-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("adb.json")
    }

    fn fire(f: &Fake) {
        f.on(&["tcpip"], "restarting in TCP mode port: 5555\n");
        f.on(&["usb"], "restarting in USB mode\n");
        f.on(
            &["inet", "addr"],
            "17: wlan0    inet 192.168.69.248/24 scope global wlan0\n",
        );
        f.on(&["connect"], "connected to 192.168.69.248:5555\n");
        f.on(&["echo"], "transferd-ok\n");
    }

    fn enable(m: &Manager, p: &Path) -> String {
        perform(
            m,
            p,
            Action::Enable {
                serial: "G8S1".into(),
                model: "KFTRWI".into(),
                port: 5555,
            },
        )
        .unwrap()
    }

    #[test]
    fn enable_then_disable_then_enable_again() {
        let p = path("cycle");
        let f: Arc<Fake> = Fake::new();
        fire(&f);
        let m = manager(&f);
        assert!(enable(&m, &p).contains("192.168.69.248:5555"));
        let s = Settings::load(&p);
        assert!(s.known("G8S1").unwrap().wifi);

        let msg = perform(
            &m,
            &p,
            Action::Disable {
                id: "G8S1".into(),
                usb: Some("G8S1".into()),
                addr: Some("192.168.69.248:5555".into()),
            },
        )
        .unwrap();
        assert!(msg.contains("USB only"));
        assert!(!Settings::load(&p).known("G8S1").unwrap().wifi);
        // The monitor must not undo it.
        assert!(plan(&Settings::load(&p), &[]).is_empty());

        assert!(enable(&m, &p).contains("is on"));
        assert!(Settings::load(&p).known("G8S1").unwrap().wifi);
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn disconnect_stops_the_reconnect_and_connect_resumes_it() {
        let p = path("disconnect");
        let f = Fake::new();
        fire(&f);
        let m = manager(&f);
        enable(&m, &p);
        perform(
            &m,
            &p,
            Action::Disconnect {
                id: Some("G8S1".into()),
                addr: "192.168.69.248:5555".into(),
            },
        )
        .unwrap();
        assert!(f
            .calls()
            .iter()
            .any(|c| c == "disconnect 192.168.69.248:5555"));
        assert!(plan(&Settings::load(&p), &[]).is_empty());
        perform(
            &m,
            &p,
            Action::Connect {
                id: Some("G8S1".into()),
                ip: "192.168.69.248".parse().unwrap(),
                port: 5555,
            },
        )
        .unwrap();
        assert!(Settings::load(&p).known("G8S1").unwrap().wifi);
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn a_failed_enable_saves_nothing() {
        let p = path("fail");
        let f = Fake::new();
        f.on(
            &["inet", "addr"],
            "1: lo    inet 127.0.0.1/8 scope host lo\n",
        );
        let e = perform(
            &manager(&f),
            &p,
            Action::Enable {
                serial: "G8S1".into(),
                model: String::new(),
                port: 5555,
            },
        )
        .unwrap_err();
        assert!(e.contains("Wi-Fi address"));
        assert!(!p.exists());
    }

    #[test]
    fn a_failed_connect_changes_nothing_and_manual_connect_is_not_remembered() {
        let p = path("connect");
        let f = Fake::new();
        f.on(&["connect"], "failed to connect to '10.0.0.7:5555'\n");
        let m = manager(&f);
        assert!(perform(
            &m,
            &p,
            Action::Connect {
                id: None,
                ip: "10.0.0.7".parse().unwrap(),
                port: 5555
            }
        )
        .is_err());
        f.clear();
        f.on(&["connect"], "connected to 10.0.0.7:5555\n");
        f.on(&["echo"], "transferd-ok\n");
        perform(
            &m,
            &p,
            Action::Connect {
                id: None,
                ip: "10.0.0.7".parse().unwrap(),
                port: 5555,
            },
        )
        .unwrap();
        assert!(Settings::load(&p).devices.is_empty());
    }

    #[test]
    fn forget_removes_the_device() {
        let p = path("forget");
        let f = Fake::new();
        fire(&f);
        let m = manager(&f);
        enable(&m, &p);
        perform(&m, &p, Action::Forget { id: "G8S1".into() }).unwrap();
        assert!(Settings::load(&p).devices.is_empty());
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }
}
