//! Android Debug Bridge, managed from TransferDaemon: find `adb`, list the devices on USB and on the network, switch a
//! device to ADB over Wi-Fi and back to USB only, and keep known devices connected.
//!
//! * [`runner`]: runs `adb` (a trait, so tests use a scripted fake).
//! * [`parse`]: reads `adb devices -l`, `ip addr` and `adb connect` output.
//! * [`locate`]: finds `adb` on this machine.
//! * [`settings`]: the saved settings (`adb.json` in TransferDaemon's data folder).
//! * [`manager`]: the operations, and [`manager::merge`], the view of devices the window shows.
//! * [`monitor`]: what to do about known devices that dropped (reconnect, or re-enable over USB after a reboot).
//!
//! Android 9 and older have no "Wireless debugging" switch. A device is moved to the network with `adb tcpip <port>`
//! while it is on USB, and goes back to USB only with `adb usb`. The network mode does not survive a reboot, which is
//! what [`monitor`] and the "re-enable over USB" setting are for.

pub mod actions;
pub mod locate;
pub mod manager;
pub mod monitor;
pub mod parse;
pub mod runner;
pub mod settings;

pub use actions::{perform, Action};
pub use locate::{locate, Located};
pub use manager::{merge, Device, DeviceView, Manager, Snapshot, WifiOn};
pub use monitor::{Event, Monitor};
pub use runner::{AdbError, Output, Runner, SystemRunner};
pub use settings::{KnownDevice, Settings, DEFAULT_PORT};
