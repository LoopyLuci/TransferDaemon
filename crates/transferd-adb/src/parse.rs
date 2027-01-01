//! Reading adb's and the device's text output.

use std::net::Ipv4Addr;

/// How a device is attached to adb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Usb,
    /// `ip:port`, from `adb connect`, or a wireless-debugging (mDNS) entry.
    Network,
    Emulator,
}

/// One line of `adb devices -l`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawDevice {
    pub serial: String,
    /// `device`, `offline`, `unauthorized`, `no permissions`, ...
    pub state: String,
    pub model: Option<String>,
    pub product: Option<String>,
    pub transport_id: Option<String>,
}

impl RawDevice {
    pub fn kind(&self) -> Kind {
        kind_of(&self.serial)
    }
    pub fn is_ready(&self) -> bool {
        self.state == "device"
    }
}

pub fn kind_of(serial: &str) -> Kind {
    if serial.starts_with("emulator-") {
        Kind::Emulator
    } else if split_addr(serial).is_some() || serial.contains("._adb-tls-connect.") {
        Kind::Network
    } else {
        Kind::Usb
    }
}

/// `192.168.1.5:5555` into its host and port. IPv4 only (what `adb tcpip` gives).
pub fn split_addr(addr: &str) -> Option<(Ipv4Addr, u16)> {
    let (host, port) = addr.rsplit_once(':')?;
    Some((host.parse().ok()?, port.parse().ok()?))
}

pub fn parse_devices(text: &str) -> Vec<RawDevice> {
    let mut devices = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        // The header, and the "* daemon started successfully" lines adb prints on first use.
        if line.is_empty() || line.starts_with("List of devices") || line.starts_with('*') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(serial) = fields.next() else {
            continue;
        };
        let rest: Vec<&str> = fields.collect();
        // The state can be two words ("no permissions"); the key:value pairs begin at the first token with a ':'.
        let split = rest
            .iter()
            .position(|f| f.contains(':'))
            .unwrap_or(rest.len());
        let state = rest[..split].join(" ");
        if state.is_empty() {
            continue;
        }
        let get = |key: &str| {
            rest[split..]
                .iter()
                .find_map(|f| f.strip_prefix(key).and_then(|v| v.strip_prefix(':')))
                .map(str::to_string)
        };
        devices.push(RawDevice {
            serial: serial.to_string(),
            state,
            model: get("model").map(|m| m.replace('_', " ")),
            product: get("product"),
            transport_id: get("transport_id"),
        });
    }
    devices
}

/// `(interface, address)` for each IPv4 address in `ip addr` / `ip -o addr` output.
pub fn parse_ip_addr(text: &str) -> Vec<(String, Ipv4Addr)> {
    let mut found = Vec::new();
    let mut iface = String::new();
    for line in text.lines() {
        let line = line.trim();
        // Multi-line form: "17: wlan0: <BROADCAST,...>", then "    inet 192.168.1.5/24 ...".
        // One-line form: "17: wlan0    inet 192.168.1.5/24 ...".
        let mut parts = line.split_whitespace().peekable();
        if let Some(first) = parts.peek() {
            if first.ends_with(':') && first[..first.len() - 1].chars().all(|c| c.is_ascii_digit())
            {
                parts.next();
                if let Some(name) = parts.next() {
                    iface = name
                        .trim_end_matches(':')
                        .split('@')
                        .next()
                        .unwrap_or("")
                        .to_string();
                }
            }
        }
        let rest: Vec<&str> = parts.collect();
        if let Some(i) = rest.iter().position(|p| *p == "inet") {
            if let Some(ip) = rest
                .get(i + 1)
                .and_then(|a| a.split('/').next())
                .and_then(|a| a.parse::<Ipv4Addr>().ok())
            {
                found.push((iface.clone(), ip));
            }
        }
    }
    found
}

/// The address a device is reachable on over Wi-Fi: wlan first, then any other non-loopback, non-link-local one.
pub fn pick_wifi_ip(addrs: &[(String, Ipv4Addr)]) -> Option<Ipv4Addr> {
    let usable = |(_, ip): &&(String, Ipv4Addr)| {
        !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified()
    };
    addrs
        .iter()
        .filter(usable)
        .find(|(name, _)| name.starts_with("wlan") || name.starts_with("wl"))
        .or_else(|| {
            addrs.iter().filter(usable).find(|(name, _)| {
                !name.starts_with("rmnet") && !name.starts_with("ccmni") && !name.starts_with("tun")
            })
        })
        .map(|(_, ip)| *ip)
}

