//! The operations on adb: list devices, switch ADB over Wi-Fi on and off, connect and disconnect, and the merged
//! view of devices the window shows.

use crate::parse::{self, Kind, RawDevice};
use crate::runner::{AdbError, Runner};
use crate::settings::{valid_port, Settings};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

const QUICK: Duration = Duration::from_secs(10);
const SLOW: Duration = Duration::from_secs(20);

/// A device adb lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub serial: String,
    pub state: String,
    pub model: String,
    pub kind: Kind,
}

impl Device {
    pub fn ready(&self) -> bool {
        self.state == "device"
    }
    fn from_raw(r: RawDevice) -> Device {
        let kind = r.kind();
        Device {
            model: r.model.or(r.product).unwrap_or_default(),
            serial: r.serial,
            state: r.state,
            kind,
        }
    }
}

/// The result of switching a device to ADB over Wi-Fi.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiOn {
    pub ip: Ipv4Addr,
    pub port: u16,
}

impl WifiOn {
    pub fn addr(&self) -> String {
        format!("{}:{}", self.ip, self.port)
    }
}

pub struct Manager {
    runner: Arc<dyn Runner>,
    /// How long to wait for a device's adbd to restart, between tries.
    settle: Duration,
    /// Whether anything is listening at an address (so a sleeping device is not waited on for adb's long timeout).
    probe: Arc<dyn Fn(Ipv4Addr, u16) -> bool + Send + Sync>,
}

fn tcp_probe(ip: Ipv4Addr, port: u16) -> bool {
    TcpStream::connect_timeout(&SocketAddr::from((ip, port)), Duration::from_millis(1500)).is_ok()
}

impl Manager {
    pub fn new(runner: Arc<dyn Runner>) -> Self {
        Self {
            runner,
            settle: Duration::from_millis(1500),
            probe: Arc::new(tcp_probe),
        }
    }

    pub fn with_settle(mut self, settle: Duration) -> Self {
        self.settle = settle;
        self
    }

    pub fn with_probe(
        mut self,
        probe: impl Fn(Ipv4Addr, u16) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.probe = Arc::new(probe);
        self
    }

    /// adb's version line, e.g. `Android Debug Bridge version 1.0.41`.
    pub fn version(&self) -> Result<String, AdbError> {
        let out = self.runner.run(&["version"], QUICK)?;
        Ok(out.stdout.lines().next().unwrap_or("").trim().to_string())
    }

    pub fn devices(&self) -> Result<Vec<Device>, AdbError> {
        let out = self.runner.run(&["devices", "-l"], QUICK)?;
        if !out.ok {
            return Err(AdbError::Failed(out.text()));
        }
        Ok(parse::parse_devices(&out.stdout)
            .into_iter()
            .map(Device::from_raw)
            .collect())
    }

    /// The Wi-Fi address of a device that adb can reach.
    pub fn wifi_ip(&self, serial: &str) -> Result<Ipv4Addr, AdbError> {
        if let Some((ip, _)) = parse::split_addr(serial) {
            return Ok(ip);
        }
        let out = self.runner.run(
            &[
                "-s", serial, "shell", "ip", "-o", "-f", "inet", "addr", "show",
            ],
            QUICK,
        )?;
        let mut addrs = parse::parse_ip_addr(&out.stdout);
        if addrs.is_empty() {
            let out = self.runner.run(
                &[
                    "-s", serial, "shell", "ip", "-f", "inet", "addr", "show", "wlan0",
                ],
                QUICK,
            )?;
            addrs = parse::parse_ip_addr(&out.stdout);
        }
        parse::pick_wifi_ip(&addrs)
            .ok_or_else(|| AdbError::Failed("The device has no Wi-Fi address. Connect it to the same Wi-Fi network as this computer.".into()))
    }

    /// `adb connect`, after a quick look at whether the port answers.
    pub fn connect(&self, ip: Ipv4Addr, port: u16) -> Result<(), AdbError> {
        if !(self.probe)(ip, port) {
            return Err(AdbError::Failed(format!("Nothing answers at {ip}:{port}. The device is off, asleep, on another network, or ADB over Wi-Fi is off.")));
        }
        self.connect_raw(ip, port)
    }

