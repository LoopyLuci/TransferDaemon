//! `adbctl`: the ADB manager from a terminal, the same code the window uses. Handy for scripts and for checking the
//! window's result.
//!
//!   adbctl locate | list | enable <serial> [port] | disable <serial-or-addr> | connect <ip> [port]
//!   adbctl disconnect <addr> | restore | watch | settings

use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};
use transferd_adb::parse::{kind_of, split_addr, Kind};
use transferd_adb::settings::default_path;
use transferd_adb::{locate, perform, Action, Manager, Monitor, Settings, SystemRunner};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("adbctl: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let path = default_path();
    let settings = Settings::load(&path);
    let found = locate(settings.adb_path.as_deref())
        .ok_or("adb was not found. Install Android platform-tools or set TRANSFERD_ADB")?;
    let manager = Arc::new(Manager::new(Arc::new(SystemRunner::new(&found.path))));
    let a = |i: usize| args.get(i).map(String::as_str);
    let port_at = |i: usize, default: u16| -> Result<u16, String> {
        a(i).map(|p| p.parse::<u16>().map_err(|_| format!("{p} is not a port")))
            .unwrap_or(Ok(default))
    };
    let known_addr = |id: &str| {
        settings
            .known(id)
            .and_then(|k| k.ip.as_ref().map(|ip| format!("{ip}:{}", k.port)))
    };
    match a(0) {
        Some("locate") => println!("{} ({})", found.path.display(), found.source),
        Some("list") => {
            let snap = manager.snapshot(&settings);
            println!("{}", snap.version.unwrap_or_default());
            if let Some(e) = snap.error {
                return Err(e);
            }
            for d in snap.devices {
                let usb = d.usb.as_ref().map(|l| l.state.as_str()).unwrap_or("-");
                let wifi = d.wifi.as_ref().map(|l| format!("{} {}", l.serial, l.state)).unwrap_or_else(|| "-".into());
                println!("{:<18} {:<14} usb: {:<12} wifi: {:<32} keep connected: {}", d.id, d.model, usb, wifi, d.wifi_wanted);
            }
        }
        Some("enable") => {
            let serial = a(1).ok_or("enable <serial> [port]")?.to_string();
            let port = port_at(2, settings.port)?;
            let model = manager.devices().map_err(|e| e.to_string())?.into_iter().find(|d| d.serial == serial).map(|d| d.model).unwrap_or_default();
            println!("{}", perform(&manager, &path, Action::Enable { serial, model, port })?);
        }
        Some("disable") => {
            let id = a(1).ok_or("disable <serial-or-addr>")?.to_string();
            let devices = manager.devices().map_err(|e| e.to_string())?;
            let usb = devices.iter().find(|d| d.serial == id && d.ready() && kind_of(&d.serial) == Kind::Usb).map(|d| d.serial.clone());
            let addr = known_addr(&id).or_else(|| split_addr(&id).map(|_| id.clone()));
            println!("{}", perform(&manager, &path, Action::Disable { id, usb, addr })?);
        }
        Some("connect") => {
            let ip = a(1).ok_or("connect <ip> [port]")?.parse().map_err(|_| "that is not an IPv4 address".to_string())?;
            let port = port_at(2, settings.port)?;
            let id = settings.devices.iter().find(|k| k.ip.as_deref() == a(1)).map(|k| k.serial.clone());
            println!("{}", perform(&manager, &path, Action::Connect { id, ip, port })?);
        }
        Some("disconnect") => {
            let addr = a(1).ok_or("disconnect <addr>")?.to_string();
            let id = settings.devices.iter().find(|k| known_addr(&k.serial).as_deref() == Some(addr.as_str())).map(|k| k.serial.clone());
            println!("{}", perform(&manager, &path, Action::Disconnect { id, addr })?);
        }
        Some("restore") => {
            for e in Monitor::new(manager, path).tick(Instant::now()) {
                println!("{}: {}", if e.ok { "ok" } else { "failed" }, e.message);
            }
        }
        Some("watch") => {
            let mut monitor = Monitor::new(manager, path);
            loop {
                for e in monitor.tick(Instant::now()) {
                    println!("{}: {}", if e.ok { "ok" } else { "failed" }, e.message);
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        }
        Some("settings") => println!("{}", serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?),
        _ => return Err("usage: adbctl locate | list | enable <serial> [port] | disable <serial-or-addr> | connect <ip> [port] | disconnect <addr> | restore | watch | settings".into()),
    }
    Ok(())
}