/// What `adb connect` said. adb exits 0 even when it failed, so the words are what count.
pub fn parse_connect(text: &str) -> Result<(), String> {
    let t = text.to_lowercase();
    if t.contains("cannot connect")
        || t.contains("failed to connect")
        || t.contains("unable to connect")
        || t.contains("refused")
        || t.contains("timed out")
    {
        return Err(text.trim().to_string());
    }
    if t.contains("connected to") {
        return Ok(());
    }
    Err(if text.trim().is_empty() {
        "adb gave no answer".to_string()
    } else {
        text.trim().to_string()
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const DEVICES: &str = "* daemon started successfully\nList of devices attached\n\
G8S1KT06151202JN       device product:trona model:KFTRWI device:trona transport_id:12\n\
192.168.69.248:5555    device product:trona model:KFTRWI device:trona transport_id:13\n\
R58M1234567            unauthorized transport_id:3\n\
0123456789ABCDEF       no permissions; see [http://developer.android.com/tools/device.html] usb:1-1 transport_id:4\n\
emulator-5554          offline\n";

    #[test]
    fn reads_usb_network_and_odd_states() {
        let d = parse_devices(DEVICES);
        assert_eq!(d.len(), 5);
        assert_eq!(d[0].serial, "G8S1KT06151202JN");
        assert_eq!(d[0].state, "device");
        assert_eq!(d[0].model.as_deref(), Some("KFTRWI"));
        assert_eq!(d[0].kind(), Kind::Usb);
        assert_eq!(d[1].kind(), Kind::Network);
        assert_eq!(d[1].transport_id.as_deref(), Some("13"));
        assert_eq!(d[2].state, "unauthorized");
        assert!(!d[2].is_ready());
        assert!(d[3].state.starts_with("no permissions"));
        assert_eq!(d[4].kind(), Kind::Emulator);
    }

    #[test]
    fn model_underscores_become_spaces() {
        let d = parse_devices("ABC device model:Pixel_7_Pro transport_id:1\n");
        assert_eq!(d[0].model.as_deref(), Some("Pixel 7 Pro"));
    }

    #[test]
    fn empty_listing_has_no_devices() {
        assert!(parse_devices("List of devices attached\n\n").is_empty());
    }

    #[test]
    fn addresses_split_and_mdns_counts_as_network() {
        assert_eq!(
            split_addr("192.168.69.248:5555"),
            Some(("192.168.69.248".parse().unwrap(), 5555))
        );
        assert_eq!(split_addr("G8S1KT06151202JN"), None);
        assert_eq!(split_addr("host:5555"), None);
        assert_eq!(kind_of("adb-XYZ._adb-tls-connect._tcp"), Kind::Network);
    }

    #[test]
    fn finds_the_wlan_address_in_both_ip_formats() {
        let long = "17: wlan0: <BROADCAST,MULTICAST,UP,LOWER_UP> mtu 1500 qdisc mq state UP group default qlen 3000\n    inet 192.168.69.248/24 brd 192.168.69.255 scope global wlan0\n       valid_lft forever preferred_lft forever\n";
        let a = parse_ip_addr(long);
        assert_eq!(
            a,
            vec![("wlan0".to_string(), "192.168.69.248".parse().unwrap())]
        );
        let short = "1: lo    inet 127.0.0.1/8 scope host lo\n24: rmnet0    inet 10.1.2.3/30 scope global rmnet0\n17: wlan0    inet 192.168.1.9/24 brd 192.168.1.255 scope global wlan0\n";
        let a = parse_ip_addr(short);
        assert_eq!(a.len(), 3);
        assert_eq!(pick_wifi_ip(&a), Some("192.168.1.9".parse().unwrap()));
    }

    #[test]
    fn no_wifi_address_means_none() {
        let a = parse_ip_addr("1: lo    inet 127.0.0.1/8 scope host lo\n24: rmnet0    inet 10.1.2.3/30 scope global rmnet0\n");
        assert_eq!(pick_wifi_ip(&a), None);
        assert_eq!(pick_wifi_ip(&[]), None);
    }

    #[test]
    fn connect_answers_are_read_by_their_words() {
        assert!(parse_connect("connected to 192.168.1.9:5555").is_ok());
        assert!(parse_connect("already connected to 192.168.1.9:5555").is_ok());
        assert!(
            parse_connect("failed to connect to '192.168.1.9:5555': Connection refused").is_err()
        );
        assert!(parse_connect(
            "cannot connect to 192.168.1.9:5555: No connection could be made (10061)"
        )
        .is_err());
        assert!(parse_connect("").is_err());
    }
}