    fn connect_raw(&self, ip: Ipv4Addr, port: u16) -> Result<(), AdbError> {
        let addr = format!("{ip}:{port}");
        let out = self.runner.run(&["connect", &addr], SLOW)?;
        parse::parse_connect(&out.text()).map_err(AdbError::Failed)
    }

    pub fn disconnect(&self, addr: &str) -> Result<(), AdbError> {
        self.runner.run(&["disconnect", addr], QUICK)?;
        Ok(())
    }

    /// A command that has to run on the device, to prove the link works.
    pub fn verify(&self, addr: &str) -> Result<(), AdbError> {
        let out = self
            .runner
            .run(&["-s", addr, "shell", "echo", "transferd-ok"], QUICK)?;
        if out.stdout.contains("transferd-ok") {
            Ok(())
        } else {
            Err(AdbError::Failed(format!(
                "{addr} is connected but did not run a command: {}",
                out.text()
            )))
        }
    }

    /// Switch a device to ADB over Wi-Fi: `adb tcpip`, wait for adbd to restart, `adb connect`, and run a command over
    /// the network to prove it. `serial` is the device's USB serial (a `ip:port` serial works too, to change port).
    pub fn enable_wifi(&self, serial: &str, port: u16) -> Result<WifiOn, AdbError> {
        if !valid_port(port) {
            return Err(AdbError::Failed(format!(
                "Port {port} is not usable. Choose 1024 or higher."
            )));
        }
        let ip = self.wifi_ip(serial)?;
        let on = WifiOn { ip, port };
        let addr = on.addr();
        let out = self
            .runner
            .run(&["-s", serial, "tcpip", &port.to_string()], SLOW)?;
        let text = out.text();
        if !out.ok || text.to_lowercase().contains("error") {
            return Err(AdbError::Failed(format!(
                "The device did not switch to network mode: {text}"
            )));
        }
        // adbd restarts, which drops any transport that was on the old port.
        let mut last = String::from("no answer");
        for _ in 0..8 {
            std::thread::sleep(self.settle);
            let _ = self.disconnect(&addr);
            match self.connect_raw(ip, port).and_then(|_| self.verify(&addr)) {
                Ok(()) => return Ok(on),
                Err(e) => last = e.to_string(),
            }
        }
        Err(AdbError::Failed(format!(
            "The device switched to network mode but {addr} would not connect: {last}"
        )))
    }

    /// Back to USB only: `adb usb` (through USB when it is plugged in, else through the network link), then drop the
    /// network connection.
    pub fn disable_wifi(
        &self,
        usb_serial: Option<&str>,
        addr: Option<&str>,
    ) -> Result<(), AdbError> {
        let target = usb_serial
            .or(addr)
            .ok_or_else(|| AdbError::Failed("No device to switch back to USB.".into()))?;
        let out = self.runner.run(&["-s", target, "usb"], SLOW)?;
        let text = out.text();
        if !out.ok || text.to_lowercase().contains("error") {
            return Err(AdbError::Failed(format!(
                "The device did not switch back to USB: {text}"
            )));
        }
        if let Some(addr) = addr {
            // adbd takes a moment to restart, and adb keeps re-listing a dropped network link as offline until then.
            for _ in 0..6 {
                std::thread::sleep(self.settle);
                let _ = self.disconnect(addr);
                if !self
                    .devices()
                    .map(|d| d.iter().any(|d| d.serial == addr))
                    .unwrap_or(false)
                {
                    break;
                }
            }
        }
        // The USB link drops while adbd restarts and takes several seconds to come back. Wait for it, so the next look
        // at the devices shows the device on USB (best effort: a device that was never on USB is not waited for).
        if let Some(serial) = usb_serial {
            for _ in 0..12 {
                if self
                    .devices()
                    .map(|d| d.iter().any(|d| d.serial == serial && d.ready()))
                    .unwrap_or(false)
                {
                    break;
                }
                std::thread::sleep(self.settle);
            }
        }
        Ok(())
    }

