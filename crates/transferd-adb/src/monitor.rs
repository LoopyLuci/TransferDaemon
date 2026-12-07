//! Keeping known devices connected. [`plan`] decides, from the saved settings and what adb lists, which devices need
//! restoring; [`Monitor`] does it, backing off devices that stay unreachable.

use crate::manager::{record_enabled, Device, Manager};
use crate::parse::Kind;
use crate::settings::Settings;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A known device whose ADB over Wi-Fi has to be brought back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restore {
    pub serial: String,
    pub model: String,
    pub ip: Ipv4Addr,
    pub port: u16,
    /// Its network entry is listed but not usable (offline), so drop it before connecting.
    pub stale: bool,
    /// Try `adb connect` (the auto-reconnect setting).
    pub reconnect: bool,
    /// Plugged in over USB, and allowed to switch Wi-Fi mode back on from there (the auto re-enable setting).
    pub reenable: bool,
}

/// What a tick did to one device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub serial: String,
    pub ok: bool,
    pub message: String,
}

pub fn plan(settings: &Settings, devices: &[Device]) -> Vec<Restore> {
    let mut out = Vec::new();
    for k in settings.devices.iter().filter(|k| k.wifi) {
        let Some(ip) = k.ip.as_deref().and_then(|ip| ip.parse::<Ipv4Addr>().ok()) else {
            continue;
        };
        let addr = format!("{ip}:{}", k.port);
        let net = devices
            .iter()
            .find(|d| d.kind == Kind::Network && d.serial == addr);
        if net.is_some_and(Device::ready) {
            continue;
        }
        let usb_ready = devices
            .iter()
            .any(|d| d.kind == Kind::Usb && d.serial == k.serial && d.ready());
        let reconnect = settings.auto_reconnect;
        let reenable = settings.auto_reenable && usb_ready;
        if !reconnect && !reenable {
            continue;
        }
        out.push(Restore {
            serial: k.serial.clone(),
            model: k.model.clone(),
            ip,
            port: k.port,
            stale: net.is_some(),
            reconnect,
            reenable,
        });
    }
    out
}

pub struct Monitor {
    manager: Arc<Manager>,
    settings_path: PathBuf,
    /// Per device: when it may be tried again, and how many tries in a row have failed.
    backoff: HashMap<String, (Instant, u32)>,
}

const FIRST_WAIT: Duration = Duration::from_secs(10);
const LONGEST_WAIT: Duration = Duration::from_secs(300);

impl Monitor {
    pub fn new(manager: Arc<Manager>, settings_path: PathBuf) -> Self {
        Self {
            manager,
            settings_path,
            backoff: HashMap::new(),
        }
    }

    /// One look at the devices, and a restore for each known device that needs one and is not backing off.
    /// Settings are read each time, so a change in the window applies on the next tick.
    pub fn tick(&mut self, now: Instant) -> Vec<Event> {
        let settings = Settings::load(&self.settings_path);
        if !settings.auto_reconnect && !settings.auto_reenable {
            self.backoff.clear();
            return Vec::new();
        }
        let Ok(devices) = self.manager.devices() else {
            return Vec::new();
        };
        let needed = plan(&settings, &devices);
        self.backoff
            .retain(|serial, _| needed.iter().any(|r| &r.serial == serial));
        let mut events = Vec::new();
        for r in needed {
            if self
                .backoff
                .get(&r.serial)
                .is_some_and(|(next, _)| now < *next)
            {
                continue;
            }
            let result = self.restore(&r);
            let fails = self.backoff.get(&r.serial).map(|(_, n)| *n).unwrap_or(0);
            match result {
                Ok(how) => {
                    self.backoff.remove(&r.serial);
                    events.push(Event {
                        serial: r.serial.clone(),
                        ok: true,
                        message: how,
                    });
                }
                Err(why) => {
                    let fails = fails + 1;
                    let wait = (FIRST_WAIT * 2u32.saturating_pow(fails - 1)).min(LONGEST_WAIT);
                    self.backoff.insert(r.serial.clone(), (now + wait, fails));
                    // One line for the first miss and for each doubling, not one every few seconds.
                    if fails.is_power_of_two() {
                        events.push(Event {
                            serial: r.serial.clone(),
                            ok: false,
                            message: why,
                        });
                    }
                }
            }
        }
        events
    }

    fn restore(&self, r: &Restore) -> Result<String, String> {
        let addr = format!("{}:{}", r.ip, r.port);
        let mut why = String::new();
        if r.reconnect {
            if r.stale {
                let _ = self.manager.disconnect(&addr);
            }
            match self
                .manager
                .connect(r.ip, r.port)
                .and_then(|_| self.manager.verify(&addr))
            {
                Ok(()) => return Ok(format!("Reconnected to {} at {addr}.", label(r))),
                Err(e) => why = e.to_string(),
            }
        }
        if r.reenable {
            return match self.manager.enable_wifi(&r.serial, r.port) {
                Ok(on) => {
                    let mut settings = Settings::load(&self.settings_path);
                    record_enabled(&mut settings, &r.serial, &r.model, &on);
                    let _ = settings.save(&self.settings_path);
                    Ok(format!(
                        "Switched {} back to ADB over Wi-Fi at {}.",
                        label(r),
                        on.addr()
                    ))
                }
                Err(e) => Err(e.to_string()),
            };
        }
        Err(why)
    }
}

