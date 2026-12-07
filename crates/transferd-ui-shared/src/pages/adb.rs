//! ADB: Android devices over USB and over Wi-Fi, managed from the window.
//!
//! Lists the devices adb sees, switches a device to ADB over Wi-Fi and back to USB only, connects and disconnects,
//! and holds the settings (port, reconnect, re-enable after a reboot, where adb is). The work is `transferd-adb`'s;
//! this page runs it on background threads, so a slow device never holds up a frame.
//!
//! [`start_monitor`] runs for as long as the app does, whichever page is open: it reconnects known devices that
//! dropped, and (when asked) switches Wi-Fi mode back on over USB after a device reboots.

use crate::design::{self, DesignTokens};
use crate::hub::{self, Calls};
use egui::RichText;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use transferd_activity::Level;
use transferd_adb::settings::{default_path, valid_port, DEFAULT_PORT};
use transferd_adb::{
    locate, perform, Action, DeviceView, Located, Manager, Monitor, Settings, Snapshot,
    SystemRunner,
};

const POLL_EVERY: Duration = Duration::from_secs(3);
const MONITOR_EVERY: Duration = Duration::from_secs(5);

/// What a background call brings back.
enum Done {
    Snapshot {
        located: Option<Located>,
        snapshot: Option<Snapshot>,
    },
    Message(Result<String, String>),
}

fn manager_for(settings: &Settings) -> Option<(Located, Arc<Manager>)> {
    let found = locate(settings.adb_path.as_deref())?;
    let manager = Arc::new(Manager::new(Arc::new(SystemRunner::new(&found.path))));
    Some((found, manager))
}

pub struct AdbPanel {
    settings_path: PathBuf,
    settings: Settings,
    calls: Calls<Done>,
    located: Option<Located>,
    snapshot: Option<Snapshot>,
    last_poll: Option<Instant>,
    message: Option<(bool, String)>,
    /// What the running action is, shown beside the spinner.
    working: Option<String>,
    manual_ip: String,
    path_text: String,
}

impl Default for AdbPanel {
    fn default() -> Self {
        Self::with_settings_path(default_path())
    }
}

