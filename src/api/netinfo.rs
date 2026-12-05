//! What network the Pi is on, for /health and get_status.
//!
//! Read from the kernel where it can be (/proc and sysfs need no tools), with
//! `iw` and `nmcli` only for the Wi-Fi network name. Every lookup is
//! best-effort and degrades to null.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{json, Value};

fn run(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// The interface carrying the default route, from /proc/net/route. None means
/// no default route; Err means the table could not be read at all.
pub fn default_interface_from(table: &str) -> Option<String> {
    let mut best: Option<(u32, String)> = None;
    for line in table.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 8 || f[1] != "00000000" || f[7] != "00000000" {
            continue;
        }
        // Flags must include RTF_UP (0x1).
        if u32::from_str_radix(f[3], 16).map_or(true, |flags| flags & 1 == 0) {
            continue;
        }
        let metric = f[6].parse().unwrap_or(u32::MAX);
        if best.as_ref().map_or(true, |(m, _)| metric < *m) {
            best = Some((metric, f[0].to_string()));
        }
    }
    best.map(|(_, name)| name)
}

fn ipv4(interface: &str) -> Option<String> {
    let addrs = nix::ifaddrs::getifaddrs().ok()?;
    for a in addrs {
        if a.interface_name != interface {
            continue;
        }
        if let Some(sin) = a.address.as_ref().and_then(|s| s.as_sockaddr_in()) {
            return Some(sin.ip().to_string());
        }
    }
    None
}

fn read_trim(path: &str) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parse `iw dev <if> link` for the SSID and signal.
pub fn parse_iw_link(out: &str) -> (Option<String>, Option<i64>) {
    let mut ssid = None;
    let mut signal = None;
    for line in out.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("SSID:") {
            ssid = Some(rest.trim().to_string()).filter(|s| !s.is_empty());
        } else if let Some(rest) = line.strip_prefix("signal:") {
            signal = rest.split_whitespace().next().and_then(|v| v.parse().ok());
        }
    }
    (ssid, signal)
}

fn proc_wireless_signal(interface: &str) -> Option<i64> {
    let text = fs::read_to_string("/proc/net/wireless").ok()?;
    let prefix = format!("{interface}:");
    let line = text.lines().find(|l| l.trim_start().starts_with(&prefix))?;
    let field = line.split_whitespace().nth(3)?;
    field
        .trim_end_matches('.')
        .parse::<f64>()
        .ok()
        .map(|v| v as i64)
}

fn wifi(interface: &str) -> (Option<String>, Option<i64>) {
    let (mut ssid, mut signal) = parse_iw_link(&run("iw", &["dev", interface, "link"]));
    if ssid.is_none() {
        // NetworkManager: the active connection.
        let out = run("nmcli", &["-t", "-f", "ACTIVE,SSID", "dev", "wifi"]);
        ssid = out
            .lines()
            .find_map(|l| l.strip_prefix("yes:"))
            .map(str::to_string)
            .filter(|s| !s.is_empty());
    }
    if signal.is_none() {
        signal = proc_wireless_signal(interface);
    }
    (ssid, signal)
}

/// A summary of the Pi's network attachment.
pub fn describe() -> Value {
    let hostname = nix::unistd::gethostname()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_default();
    let table = fs::read_to_string("/proc/net/route");
    let interface = table.as_deref().ok().and_then(default_interface_from);
    let Some(interface) = interface else {
        // "disconnected" is a claim about the network, "unknown" about us.
        let kind = if table.is_ok() {
            "disconnected"
        } else {
            "unknown"
        };
        return json!({"hostname": hostname, "interface": null, "type": kind, "address": null,
                      "mac": null, "ssid": null, "signal_dbm": null});
    };
    let address = ipv4(&interface);
    let mac = read_trim(&format!("/sys/class/net/{interface}/address"));
    let wireless = Path::new(&format!("/sys/class/net/{interface}/wireless")).is_dir();
    let (kind, ssid, signal) = if wireless {
        let (s, g) = wifi(&interface);
        ("wifi", s, g)
    } else {
        ("ethernet", None, None)
    };
    json!({"hostname": hostname, "interface": interface, "type": kind, "address": address,
           "mac": mac, "ssid": ssid, "signal_dbm": signal})
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTES: &str =
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
        eth0\t0000A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
        wlan0\t00000000\t0100A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
        eth0\t00000000\t0100A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n";

    #[test]
    fn the_lowest_metric_default_route_wins() {
        assert_eq!(default_interface_from(ROUTES).as_deref(), Some("eth0"));
    }

    #[test]
    fn no_default_route_is_none() {
        assert_eq!(
            default_interface_from(
                ROUTES
                    .lines()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join("\n")
                    .as_str()
            ),
            None
        );
    }

    #[test]
    fn iw_output_is_parsed() {
        let out = "Connected to aa:bb:cc:dd:ee:ff (on wlan0)\n\tSSID: Home Net\n\tfreq: 2437\n\tsignal: -57 dBm\n";
        assert_eq!(parse_iw_link(out), (Some("Home Net".into()), Some(-57)));
        assert_eq!(parse_iw_link("Not connected."), (None, None));
    }

    #[test]
    fn describe_always_has_every_key() {
        let v = describe();
        for key in [
            "hostname",
            "interface",
            "type",
            "address",
            "mac",
            "ssid",
            "signal_dbm",
        ] {
            assert!(v.get(key).is_some(), "{key}");
        }
        assert!(
            ["wifi", "ethernet", "disconnected", "unknown"].contains(&v["type"].as_str().unwrap())
        );
    }
}
