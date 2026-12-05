//! Bluetooth LE setup service, for configuring the Pi from a browser with
//! Web Bluetooth before it is on any network.
//!
//!   status    read, notify  JSON: network, IP, tunnel URL, last action
//!   networks  read          JSON: nearby SSIDs from the last scan
//!   scan      write         anything, to trigger a fresh scan
//!   wifi      write         JSON {"ssid": "...", "psk": "..."} to join
//!   claim     read, write   JSON {"claimed": false, "token": "..."} until
//!                           someone writes to it, then {"claimed": true}
//!
//! The Wi-Fi password is write-only, so a browser that pairs later cannot read
//! it back. The token is readable only until the device is claimed; after that
//! it is on the SD card's boot partition and nowhere else.
//!
//! This file holds the behaviour and is tested without Bluetooth; the BlueZ
//! plumbing is in `peripheral`.

// Without the `ble` feature only the tests exercise the behaviour.
#![cfg_attr(not(feature = "ble"), allow(dead_code))]

#[cfg(feature = "ble")]
mod peripheral;

use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use tokio::sync::watch;

pub const SERVICE_UUID: &str = "6e6c1000-b5a3-f393-e0a9-e50e24dcca9e";
pub const STATUS_UUID: &str = "6e6c1001-b5a3-f393-e0a9-e50e24dcca9e";
pub const NETWORKS_UUID: &str = "6e6c1002-b5a3-f393-e0a9-e50e24dcca9e";
pub const SCAN_UUID: &str = "6e6c1003-b5a3-f393-e0a9-e50e24dcca9e";
pub const WIFI_UUID: &str = "6e6c1004-b5a3-f393-e0a9-e50e24dcca9e";
pub const CLAIM_UUID: &str = "6e6c1005-b5a3-f393-e0a9-e50e24dcca9e";

/// A BLE attribute value is capped at 512 bytes; payloads are kept under it
/// rather than implementing long reads.
pub const MAX_PAYLOAD: usize = 512;

fn encode(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap()
}

fn run(program: &str, args: &[&str]) -> (bool, String) {
    match Command::new(program).args(args).output() {
        Ok(o) => {
            let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
            s.push_str(&String::from_utf8_lossy(&o.stderr));
            (o.status.success(), s)
        }
        Err(e) => (false, e.to_string()),
    }
}

/// Split an `nmcli -t` line on unescaped colons.
fn split_nmcli(line: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    parts.last_mut().unwrap().push(n);
                }
            }
            ':' => parts.push(String::new()),
            c => parts.last_mut().unwrap().push(c),
        }
    }
    parts
}

/// Nearby networks from `nmcli -t -f SSID,SIGNAL,SECURITY dev wifi list`,
/// strongest first, one entry per SSID, at most 20.
pub fn parse_scan(out: &str) -> Vec<Value> {
    let mut seen: Vec<(String, i64, bool)> = Vec::new();
    for line in out.lines() {
        let parts = split_nmcli(line);
        if parts.len() < 3 {
            continue;
        }
        let ssid = parts[0].trim().to_string();
        if ssid.is_empty() {
            continue;
        }
        let signal = parts[1].trim().parse().unwrap_or(0);
        let sec = parts[2].trim();
        let secure = !sec.is_empty() && sec != "--";
        match seen.iter_mut().find(|e| e.0 == ssid) {
            Some(e) if signal > e.1 => *e = (ssid, signal, secure),
            Some(_) => {}
            None => seen.push((ssid, signal, secure)),
        }
    }
    seen.sort_by_key(|e| std::cmp::Reverse(e.1));
    seen.into_iter()
        .take(20)
        .map(|(s, g, sec)| json!({"ssid": s, "signal": g, "secure": sec}))
        .collect()
}

pub fn scan_networks() -> Vec<Value> {
    run("nmcli", &["device", "wifi", "rescan"]);
    let (ok, out) = run(
        "nmcli",
        &["-t", "-f", "SSID,SIGNAL,SECURITY", "device", "wifi", "list"],
    );
    if !ok {
        tracing::warn!(
            "[ble] wifi scan failed: {}",
            out.trim().chars().take(200).collect::<String>()
        );
        return Vec::new();
    }
    parse_scan(&out)
}