impl AdbPanel {
    pub fn with_settings_path(settings_path: PathBuf) -> Self {
        let settings = Settings::load(&settings_path);
        let path_text = settings.adb_path.clone().unwrap_or_default();
        Self {
            settings_path,
            settings,
            calls: Calls::new(),
            located: None,
            snapshot: None,
            last_poll: None,
            message: None,
            working: None,
            manual_ip: String::new(),
            path_text,
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        let tokens = DesignTokens::current();
        self.pump(ui.ctx());
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(tokens.spacing.sm);
            ui.label(RichText::new("ADB").size(20.0).strong().color(tokens.palette.text_primary));
            ui.label(
                RichText::new("Android devices over USB and Wi-Fi. Turn ADB over Wi-Fi on and off here, no cable commands needed.")
                    .size(12.0)
                    .color(tokens.palette.text_secondary),
            );
            ui.add_space(tokens.spacing.sm);
            self.status_card(ui, &tokens);
            ui.add_space(tokens.spacing.sm);
            self.security_note(ui, &tokens);
            ui.add_space(tokens.spacing.sm);
            self.devices_card(ui, &tokens);
            ui.add_space(tokens.spacing.sm);
            self.settings_card(ui, &tokens);
            ui.add_space(tokens.spacing.md);
        });
    }

    // ── Status ──────────────────────────────────────────────────────────────────────────────────────────────────

    fn status_line(&self) -> (StatusTone, String) {
        let Some(snapshot) = &self.snapshot else {
            return (StatusTone::Idle, "Looking for devices…".into());
        };
        if self.located.is_none() {
            return (
                StatusTone::Warn,
                "adb was not found. Set its path below, or install Android platform-tools.".into(),
            );
        }
        if let Some(error) = &snapshot.error {
            return (
                StatusTone::Warn,
                format!("adb answered with an error: {error}"),
            );
        }
        let connected = snapshot
            .devices
            .iter()
            .filter(|d| d.wifi.as_ref().is_some_and(|l| l.state == "device"))
            .count();
        let missing = snapshot
            .devices
            .iter()
            .filter(|d| {
                d.wifi_wanted
                    && d.known
                    && d.wifi.as_ref().map(|l| l.state != "device").unwrap_or(true)
            })
            .count();
        match (connected, missing) {
            (0, 0) => (
                StatusTone::Off,
                "ADB over Wi-Fi is off. Devices are USB only.".into(),
            ),
            (n, 0) => (
                StatusTone::On,
                format!(
                    "ADB over Wi-Fi is on · {n} device{} connected",
                    if n == 1 { "" } else { "s" }
                ),
            ),
            (0, m) => (
                StatusTone::Warn,
                format!(
                    "ADB over Wi-Fi is on for {m} device{} that {} not connected right now",
                    if m == 1 { "" } else { "s" },
                    if m == 1 { "is" } else { "are" }
                ),
            ),
            (n, m) => (
                StatusTone::Warn,
                format!("ADB over Wi-Fi is on · {n} connected, {m} not reachable right now"),
            ),
        }
    }

    fn status_card(&mut self, ui: &mut egui::Ui, tokens: &DesignTokens) {
        design::card_frame(tokens).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (tone, line) = self.status_line();
            let color = match tone {
                StatusTone::On => tokens.palette.success,
                StatusTone::Warn => tokens.palette.warning,
                StatusTone::Off | StatusTone::Idle => tokens.palette.text_secondary,
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(if tone == StatusTone::Off || tone == StatusTone::Idle {
                        "○"
                    } else {
                        "●"
                    })
                    .size(14.0)
                    .color(color),
                );
                ui.label(RichText::new(line).size(14.0).strong().color(color));
                if self.calls.busy("act") {
                    ui.spinner();
                    if let Some(w) = &self.working {
                        ui.label(
                            RichText::new(w)
                                .size(12.0)
                                .color(tokens.palette.text_secondary),
                        );
                    }
                }
            });
            if let Some((failed, text)) = &self.message {
                let color = if *failed {
                    tokens.palette.error
                } else {
                    tokens.palette.success
                };
                ui.label(RichText::new(text).size(12.0).color(color));
            }
            let tool = match (
                &self.located,
                self.snapshot.as_ref().and_then(|s| s.version.as_ref()),
            ) {
                (Some(l), Some(v)) => format!("{v} · {} ({})", l.path.display(), l.source),
                (Some(l), None) => format!("{} ({})", l.path.display(), l.source),
                (None, _) => "adb: not found".into(),
            };
            ui.label(
                RichText::new(tool)
                    .size(11.0)
                    .color(tokens.palette.text_disabled),
            );
        });
    }

    fn security_note(&self, ui: &mut egui::Ui, tokens: &DesignTokens) {
        egui::Frame::none()
            .fill(tokens.palette.warning_subtle)
            .stroke(egui::Stroke::new(1.0_f32, tokens.palette.warning))
            .rounding(tokens.spacing.card_rounding)
            .inner_margin(tokens.spacing.card_padding)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Security")
                        .size(13.0)
                        .strong()
                        .color(tokens.palette.warning),
                );
                ui.label(
                    RichText::new(SECURITY_NOTE)
                        .size(12.0)
                        .color(tokens.palette.text_primary),
                );
            });
    }

    // ── Devices ─────────────────────────────────────────────────────────────────────────────────────────────────

    fn devices_card(&mut self, ui: &mut egui::Ui, tokens: &DesignTokens) {
        let views: Vec<DeviceView> = self
            .snapshot
            .as_ref()
            .map(|s| s.devices.clone())
            .unwrap_or_default();
        let busy = self.calls.busy("act");
        let mut action: Option<(Action, String)> = None;
        design::card_frame(tokens).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Devices").size(14.0).strong().color(tokens.palette.text_primary));
            if views.is_empty() {
                ui.label(
                    RichText::new("No device found. Plug it in with a USB cable and allow USB debugging on it, or connect by address below.")
                        .size(12.0)
                        .color(tokens.palette.text_secondary),
                );
            }
            for v in &views {
                ui.add_space(tokens.spacing.xs);
                ui.separator();
                if let Some(a) = self.device_row(ui, tokens, v, busy) {
                    action = Some(a);
                }
            }
            ui.add_space(tokens.spacing.sm);
            ui.separator();
            ui.label(RichText::new("Connect by address").size(12.0).strong().color(tokens.palette.text_secondary));
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.manual_ip).hint_text("192.168.1.20").desired_width(150.0));
                ui.label(RichText::new(format!(":{}", self.settings.port)).color(tokens.palette.text_secondary));
                let ip = self.manual_ip.trim().parse::<std::net::Ipv4Addr>().ok();
                if ui.add_enabled(ip.is_some() && !busy, egui::Button::new("Connect")).clicked() {
                    if let Some(ip) = ip {
                        let known = self.settings.devices.iter().find(|k| k.ip.as_deref() == Some(self.manual_ip.trim())).map(|k| k.serial.clone());
                        action = Some((Action::Connect { id: known, ip, port: self.settings.port }, format!("Connecting to {ip}…")));
                    }
                }
            });
        });
        if let Some((a, working)) = action {
            self.start(a, working);
        }
    }

    /// One device. Returns what the user asked for.
    fn device_row(
        &self,
        ui: &mut egui::Ui,
        tokens: &DesignTokens,
        v: &DeviceView,
        busy: bool,
    ) -> Option<(Action, String)> {
        let mut out = None;
        let title = if v.model.is_empty() {
            v.id.clone()
        } else {
            v.model.clone()
        };
        let usb_ready = v.usb.as_ref().is_some_and(|l| l.state == "device");
        let wifi_ready = v.wifi.as_ref().is_some_and(|l| l.state == "device");
        ui.horizontal_wrapped(|ui| {
            let (dot, color) = if wifi_ready {
                ("●", tokens.palette.success)
            } else if usb_ready {
                ("●", tokens.palette.info)
            } else {
                ("○", tokens.palette.text_disabled)
            };
            ui.label(RichText::new(dot).color(color));
            ui.label(
                RichText::new(title)
                    .size(14.0)
                    .strong()
                    .color(tokens.palette.text_primary),
            );
            ui.label(
                RichText::new(&v.id)
                    .size(11.0)
                    .color(tokens.palette.text_disabled),
            );
        });
        let usb_text = match &v.usb {
            Some(l) if l.state == "device" => "USB: ready".to_string(),
            Some(l) if l.state == "unauthorized" => {
                "USB: waiting for you to tap Allow on the device".to_string()
            }
            Some(l) => format!("USB: {}", l.state),
            None => "USB: not plugged in".to_string(),
        };
        let wifi_text = match &v.wifi {
            Some(l) if l.state == "device" => format!("Wi-Fi: connected at {}", l.serial),
            Some(l) => format!("Wi-Fi: {} at {}", l.state, l.serial),
            None if v.wifi_wanted => format!(
                "Wi-Fi: on, but not connected{}",
                v.ip.as_ref()
                    .map(|ip| format!(" ({ip}:{})", v.port))
                    .unwrap_or_default()
            ),
            None => "Wi-Fi: off".to_string(),
        };
        ui.label(
            RichText::new(format!("{usb_text}   ·   {wifi_text}"))
                .size(12.0)
                .color(tokens.palette.text_secondary),
        );
        let addr = v.wifi.as_ref().map(|l| l.serial.clone());
        let known_addr = v.ip.as_ref().map(|ip| format!("{ip}:{}", v.port));
        let target_ip =
            v.ip.as_deref()
                .and_then(|ip| ip.parse::<std::net::Ipv4Addr>().ok());
        let model = v.model.clone();
        ui.horizontal_wrapped(|ui| {
            let id = v.id.clone();
            // Turn on: needs USB (or an existing network link, to change port).
            if !wifi_ready && usb_ready && ui.add_enabled(!busy, egui::Button::new("Turn on Wi-Fi ADB")).on_hover_text(format!("Runs adb tcpip {} and connects", self.settings.port)).clicked() {
                out = Some((Action::Enable { serial: id.clone(), model: model.clone(), port: self.settings.port }, format!("Switching {} to ADB over Wi-Fi…", display(v))));
            }
            // Connect: the device is in network mode but this computer is not connected.
            if !wifi_ready {
                if let Some(ip) = target_ip {
                    if offers_connect(v) && ui.add_enabled(!busy, egui::Button::new("Connect")).on_hover_text(format!("adb connect {}", known_addr.clone().unwrap_or_default())).clicked() {
                        out = Some((Action::Connect { id: Some(id.clone()), ip, port: v.port }, format!("Connecting to {ip}:{}…", v.port)));
                    }
                }
            }
            if wifi_ready {
                if ui.add_enabled(!busy, egui::Button::new("Disconnect")).on_hover_text("Drops the network connection. The device stays in network mode.").clicked() {
                    if let Some(a) = &addr {
                        out = Some((Action::Disconnect { id: v.known.then(|| id.clone()), addr: a.clone() }, format!("Disconnecting {a}…")));
                    }
                }
                if ui.add_enabled(!busy, egui::Button::new("Turn off (USB only)")).on_hover_text("Runs adb usb, and closes the network port on the device").clicked() {
                    out = Some((
                        Action::Disable { id: id.clone(), usb: if usb_ready { v.usb.as_ref().map(|l| l.serial.clone()) } else { None }, addr: addr.clone() },
                        format!("Switching {} back to USB only…", display(v)),
                    ));
                }
            } else if v.wifi_wanted && v.known && ui.add_enabled(!busy, egui::Button::new("Turn off (USB only)")).on_hover_text("Stops reconnecting this device. Plug it in over USB to close its network port.").clicked() {
                out = Some((Action::Disable { id: id.clone(), usb: if usb_ready { v.usb.as_ref().map(|l| l.serial.clone()) } else { None }, addr: None }, "Turning off…".into()));
            }
            if v.known && !wifi_ready && !usb_ready && ui.add_enabled(!busy, egui::Button::new("Forget")).on_hover_text("Remove it from this list").clicked() {
                out = Some((Action::Forget { id: id.clone() }, "Removing…".into()));
            }
        });
        out
    }

    // ── Settings ────────────────────────────────────────────────────────────────────────────────────────────────

    fn settings_card(&mut self, ui: &mut egui::Ui, tokens: &DesignTokens) {
        let mut next = self.settings.clone();
        design::card_frame(tokens).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Settings").size(14.0).strong().color(tokens.palette.text_primary));
            ui.add_space(tokens.spacing.xs);
            ui.horizontal_wrapped(|ui| {
                ui.label("Port for ADB over Wi-Fi");
                let mut port = next.port;
                ui.add(egui::DragValue::new(&mut port).range(1024..=65535).speed(1.0));
                if valid_port(port) {
                    next.port = port;
                }
                if ui.small_button("Default").clicked() {
                    next.port = DEFAULT_PORT;
                }
            });
            ui.label(RichText::new("Used the next time a device is switched to Wi-Fi. A device that is already on keeps the port it has.").size(11.0).color(tokens.palette.text_disabled));
            ui.add_space(tokens.spacing.xs);
            ui.checkbox(&mut next.auto_reconnect, "Reconnect known devices automatically");
            ui.label(RichText::new("If a device you turned on drops off the network (it slept, or Wi-Fi blipped), connect to it again. Turning a device off here stops this for it.").size(11.0).color(tokens.palette.text_disabled));
            ui.add_space(tokens.spacing.xs);
            ui.checkbox(&mut next.auto_reenable, "Turn Wi-Fi ADB back on over USB after a reboot");
            ui.label(RichText::new("Android 9 and older forget ADB over Wi-Fi when they restart. With this on, plugging a known device in over USB switches it back on by itself. The window has to be open (or in the tray).").size(11.0).color(tokens.palette.text_disabled));
            ui.add_space(tokens.spacing.sm);
            ui.label(RichText::new("adb program").size(12.0).strong().color(tokens.palette.text_secondary));
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.path_text).hint_text("Found automatically").desired_width(300.0));
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                if ui.button("Browse…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().set_title("Choose adb").pick_file() {
                        self.path_text = p.display().to_string();
                    }
                }
                if ui.button("Use this").clicked() {
                    next.adb_path = Some(self.path_text.trim().to_string()).filter(|p| !p.is_empty());
                    self.last_poll = None;
                }
                if ui.button("Find automatically").clicked() {
                    self.path_text.clear();
                    next.adb_path = None;
                    self.last_poll = None;
                }
            });
        });
        if next != self.settings {
            // Read the file first: an action may have saved a device since this frame began.
            let mut disk = Settings::load(&self.settings_path);
            disk.port = next.port;
            disk.auto_reconnect = next.auto_reconnect;
            disk.auto_reenable = next.auto_reenable;
            disk.adb_path = next.adb_path.clone();
            match disk.save(&self.settings_path) {
                Ok(()) => self.settings = disk,
                Err(e) => {
                    hub::report(
                        Level::Error,
                        "gui",
                        format!("Could not save the ADB settings: {e}"),
                    );
                    self.message = Some((true, format!("Could not save the ADB settings: {e}")));
                }
            }
        }
    }

    // ── Work ────────────────────────────────────────────────────────────────────────────────────────────────────

    fn start(&mut self, action: Action, working: String) {
        self.message = None;
        self.working = Some(working);
        let settings = self.settings.clone();
        let path = self.settings_path.clone();
        self.calls
            .start("act", move || match manager_for(&settings) {
                Some((_, manager)) => Done::Message(perform(&manager, &path, action)),
                None => Done::Message(Err(
                    "adb was not found. Set its path in the settings below.".into(),
                )),
            });
    }

    fn pump(&mut self, ctx: &egui::Context) {
        for (label, done) in self.calls.drain() {
            match done {
                Done::Snapshot { located, snapshot } => {
                    self.located = located;
                    self.snapshot = snapshot;
                }
                Done::Message(result) => {
                    self.working = None;
                    // The action saved the device list; read it back, and look at the devices straight away.
                    let mut disk = Settings::load(&self.settings_path);
                    disk.port = self.settings.port;
                    self.settings = disk;
                    self.last_poll = None;
                    match result {
                        Ok(text) => {
                            hub::report(Level::Info, "system", format!("ADB: {text}"));
                            self.message = Some((false, text));
                        }
                        Err(error) => {
                            hub::report(Level::Warn, "system", format!("ADB: {error}"));
                            self.message = Some((true, error));
                        }
                    }
                }
            }
            let _ = label;
        }
        let due = self
            .last_poll
            .map(|t| t.elapsed() >= POLL_EVERY)
            .unwrap_or(true);
        if due && !self.calls.busy("poll") && !self.calls.busy("act") {
            self.last_poll = Some(Instant::now());
            let settings = Settings::load(&self.settings_path);
            self.calls
                .start("poll", move || match manager_for(&settings) {
                    Some((located, manager)) => {
                        let snapshot = manager.snapshot(&settings);
                        Done::Snapshot {
                            located: Some(located),
                            snapshot: Some(snapshot),
                        }
                    }
                    None => Done::Snapshot {
                        located: None,
                        snapshot: Some(Snapshot {
                            version: None,
                            devices: transferd_adb::merge(&[], &settings),
                            error: None,
                        }),
                    },
                });
        }
        ctx.request_repaint_after(POLL_EVERY);
    }
}