    /// Everything the ADB page needs, in one call.
    pub fn snapshot(&self, settings: &Settings) -> Snapshot {
        let version = self.version().ok();
        match self.devices() {
            Ok(devices) => Snapshot {
                version,
                devices: merge(&devices, settings),
                error: None,
            },
            Err(e) => Snapshot {
                version,
                devices: merge(&[], settings),
                error: Some(e.to_string()),
            },
        }
    }
}

/// The remembered facts about a device after ADB over Wi-Fi was switched on.
pub fn record_enabled(settings: &mut Settings, serial: &str, model: &str, on: &WifiOn) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let d = settings.known_mut(serial);
    if !model.is_empty() {
        d.model = model.to_string();
    }
    d.ip = Some(on.ip.to_string());
    d.port = on.port;
    d.wifi = true;
    d.last_seen = now;
}

/// The user turned ADB over Wi-Fi off: stop the reconnect and the re-enable from undoing that.
pub fn record_disabled(settings: &mut Settings, serial: &str) {
    if settings.known(serial).is_some() {
        settings.known_mut(serial).wifi = false;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// The serial adb uses for this link (the USB serial, or `ip:port`).
    pub serial: String,
    pub state: String,
}

/// One physical device, with whichever links it has right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceView {
    /// The USB serial for a known device; `ip:port` for a device only seen on the network.
    pub id: String,
    pub model: String,
    pub usb: Option<Link>,
    pub wifi: Option<Link>,
    /// The user has used ADB over Wi-Fi with it (it is in the settings).
    pub known: bool,
    /// ADB over Wi-Fi is meant to be on for it.
    pub wifi_wanted: bool,
    pub ip: Option<String>,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub version: Option<String>,
    pub devices: Vec<DeviceView>,
    pub error: Option<String>,
}