fn label(r: &Restore) -> &str {
    if r.model.is_empty() {
        &r.serial
    } else {
        &r.model
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::manager::fake::{manager, Fake};
    use crate::parse;
    use crate::settings::KnownDevice;

    fn dev(serial: &str, state: &str) -> Device {
        Device {
            serial: serial.into(),
            state: state.into(),
            model: "KFTRWI".into(),
            kind: parse::kind_of(serial),
        }
    }

    fn settings(wifi: bool, reconnect: bool, reenable: bool) -> Settings {
        Settings {
            auto_reconnect: reconnect,
            auto_reenable: reenable,
            devices: vec![KnownDevice {
                serial: "G8S1".into(),
                model: "KFTRWI".into(),
                ip: Some("192.168.69.248".into()),
                port: 5555,
                wifi,
                last_seen: 0,
            }],
            ..Settings::default()
        }
    }

    #[test]
    fn a_connected_device_needs_nothing() {
        assert!(plan(
            &settings(true, true, true),
            &[dev("192.168.69.248:5555", "device")]
        )
        .is_empty());
    }

    #[test]
    fn a_dropped_device_is_reconnected_when_the_option_is_on() {
        let p = plan(&settings(true, true, false), &[]);
        assert_eq!(p.len(), 1);
        assert!(p[0].reconnect && !p[0].reenable && !p[0].stale);
        assert!(plan(&settings(true, false, false), &[]).is_empty());
    }

    #[test]
    fn a_device_the_user_turned_off_is_left_alone() {
        assert!(plan(&settings(false, true, true), &[dev("G8S1", "device")]).is_empty());
    }

    #[test]
    fn reenable_needs_the_device_on_usb_and_the_option() {
        let usb = [dev("G8S1", "device")];
        assert!(plan(&settings(true, false, true), &usb)[0].reenable);
        assert!(plan(&settings(true, false, true), &[]).is_empty());
        assert!(plan(&settings(true, false, false), &usb).is_empty());
        // Unauthorised over USB: cannot run adb tcpip yet.
        assert!(plan(&settings(true, false, true), &[dev("G8S1", "unauthorized")]).is_empty());
    }

    #[test]
    fn an_offline_network_entry_is_marked_stale() {
        let p = plan(
            &settings(true, true, false),
            &[dev("192.168.69.248:5555", "offline")],
        );
        assert!(p[0].stale);
    }

    fn setup(name: &str, s: &Settings) -> (Arc<Fake>, Monitor, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("transferd-adb-mon-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("adb.json");
        s.save(&path).unwrap();
        let f = Fake::new();
        let m = Monitor::new(Arc::new(manager(&f)), path.clone());
        (f, m, path)
    }

    #[test]
    fn a_tick_reconnects_a_dropped_device() {
        let (f, mut m, path) = setup("reconnect", &settings(true, true, false));
        f.on(&["devices"], "List of devices attached\n");
        f.on(&["connect"], "connected to 192.168.69.248:5555\n");
        f.on(&["echo"], "transferd-ok\n");
        let ev = m.tick(Instant::now());
        assert_eq!(ev.len(), 1);
        assert!(
            ev[0].ok && ev[0].message.contains("Reconnected"),
            "{:?}",
            ev[0]
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn after_a_reboot_the_usb_device_is_switched_back_to_wifi_and_remembered() {
        let (f, mut m, path) = setup("reenable", &settings(true, true, true));
        f.on(
            &["devices"],
            "List of devices attached\nG8S1  device model:KFTRWI transport_id:1\n",
        );
        // Wi-Fi mode is off after the reboot, so connecting fails; USB is in, so it is switched on from there.
        f.on(&["tcpip"], "restarting in TCP mode port: 5555\n");
        f.on(
            &["inet", "addr"],
            "17: wlan0    inet 192.168.69.99/24 scope global wlan0\n",
        );
        f.on(&["echo"], "transferd-ok\n");
        // First connect (the reconnect attempt) fails, the ones after tcpip work: scripted by address.
        f.on(
            &["connect", "192.168.69.248:5555"],
            "failed to connect to '192.168.69.248:5555': Connection refused\n",
        );
        f.on(
            &["connect", "192.168.69.99:5555"],
            "connected to 192.168.69.99:5555\n",
        );
        let ev = m.tick(Instant::now());
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert!(
            ev[0].ok && ev[0].message.contains("back to ADB over Wi-Fi"),
            "{:?}",
            ev[0]
        );
        // The new address (the router gave the tablet a different one) is saved.
        assert_eq!(
            Settings::load(&path).known("G8S1").unwrap().ip.as_deref(),
            Some("192.168.69.99")
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_unreachable_device_backs_off_and_logs_sparingly() {
        let (f, mut m, path) = setup("backoff", &settings(true, true, false));
        f.on(&["devices"], "List of devices attached\n");
        f.on(
            &["connect"],
            "failed to connect to '192.168.69.248:5555': Connection refused\n",
        );
        let t0 = Instant::now();
        let first = m.tick(t0);
        assert_eq!(first.len(), 1);
        assert!(!first[0].ok);
        let tries = |f: &Fake| {
            f.calls()
                .iter()
                .filter(|c| c.starts_with("connect"))
                .count()
        };
        let n = tries(&f);
        // Inside the wait: nothing is tried.
        assert!(m.tick(t0 + Duration::from_secs(5)).is_empty());
        assert_eq!(tries(&f), n);
        // After it: tried again (second failure is logged, the third is not).
        assert_eq!(m.tick(t0 + Duration::from_secs(11)).len(), 1);
        assert!(m.tick(t0 + Duration::from_secs(40)).is_empty());
        assert!(tries(&f) > n);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn with_both_options_off_nothing_runs() {
        let (f, mut m, path) = setup("off", &settings(true, false, false));
        assert!(m.tick(Instant::now()).is_empty());
        assert!(f.calls().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
