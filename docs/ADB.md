# ADB: Android devices over USB and Wi-Fi

The **ADB** page in the TransferDaemon window (desktop; the tab is not on the phone) manages Android devices that
speak the Android Debug Bridge. It turns **ADB over Wi-Fi** on and off for a device, connects and disconnects it, and
keeps it connected, with no commands to type. The same operations are in `adbctl` for scripts.

The logic is the `transferd-adb` crate. The page is `transferd-ui-shared/src/pages/adb.rs`.

## What the page offers

- **Devices**: every device adb lists, over USB and over the network, merged into one row per device (USB state,
  Wi-Fi state and address). Devices you have used before stay in the list when they are unplugged or asleep.
- **Turn on Wi-Fi ADB** (needs the device on USB): reads the device's Wi-Fi address, runs `adb tcpip <port>`, waits for
  adbd to restart, runs `adb connect`, then runs a command on the device **over the network** to prove it works. It
  reports success only after that.
- **Connect / Disconnect**: `adb connect` to a device that is already in network mode; `adb disconnect`, which also
  stops it being reconnected automatically (the device stays in network mode).
- **Turn off (USB only)**: `adb usb`, which closes the network port on the device, then drops the connection and waits
  for the USB link to come back.
- **Connect by address**: for a device that is already in network mode and not in the list.
- **Status**: green dot when ADB over Wi-Fi is on and connected, amber when it is on but a device is not reachable,
  grey when everything is USB only. Plus the adb program in use and its version.
- **Security note**: shown on the page. While ADB over Wi-Fi is on, anyone on the same network can reach the port.
  Computers you already allowed ("Always allow from this computer") connect without a prompt; others make the device
  ask you. Turn it off when you are done.

## Settings

Saved in `adb.json`, in TransferDaemon's data folder (`%LOCALAPPDATA%\transferdaemon` on Windows,
`~/.local/share/transferdaemon` on Linux, `~/Library/Application Support/transferdaemon` on macOS; `TRANSFERD_DATA_DIR`
moves it, as it does for `control.json`).

| Setting | Default | What it does |
|---|---|---|
| Port | 5555 | The port `adb tcpip` listens on the next time a device is switched to Wi-Fi (1024 or higher). |
| Reconnect known devices automatically | on | A device you turned on that drops off the network (it slept, or Wi-Fi blipped) is connected again. Retries back off from 10 seconds to 5 minutes. |
| Turn Wi-Fi ADB back on over USB after a reboot | off | Plug a known device in over USB after it restarted and it is switched back to Wi-Fi mode. |
| adb program | automatic | A path to adb, when it is not found by itself. |

Turning a device off, or disconnecting it, in the page clears its "keep connected" flag, so neither automatic setting
brings it back.

### Reboots

Android 9 and older (including Fire tablets) have no "Wireless debugging" switch, and **ADB over Wi-Fi does not survive
a reboot**: after a restart the device is USB only until it is switched on again. With the re-enable setting on, plugging
it in is enough. With it off, use **Turn on Wi-Fi ADB** while it is plugged in. Android 11 and newer have wireless
debugging in the device's settings; those devices appear as network devices once paired with `adb pair`, and the page
lists and connects them, but pairing itself is done on the device.

### The monitor

The reconnect and re-enable settings are carried out by a monitor that runs inside the window process for as long as it
is open (it keeps running when the window is in the tray). It reads the settings every five seconds, so a change in
the page applies at once. With the window closed, nothing reconnects devices.

## Finding adb

In order: the path in the settings, `TRANSFERD_ADB`, an `adb` beside the app (or in a `platform-tools` folder beside
it, to bundle it), `ANDROID_SDK_ROOT` / `ANDROID_HOME`, `PATH`, the Android SDK folders, the winget
`Google.PlatformTools` package, Homebrew and the system folders. The page shows which one it used.

## adbctl

```
adbctl locate | list | enable <serial> [port] | disable <serial-or-addr> | connect <ip> [port]
adbctl disconnect <addr> | restore | watch | settings
```

It calls the same `perform` as the window, and shares its settings file.

## Tests

- `cargo test -p transferd-adb`: parsing of `adb devices -l`, `ip addr` and `adb connect` output, the on, off, connect
  and disconnect sequences, the reboot and reconnect planning with back-off, settings, and adb discovery, all against a
  scripted adb.
- `cargo test -p transferd-ui-shared`: the page draws in every state, and the tab lists.
- A test against a real device, off by default:
  `TRANSFERD_ADB_E2E_SERIAL=<usb serial> cargo test -p transferd-adb --test device_e2e -- --ignored --nocapture`.
  It turns Wi-Fi ADB off, checks the device is USB only, turns it on, runs a command over the network, disconnects and
  connects, and leaves it on.