/// Join the USB and network entries of one device, and add the known devices that are not attached.
pub fn merge(devices: &[Device], settings: &Settings) -> Vec<DeviceView> {
    let mut used = vec![false; devices.len()];
    let mut views: Vec<DeviceView> = Vec::new();
    let find_net = |addr: &str, used: &[bool]| {
        devices
            .iter()
            .enumerate()
            .find(|(i, d)| !used[*i] && d.serial == addr)
            .map(|(i, _)| i)
    };
    let link = |d: &Device| Link {
        serial: d.serial.clone(),
        state: d.state.clone(),
    };

    for (i, d) in devices
        .iter()
        .enumerate()
        .filter(|(_, d)| d.kind == Kind::Usb)
    {
        used[i] = true;
        let known = settings.known(&d.serial);
        let mut view = DeviceView {
            id: d.serial.clone(),
            model: if d.model.is_empty() {
                known.map(|k| k.model.clone()).unwrap_or_default()
            } else {
                d.model.clone()
            },
            usb: Some(link(d)),
            wifi: None,
            known: known.is_some(),
            wifi_wanted: known.map(|k| k.wifi).unwrap_or(false),
            ip: known.and_then(|k| k.ip.clone()),
            port: known.map(|k| k.port).unwrap_or(settings.port),
        };
        if let Some(addr) = known.and_then(|k| k.ip.as_ref().map(|ip| format!("{ip}:{}", k.port))) {
            if let Some(j) = find_net(&addr, &used) {
                used[j] = true;
                view.wifi = Some(link(&devices[j]));
            }
        }
        views.push(view);
    }
    for (i, d) in devices.iter().enumerate() {
        if used[i] || d.kind != Kind::Network {
            continue;
        }
        used[i] = true;
        let known = settings.devices.iter().find(|k| {
            k.ip.as_ref()
                .map(|ip| format!("{ip}:{}", k.port))
                .as_deref()
                == Some(d.serial.as_str())
        });
        match known {
            Some(k) if views.iter().any(|v| v.id == k.serial) => {
                // Its USB entry was already built above and looked for this link; nothing left to attach.
            }
            Some(k) => views.push(DeviceView {
                id: k.serial.clone(),
                model: if d.model.is_empty() {
                    k.model.clone()
                } else {
                    d.model.clone()
                },
                usb: None,
                wifi: Some(link(d)),
                known: true,
                wifi_wanted: k.wifi,
                ip: k.ip.clone(),
                port: k.port,
            }),
            None => {
                let (ip, port) = parse::split_addr(&d.serial)
                    .map(|(ip, p)| (Some(ip.to_string()), p))
                    .unwrap_or((None, settings.port));
                views.push(DeviceView {
                    id: d.serial.clone(),
                    model: d.model.clone(),
                    usb: None,
                    wifi: Some(link(d)),
                    known: false,
                    wifi_wanted: true,
                    ip,
                    port,
                });
            }
        }
    }
    for k in &settings.devices {
        if !views.iter().any(|v| v.id == k.serial) {
            views.push(DeviceView {
                id: k.serial.clone(),
                model: k.model.clone(),
                usb: None,
                wifi: None,
                known: true,
                wifi_wanted: k.wifi,
                ip: k.ip.clone(),
                port: k.port,
            });
        }
    }
    views.sort_by(|a, b| (a.model.to_lowercase(), &a.id).cmp(&(b.model.to_lowercase(), &b.id)));
    views
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use crate::runner::Output;
    use std::sync::Mutex;

    /// A scripted adb: each rule is (words the argument list must contain, the answer). The first match answers.
    pub struct Fake {
        pub rules: Mutex<Vec<(Vec<String>, Output)>>,
        pub calls: Mutex<Vec<String>>,
    }

    impl Fake {
        pub fn new() -> Arc<Fake> {
            Arc::new(Fake {
                rules: Mutex::new(Vec::new()),
                calls: Mutex::new(Vec::new()),
            })
        }
        pub fn on(&self, words: &[&str], stdout: &str) {
            self.rules.lock().unwrap().push((
                words.iter().map(|w| w.to_string()).collect(),
                Output {
                    ok: true,
                    stdout: stdout.into(),
                    stderr: String::new(),
                },
            ));
        }
        pub fn fail(&self, words: &[&str], stderr: &str) {
            self.rules.lock().unwrap().push((
                words.iter().map(|w| w.to_string()).collect(),
                Output {
                    ok: false,
                    stdout: String::new(),
                    stderr: stderr.into(),
                },
            ));
        }
        pub fn clear(&self) {
            self.rules.lock().unwrap().clear();
        }
        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Runner for Fake {
        fn run(&self, args: &[&str], _t: Duration) -> Result<Output, AdbError> {
            self.calls.lock().unwrap().push(args.join(" "));
            for (words, out) in self.rules.lock().unwrap().iter() {
                if words.iter().all(|w| args.contains(&w.as_str())) {
                    return Ok(out.clone());
                }
            }
            Ok(Output {
                ok: true,
                ..Output::default()
            })
        }
    }

    pub fn manager(fake: &Arc<Fake>) -> Manager {
        Manager::new(fake.clone())
            .with_settle(Duration::ZERO)
            .with_probe(|_, _| true)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::fake::*;
    use super::*;
    use crate::settings::KnownDevice;

    const IP_ADDR: &str =
        "17: wlan0    inet 192.168.69.248/24 brd 192.168.69.255 scope global wlan0\n";

    fn script_ok(f: &Fake) {
        f.on(&["tcpip"], "restarting in TCP mode port: 5555\n");
        f.on(&["usb"], "restarting in USB mode\n");
        f.on(&["inet", "addr"], IP_ADDR);
        f.on(&["connect"], "connected to 192.168.69.248:5555\n");
        f.on(&["echo"], "transferd-ok\n");
    }

    #[test]
    fn enabling_switches_connects_and_proves_it_with_a_command() {
        let f = Fake::new();
        script_ok(&f);
        let m = manager(&f);
        let on = m.enable_wifi("G8S1", 5555).unwrap();
        assert_eq!(on.addr(), "192.168.69.248:5555");
        let calls = f.calls();
        let at = |needle: &str| calls.iter().position(|c| c.contains(needle)).unwrap();
        assert!(at("tcpip 5555") < at("connect 192.168.69.248:5555"));
        assert!(at("connect 192.168.69.248:5555") < at("echo"));
    }

    #[test]
    fn enabling_uses_the_chosen_port() {
        let f = Fake::new();
        script_ok(&f);
        f.on(&["connect"], "connected to 192.168.69.248:5600\n");
        let on = manager(&f).enable_wifi("G8S1", 5600).unwrap();
        assert_eq!(on.port, 5600);
        assert!(f.calls().iter().any(|c| c == "-s G8S1 tcpip 5600"));
    }

    #[test]
    fn a_low_port_is_refused_before_anything_runs() {
        let f = Fake::new();
        assert!(manager(&f).enable_wifi("G8S1", 80).is_err());
        assert!(f.calls().is_empty());
    }

    #[test]
    fn a_device_without_wifi_says_so() {
        let f = Fake::new();
        f.on(
            &["inet", "addr"],
            "1: lo    inet 127.0.0.1/8 scope host lo\n",
        );
        let e = manager(&f)
            .enable_wifi("G8S1", 5555)
            .unwrap_err()
            .to_string();
        assert!(e.contains("no Wi-Fi address"), "{e}");
        assert!(!f.calls().iter().any(|c| c.contains("tcpip")));
    }

    #[test]
    fn enabling_retries_until_adbd_is_back() {
        let f = Fake::new();
        script_ok(&f);
        // The first connect answers with a failure, then the rules are replaced by a good one.
        f.clear();
        f.on(&["tcpip"], "restarting in TCP mode port: 5555\n");
        f.on(&["inet", "addr"], IP_ADDR);
        f.on(&["echo"], "transferd-ok\n");
        f.on(
            &["connect"],
            "failed to connect to '192.168.69.248:5555': Connection refused\n",
        );
        let m = manager(&f);
        let err = m.enable_wifi("G8S1", 5555).unwrap_err().to_string();
        assert!(err.contains("would not connect"), "{err}");
        assert_eq!(
            f.calls()
                .iter()
                .filter(|c| c.starts_with("connect"))
                .count(),
            8
        );
    }

    #[test]
    fn a_connect_that_says_connected_but_cannot_run_a_command_is_a_failure() {
        let f = Fake::new();
        script_ok(&f);
        f.clear();
        f.on(&["tcpip"], "restarting in TCP mode port: 5555\n");
        f.on(&["inet", "addr"], IP_ADDR);
        f.on(&["connect"], "connected to 192.168.69.248:5555\n");
        f.on(&["echo"], "error: device offline\n");
        assert!(manager(&f).enable_wifi("G8S1", 5555).is_err());
    }

    #[test]
    fn a_tcpip_error_is_reported() {
        let f = Fake::new();
        f.on(&["inet", "addr"], IP_ADDR);
        f.fail(&["tcpip"], "error: device unauthorized.");
        let e = manager(&f)
            .enable_wifi("G8S1", 5555)
            .unwrap_err()
            .to_string();
        assert!(e.contains("unauthorized"), "{e}");
    }

    #[test]
    fn disabling_uses_usb_when_plugged_in_then_drops_the_network_link() {
        let f = Fake::new();
        script_ok(&f);
        manager(&f)
            .disable_wifi(Some("G8S1"), Some("192.168.69.248:5555"))
            .unwrap();
        let calls = f.calls();
        assert_eq!(calls[0], "-s G8S1 usb");
        assert!(calls.iter().any(|c| c == "disconnect 192.168.69.248:5555"));
    }

    #[test]
    fn disabling_a_network_only_device_goes_through_the_network_link() {
        let f = Fake::new();
        script_ok(&f);
        manager(&f)
            .disable_wifi(None, Some("192.168.69.248:5555"))
            .unwrap();
        assert_eq!(f.calls()[0], "-s 192.168.69.248:5555 usb");
        assert!(manager(&f).disable_wifi(None, None).is_err());
    }

    #[test]
    fn connect_checks_that_something_answers_first() {
        let f = Fake::new();
        script_ok(&f);
        let m = Manager::new(f.clone())
            .with_settle(Duration::ZERO)
            .with_probe(|_, _| false);
        let e = m
            .connect("192.168.69.248".parse().unwrap(), 5555)
            .unwrap_err()
            .to_string();
        assert!(e.contains("Nothing answers"), "{e}");
        assert!(f.calls().is_empty());
    }

    #[test]
    fn devices_come_from_adb_devices() {
        let f = Fake::new();
        f.on(&["devices"], "List of devices attached\nG8S1  device model:KFTRWI transport_id:1\n192.168.69.248:5555  device model:KFTRWI transport_id:2\n");
        let d = manager(&f).devices().unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!(d[1].kind, Kind::Network);
    }

    fn dev(serial: &str, state: &str, model: &str) -> Device {
        Device {
            serial: serial.into(),
            state: state.into(),
            model: model.into(),
            kind: parse::kind_of(serial),
        }
    }

    fn known(serial: &str, ip: &str, wifi: bool) -> KnownDevice {
        KnownDevice {
            serial: serial.into(),
            model: "KFTRWI".into(),
            ip: Some(ip.into()),
            port: 5555,
            wifi,
            last_seen: 0,
        }
    }

    #[test]
    fn usb_and_network_entries_of_a_known_device_become_one_row() {
        let s = Settings {
            devices: vec![known("G8S1", "192.168.69.248", true)],
            ..Settings::default()
        };
        let v = merge(
            &[
                dev("G8S1", "device", "KFTRWI"),
                dev("192.168.69.248:5555", "device", "KFTRWI"),
                dev("emulator-5554", "device", ""),
            ],
            &s,
        );
        assert_eq!(v.len(), 1);
        assert!(v[0].usb.is_some() && v[0].wifi.is_some() && v[0].known);
    }

    #[test]
    fn a_known_device_seen_only_on_the_network_is_one_row_without_usb() {
        let s = Settings {
            devices: vec![known("G8S1", "192.168.69.248", true)],
            ..Settings::default()
        };
        let v = merge(&[dev("192.168.69.248:5555", "device", "KFTRWI")], &s);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].id, "G8S1");
        assert!(v[0].usb.is_none() && v[0].wifi.is_some());
    }

    #[test]
    fn an_unknown_network_device_gets_its_own_row_and_an_absent_known_device_still_shows() {
        let s = Settings {
            devices: vec![known("G8S1", "192.168.69.248", true)],
            ..Settings::default()
        };
        let v = merge(&[dev("10.0.0.7:5555", "device", "Pixel")], &s);
        assert_eq!(v.len(), 2);
        let pixel = v.iter().find(|d| d.id == "10.0.0.7:5555").unwrap();
        assert!(!pixel.known && pixel.wifi.is_some());
        let fire = v.iter().find(|d| d.id == "G8S1").unwrap();
        assert!(fire.usb.is_none() && fire.wifi.is_none() && fire.wifi_wanted);
    }

    #[test]
    fn a_usb_device_that_was_never_switched_is_not_known() {
        let v = merge(&[dev("ABC", "device", "Pixel")], &Settings::default());
        assert_eq!(v.len(), 1);
        assert!(!v[0].known && !v[0].wifi_wanted);
        assert_eq!(v[0].port, 5555);
    }

    #[test]
    fn recording_enable_and_disable_updates_the_wanted_flag() {
        let mut s = Settings::default();
        record_enabled(
            &mut s,
            "G8S1",
            "KFTRWI",
            &WifiOn {
                ip: "192.168.69.248".parse().unwrap(),
                port: 5600,
            },
        );
        let k = s.known("G8S1").unwrap();
        assert!(
            k.wifi
                && k.port == 5600
                && k.ip.as_deref() == Some("192.168.69.248")
                && k.last_seen > 0
        );
        record_disabled(&mut s, "G8S1");
        assert!(!s.known("G8S1").unwrap().wifi);
        record_disabled(&mut s, "never-seen");
        assert!(s.known("never-seen").is_none());
    }
}
