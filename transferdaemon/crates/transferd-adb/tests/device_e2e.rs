//! Against a real device. Skipped unless a device is plugged in and `TRANSFERD_ADB_E2E_SERIAL` names it:
//!
//!   TRANSFERD_ADB_E2E_SERIAL=<usb serial> cargo test -p transferd-adb --test device_e2e -- --ignored --nocapture
//!
//! It goes through the same `perform` the window uses: turn Wi-Fi ADB off, check the device is USB only, turn it on,
//! check a command runs over the network, disconnect, connect. It leaves ADB over Wi-Fi on and connected.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use transferd_adb::{locate, perform, Action, Manager, Settings, SystemRunner};

#[test]
#[ignore = "needs a real device"]
fn toggle_wifi_adb_end_to_end() {
    let Ok(serial) = std::env::var("TRANSFERD_ADB_E2E_SERIAL") else {
        return;
    };
    let found = locate(None).expect("adb not found");
    let m = Manager::new(Arc::new(SystemRunner::new(found.path)));
    let path = std::env::temp_dir()
        .join(format!("transferd-adb-e2e-{}", std::process::id()))
        .join("adb.json");
    let model = m
        .devices()
        .unwrap()
        .into_iter()
        .find(|d| d.serial == serial)
        .map(|d| d.model)
        .unwrap_or_default();

    let on = perform(
        &m,
        &path,
        Action::Enable {
            serial: serial.clone(),
            model: model.clone(),
            port: 5555,
        },
    )
    .unwrap();
    println!("{on}");
    let known = Settings::load(&path).known(&serial).cloned().unwrap();
    let addr = format!("{}:{}", known.ip.unwrap(), known.port);

    perform(
        &m,
        &path,
        Action::Disable {
            id: serial.clone(),
            usb: Some(serial.clone()),
            addr: Some(addr.clone()),
        },
    )
    .unwrap();
    assert!(
        !m.devices().unwrap().iter().any(|d| d.serial == addr),
        "the network link is still listed"
    );
    assert!(
        m.devices()
            .unwrap()
            .iter()
            .any(|d| d.serial == serial && d.ready()),
        "the USB link is gone"
    );

    perform(
        &m,
        &path,
        Action::Enable {
            serial: serial.clone(),
            model,
            port: 5555,
        },
    )
    .unwrap();
    m.verify(&addr).unwrap();
    perform(
        &m,
        &path,
        Action::Disconnect {
            id: Some(serial.clone()),
            addr: addr.clone(),
        },
    )
    .unwrap();
    assert!(!m.devices().unwrap().iter().any(|d| d.serial == addr));
    let ip = addr.split(':').next().unwrap().parse().unwrap();
    perform(
        &m,
        &path,
        Action::Connect {
            id: Some(serial),
            ip,
            port: 5555,
        },
    )
    .unwrap();
    m.verify(&addr).unwrap();
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