pub fn join_network(ssid: &str, psk: Option<&str>) -> (bool, String) {
    let mut args = vec!["device", "wifi", "connect", ssid];
    if let Some(p) = psk.filter(|p| !p.is_empty()) {
        args.extend(["password", p]);
    }
    let (ok, out) = run("nmcli", &args);
    let message = out.trim().lines().last().unwrap_or("").to_string();
    if ok {
        tracing::info!("[ble] joined {ssid}");
        let m = if message.is_empty() {
            format!("connected to {ssid}")
        } else {
            message
        };
        (true, m)
    } else {
        tracing::warn!(
            "[ble] could not join {ssid}: {}",
            message.chars().take(200).collect::<String>()
        );
        (
            false,
            if message.is_empty() {
                "connection failed".into()
            } else {
                message
            },
        )
    }
}

/// Persists the claim, so a reboot does not hand the token out again.
pub type ClaimSaver = Box<dyn Fn() -> std::io::Result<()> + Send + Sync>;

pub struct SetupService {
    state: Box<dyn Fn() -> Map<String, Value> + Send + Sync>,
    pub name: String,
    networks: Mutex<Vec<Value>>,
    last_result: Mutex<Value>,
    token: Option<String>,
    claimed: Mutex<bool>,
    save_claim: ClaimSaver,
    /// Bumped whenever the status document may have changed, so a subscribed
    /// browser is told.
    pub changed: watch::Sender<u64>,
}

impl SetupService {
    pub fn new(
        state: impl Fn() -> Map<String, Value> + Send + Sync + 'static,
        name: &str,
        token: Option<String>,
        claimed: bool,
        save_claim: ClaimSaver,
    ) -> Arc<SetupService> {
        Arc::new(SetupService {
            state: Box::new(state),
            name: name.to_string(),
            networks: Mutex::default(),
            last_result: Mutex::new(json!({})),
            token: token.filter(|t| !t.is_empty()),
            claimed: Mutex::new(claimed),
            save_claim,
            changed: watch::channel(0).0,
        })
    }

