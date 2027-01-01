//! The saved settings, `adb.json` in TransferDaemon's data folder (the folder the daemon's `control.json` is in;
//! `TRANSFERD_DATA_DIR` moves both).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 5555;

/// A device the user has switched to ADB over Wi-Fi at some point. Keyed by its USB serial number.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownDevice {
    pub serial: String,
    #[serde(default)]
    pub model: String,
    /// Its Wi-Fi address when ADB over Wi-Fi was last switched on.
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default = "default_port")]
    pub port: u16,
    /// The user wants ADB over Wi-Fi on for this device. Turning it off in the window clears this, which is what
    /// stops the reconnect and the re-enable below from bringing it back.
    #[serde(default)]
    pub wifi: bool,
    #[serde(default)]
    pub last_seen: u64,
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The port `adb tcpip` listens on when a device is switched to Wi-Fi.
    pub port: u16,
    /// Reconnect known devices that dropped off the network (a sleeping tablet, a Wi-Fi blip).
    pub auto_reconnect: bool,
    /// When a known device is plugged in over USB after a reboot, switch ADB over Wi-Fi back on.
    pub auto_reenable: bool,
    /// Where adb is, when it is not found by itself.
    pub adb_path: Option<String>,
    pub devices: Vec<KnownDevice>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            auto_reconnect: true,
            auto_reenable: false,
            adb_path: None,
            devices: Vec::new(),
        }
    }
}

pub fn data_dir() -> PathBuf {
    std::env::var_os("TRANSFERD_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::data_local_dir().unwrap_or_else(|| PathBuf::from(".")))
        .join("transferdaemon")
}

pub fn default_path() -> PathBuf {
    data_dir().join("adb.json")
}

/// A usable adb port. Below 1024 needs root on the device, and adb's own range is wider than anything sensible.
pub fn valid_port(port: u16) -> bool {
    port >= 1024
}

impl Settings {
    /// Read the file. A missing or unreadable file gives the defaults (a bad file must not stop the window).
    pub fn load(path: &Path) -> Settings {
        let mut s: Settings = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        if !valid_port(s.port) {
            s.port = DEFAULT_PORT;
        }
        s
    }

    /// Write the file, whole or not at all (a temp file, then a rename).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)
            .map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("could not save {}: {e}", path.display()))
    }

    pub fn known(&self, serial: &str) -> Option<&KnownDevice> {
        self.devices.iter().find(|d| d.serial == serial)
    }

    /// Find or add the entry for `serial`.
    pub fn known_mut(&mut self, serial: &str) -> &mut KnownDevice {
        if let Some(i) = self.devices.iter().position(|d| d.serial == serial) {
            return &mut self.devices[i];
        }
        self.devices.push(KnownDevice {
            serial: serial.to_string(),
            model: String::new(),
            ip: None,
            port: self.port,
            wifi: false,
            last_seen: 0,
        });
        let last = self.devices.len() - 1;
        &mut self.devices[last]
    }

    pub fn forget(&mut self, serial: &str) {
        self.devices.retain(|d| d.serial != serial);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("transferd-adb-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("adb.json")
    }

    #[test]
    fn defaults_are_port_5555_reconnect_on_reenable_off() {
        let s = Settings::default();
        assert_eq!(s.port, 5555);
        assert!(s.auto_reconnect);
        assert!(!s.auto_reenable);
    }

    #[test]
    fn saved_settings_come_back() {
        let path = temp("roundtrip");
        let mut s = Settings {
            port: 5600,
            auto_reenable: true,
            ..Settings::default()
        };
        let d = s.known_mut("G8S1");
        d.ip = Some("192.168.69.248".into());
        d.wifi = true;
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path), s);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_missing_or_broken_file_gives_defaults() {
        let path = temp("broken");
        assert_eq!(Settings::load(&path), Settings::default());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_older_file_with_fewer_fields_still_loads_and_a_bad_port_is_replaced() {
        let path = temp("old");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"port": 80, "devices": [{"serial": "A", "wifi": true}]}"#,
        )
        .unwrap();
        let s = Settings::load(&path);
        assert_eq!(s.port, 5555);
        assert!(s.auto_reconnect);
        assert_eq!(s.devices[0].port, 5555);
        assert!(s.devices[0].wifi);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn known_mut_adds_once_and_forget_removes() {
        let mut s = Settings::default();
        s.known_mut("A").wifi = true;
        s.known_mut("A").model = "Fire".into();
        assert_eq!(s.devices.len(), 1);
        assert_eq!(s.known("A").unwrap().model, "Fire");
        s.forget("A");
        assert!(s.known("A").is_none());
    }

    #[test]
    fn ports_under_1024_are_refused() {
        assert!(!valid_port(80));
        assert!(valid_port(1024));
        assert!(valid_port(5555));
    }
}