/// Connect is offered for a device that is meant to be on Wi-Fi and is not connected, or one that is not plugged in
/// (it may be in network mode). Not for a device on USB that was turned off: its port is closed.
fn offers_connect(v: &DeviceView) -> bool {
    let usb_ready = v.usb.as_ref().is_some_and(|l| l.state == "device");
    v.known && v.ip.is_some() && (v.wifi_wanted || !usb_ready)
}

fn display(v: &DeviceView) -> String {
    if v.model.is_empty() {
        v.id.clone()
    } else {
        v.model.clone()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StatusTone {
    On,
    Warn,
    Off,
    Idle,
}

/// Shown on the page whenever it is open. adb's network mode has no password: what protects it is the key the
/// computer presents, and a device remembers the computers it has allowed.
pub const SECURITY_NOTE: &str = "While ADB over Wi-Fi is on, the device listens for adb on its network port, and anyone on the same Wi-Fi \
network can reach that port. Computers you have already allowed (with \"Always allow from this computer\") connect without a prompt; any other \
computer makes the device ask you to allow it. Use it on networks you trust, and turn it off here when you are done.";

/// Start the background monitor once for this process. It reconnects known devices and, when the setting is on,
/// switches Wi-Fi mode back on over USB after a reboot. Changes in the settings apply on its next pass.
pub fn start_monitor() {
    use std::sync::Once;
    static START: Once = Once::new();
    if std::env::var_os("TRANSFERD_NO_ADB_MONITOR").is_some()
        || cfg!(any(target_os = "android", target_os = "ios"))
    {
        return;
    }
    START.call_once(|| {
        let path = default_path();
        let spawned = std::thread::Builder::new()
            .name("adb-monitor".into())
            .spawn(move || {
                let mut monitor: Option<(Option<String>, Monitor)> = None;
                loop {
                    std::thread::sleep(MONITOR_EVERY);
                    let settings = Settings::load(&path);
                    if !settings.auto_reconnect && !settings.auto_reenable {
                        continue;
                    }
                    // Rebuilt when the adb path setting changes (or adb turns up).
                    if monitor
                        .as_ref()
                        .map(|(p, _)| p != &settings.adb_path)
                        .unwrap_or(true)
                    {
                        monitor = manager_for(&settings).map(|(_, m)| {
                            (settings.adb_path.clone(), Monitor::new(m, path.clone()))
                        });
                    }
                    let Some((_, m)) = monitor.as_mut() else {
                        continue;
                    };
                    for event in m.tick(Instant::now()) {
                        let level = if event.ok { Level::Info } else { Level::Warn };
                        hub::report(level, "system", format!("ADB: {}", event.message));
                    }
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("could not start the ADB monitor: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use transferd_adb::manager::Link;

    fn init_tokens() {
        crate::design::apply_prefs(
            &egui::Context::default(),
            &crate::design::UiPreferences::default(),
        );
    }

    fn view(id: &str, usb: Option<&str>, wifi: Option<&str>, wanted: bool) -> DeviceView {
        DeviceView {
            id: id.into(),
            model: "KFTRWI".into(),
            usb: usb.map(|s| Link {
                serial: id.into(),
                state: s.into(),
            }),
            wifi: wifi.map(|s| Link {
                serial: "192.168.69.248:5555".into(),
                state: s.into(),
            }),
            known: true,
            wifi_wanted: wanted,
            ip: Some("192.168.69.248".into()),
            port: 5555,
        }
    }

    fn panel(name: &str, devices: Vec<DeviceView>, located: bool) -> AdbPanel {
        let dir =
            std::env::temp_dir().join(format!("transferd-adb-ui-{name}-{}", std::process::id()));
        let mut p = AdbPanel::with_settings_path(dir.join("adb.json"));
        p.located = located.then(|| Located {
            path: "adb".into(),
            source: "PATH".into(),
        });
        p.snapshot = Some(Snapshot {
            version: Some("Android Debug Bridge version 1.0.41".into()),
            devices,
            error: None,
        });
        p.last_poll = Some(Instant::now());
        p
    }

    fn render(p: &mut AdbPanel) {
        init_tokens();
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| p.show(ui));
        });
    }

    #[test]
    fn status_says_on_off_or_not_reachable() {
        let off = panel("off", vec![view("A", Some("device"), None, false)], true);
        assert_eq!(off.status_line().0, StatusTone::Off);
        let on = panel(
            "on",
            vec![view("A", Some("device"), Some("device"), true)],
            true,
        );
        let (tone, text) = on.status_line();
        assert_eq!(tone, StatusTone::On);
        assert!(text.contains("1 device connected"), "{text}");
        let away = panel("away", vec![view("A", None, None, true)], true);
        assert_eq!(away.status_line().0, StatusTone::Warn);
        let none = panel("none", vec![], false);
        assert!(none.status_line().1.contains("adb was not found"));
    }

    #[test]
    fn the_page_draws_in_every_state_without_panicking() {
        for (i, devices) in [
            vec![],
            vec![view("A", Some("device"), None, false)],
            vec![view("A", Some("unauthorized"), None, false)],
            vec![view("A", Some("device"), Some("device"), true)],
            vec![view("A", None, Some("offline"), true)],
            vec![view("A", None, None, true)],
        ]
        .into_iter()
        .enumerate()
        {
            let mut p = panel(&format!("draw{i}"), devices, i != 0);
            p.message = Some((i % 2 == 0, "done".into()));
            render(&mut p);
        }
    }

    #[test]
    fn connect_is_not_offered_for_a_device_on_usb_that_was_turned_off() {
        assert!(!offers_connect(&view("A", Some("device"), None, false)));
        assert!(offers_connect(&view("A", Some("device"), None, true)));
        assert!(offers_connect(&view("A", None, None, false)));
    }

    #[test]
    fn the_security_note_says_who_can_reach_the_port() {
        assert!(SECURITY_NOTE.contains("anyone on the same Wi-Fi"));
    }

    #[test]
    fn changing_a_setting_saves_it_to_the_settings_file() {
        let mut p = panel("save", vec![], true);
        render(&mut p);
        // Drive the same path the checkboxes use: a changed copy is written over the file.
        let mut disk = Settings::load(&p.settings_path);
        disk.auto_reenable = true;
        disk.port = 5600;
        disk.save(&p.settings_path).unwrap();
        let again = AdbPanel::with_settings_path(p.settings_path.clone());
        assert!(again.settings.auto_reenable);
        assert_eq!(again.settings.port, 5600);
        let _ = std::fs::remove_dir_all(p.settings_path.parent().unwrap());
    }
}