    pub fn notify_changed(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// The status document, trimmed to one attribute read by dropping whole
    /// fields, never by slicing bytes: sliced JSON renders nothing at all.
    pub fn status_payload(&self) -> Vec<u8> {
        let mut state = (self.state)();
        let last = self.last_result.lock().unwrap().clone();
        state.insert("last_action".into(), last.clone());
        let body = encode(&Value::Object(state.clone()));
        if body.len() <= MAX_PAYLOAD {
            return body;
        }
        // An nmcli failure message is the usual culprit and the least missed.
        if let Some(detail) = last.get("detail").and_then(Value::as_str) {
            let mut action = last.clone();
            action["detail"] = json!(detail.chars().take(80).collect::<String>());
            state.insert("last_action".into(), action);
            let body = encode(&Value::Object(state.clone()));
            if body.len() <= MAX_PAYLOAD {
                return body;
            }
        }
        for field in ["last_action", "mac", "signal", "screen", "input"] {
            state.remove(field);
            let body = encode(&Value::Object(state.clone()));
            if body.len() <= MAX_PAYLOAD {
                return body;
            }
        }
        let host = state.get("host").cloned().unwrap_or(Value::Null);
        let mut minimal =
            json!({"host": host, "url": state.get("url").cloned().unwrap_or(Value::Null)});
        let body = encode(&minimal);
        if body.len() <= MAX_PAYLOAD {
            return body;
        }
        minimal["url"] = Value::Null;
        let body = encode(&minimal);
        if body.len() <= MAX_PAYLOAD {
            return body;
        }
        encode(&json!({"host": null, "url": null}))
    }

    /// Scan results, trimmed by dropping the weakest entries. Works on a copy:
    /// a read must not destroy the scan it reports.
    pub fn networks_payload(&self) -> Vec<u8> {
        let mut networks = self.networks.lock().unwrap().clone();
        let mut body = encode(&Value::Array(networks.clone()));
        while body.len() > MAX_PAYLOAD && !networks.is_empty() {
            networks.pop();
            body = encode(&Value::Array(networks.clone()));
        }
        body
    }

    pub fn claim_payload(&self) -> Vec<u8> {
        let claimed = *self.claimed.lock().unwrap();
        match (&self.token, claimed) {
            (Some(t), false) => encode(&json!({"claimed": false, "token": t})),
            (None, _) => encode(&json!({"claimed": true, "token": null, "open": true})),
            (Some(_), true) => encode(&json!({"claimed": true})),
        }
    }

    /// Mark the device claimed: the token stops being readable over the air.
    pub fn handle_claim(&self) {
        let mut claimed = self.claimed.lock().unwrap();
        if *claimed {
            return;
        }
        *claimed = true;
        drop(claimed);
        if let Err(e) = (self.save_claim)() {
            tracing::error!("[ble] could not save the claim: {e}");
        }
        tracing::info!("[ble] device claimed; the token is no longer readable over Bluetooth");
        *self.last_result.lock().unwrap() = json!({"action": "claim", "ok": true});
        self.notify_changed();
    }

    pub fn set_networks(&self, networks: Vec<Value>) {
        let found = networks.len();
        *self.networks.lock().unwrap() = networks;
        *self.last_result.lock().unwrap() = json!({"action": "scan", "found": found});
        self.notify_changed();
    }

    pub fn handle_scan(self: &Arc<Self>) {
        let me = self.clone();
        std::thread::spawn(move || me.set_networks(scan_networks()));
    }

    pub fn handle_wifi(self: &Arc<Self>, value: &[u8]) {
        let parsed: Result<Value, String> =
            serde_json::from_slice(value).map_err(|e| e.to_string());
        let ssid = parsed
            .as_ref()
            .ok()
            .and_then(|v| v.get("ssid"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let Some(ssid) = ssid else {
            let why = parsed.err().unwrap_or_else(|| "'ssid'".into());
            *self.last_result.lock().unwrap() = json!({"action": "join", "ok": false, "detail": format!("expected JSON with an ssid: {why}")});
            self.notify_changed();
            return;
        };
        let psk = parsed
            .ok()
            .and_then(|v| v.get("psk").and_then(Value::as_str).map(str::to_string));
        let me = self.clone();
        std::thread::spawn(move || {
            let (ok, detail) = join_network(&ssid, psk.as_deref());
            *me.last_result.lock().unwrap() =
                json!({"action": "join", "ssid": ssid, "ok": ok, "detail": detail});
            me.notify_changed();
        });
    }

    /// Start advertising. Returns whether the peripheral could be started.
    pub fn start(self: &Arc<Self>) -> bool {
        #[cfg(feature = "ble")]
        {
            let me = self.clone();
            tokio::spawn(async move {
                if let Err(e) = peripheral::run(me).await {
                    tracing::error!("[ble] Bluetooth setup unavailable: {e}");
                }
            });
            true
        }
        #[cfg(not(feature = "ble"))]
        {
            tracing::warn!("[ble] built without Bluetooth support");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(over: &[(&str, Value)]) -> Map<String, Value> {
        let mut s = json!({
            "host": "pi4", "net": "wifi", "ssid": "Rons-network-2.4", "ip": "192.168.0.42", "signal": -29,
            "url": "https://ever-memory-reprint-array.trycloudflare.com", "screen": [1920, 1080], "input": true,
        });
        for (k, v) in over {
            s[*k] = v.clone();
        }
        s.as_object().unwrap().clone()
    }

    fn service(over: Vec<(&'static str, Value)>) -> Arc<SetupService> {
        SetupService::new(
            move || state(&over),
            "guidenco",
            Some("tok".into()),
            false,
            Box::new(|| Ok(())),
        )
    }

    fn parse(b: &[u8]) -> Value {
        assert!(b.len() <= MAX_PAYLOAD, "{} bytes", b.len());
        serde_json::from_slice(b).unwrap()
    }

    #[test]
    fn a_normal_status_round_trips_with_the_last_action() {
        let s = service(vec![]);
        assert_eq!(parse(&s.status_payload())["host"], "pi4");
        s.set_networks(vec![json!({"ssid": "a", "signal": 1, "secure": true}); 11]);
        assert_eq!(parse(&s.status_payload())["last_action"]["found"], 11);
    }

    #[test]
    fn oversized_status_still_parses_and_keeps_the_host() {
        let s = service(vec![]);
        *s.last_result.lock().unwrap() = json!({"action": "join", "ssid": "x", "ok": false,
            "detail": "Error: Connection activation failed: (7) Secrets were required, but not provided. ".repeat(8)});
        parse(&s.status_payload());
        assert_eq!(
            parse(&service(vec![("ssid", json!("N".repeat(600)))]).status_payload())["host"],
            "pi4"
        );
        assert_eq!(
            parse(&service(vec![("ssid", json!("S".repeat(900)))]).status_payload())["host"],
            "pi4"
        );
        let s = service(vec![
            ("ssid", json!("S".repeat(400))),
            ("url", json!(format!("https://{}.com", "u".repeat(400)))),
            ("host", json!("H".repeat(200))),
        ]);
        *s.last_result.lock().unwrap() = json!({"action": "join", "detail": "D".repeat(400)});
        parse(&s.status_payload());
        let s = service(vec![("host", json!("H".repeat(600)))]);
        parse(&s.status_payload());
    }

    #[test]
    fn networks_are_trimmed_to_valid_json_without_losing_the_scan() {
        let s = service(vec![]);
        assert_eq!(parse(&s.networks_payload()), json!([]));
        let nets: Vec<Value> = (0..60)
            .map(|n| json!({"ssid": format!("net-{n}"), "signal": 100 - n, "secure": true}))
            .collect();
        *s.networks.lock().unwrap() = nets;
        let parsed = parse(&s.networks_payload());
        let n = parsed.as_array().unwrap().len();
        assert!(n > 0 && n < 60);
        assert_eq!(parsed[0]["ssid"], "net-0", "strongest first");
        assert_eq!(
            s.networks.lock().unwrap().len(),
            60,
            "a read must not destroy the scan"
        );
    }

    #[test]
    fn nmcli_scan_output_is_parsed() {
        let out = "Home:80:WPA2\nHome:60:WPA2\nCafe\\:Guest:45:--\n:30:WPA2\nOffice:70:WPA1 WPA2\n";
        let parsed = parse_scan(out);
        assert_eq!(
            parsed,
            vec![
                json!({"ssid": "Home", "signal": 80, "secure": true}),
                json!({"ssid": "Office", "signal": 70, "secure": true}),
                json!({"ssid": "Cafe:Guest", "signal": 45, "secure": false}),
            ]
        );
    }

    #[test]
    fn the_token_is_readable_only_until_claimed() {
        let saved = Arc::new(Mutex::new(0));
        let s2 = saved.clone();
        let s = SetupService::new(
            || state(&[]),
            "g",
            Some("abc".into()),
            false,
            Box::new(move || {
                *s2.lock().unwrap() += 1;
                Ok(())
            }),
        );
        assert_eq!(
            parse(&s.claim_payload()),
            json!({"claimed": false, "token": "abc"})
        );
        s.handle_claim();
        s.handle_claim();
        assert_eq!(parse(&s.claim_payload()), json!({"claimed": true}));
        assert_eq!(*saved.lock().unwrap(), 1, "the claim is saved once");
        let claimed = SetupService::new(
            || state(&[]),
            "g",
            Some("abc".into()),
            true,
            Box::new(|| Ok(())),
        );
        assert!(!String::from_utf8(claimed.claim_payload())
            .unwrap()
            .contains("abc"));
    }

    #[test]
    fn a_bad_wifi_write_is_reported() {
        let s = service(vec![]);
        s.handle_wifi(b"not json");
        let status = parse(&s.status_payload());
        assert_eq!(status["last_action"]["ok"], false);
        assert!(status["last_action"]["detail"]
            .as_str()
            .unwrap()
            .contains("ssid"));
    }
}
