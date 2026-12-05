//! First-boot setup that needs no login: a per-device API token, and radios
//! that Raspberry Pi OS ships soft-blocked.
//!
//! The image ships a config with no API_TOKEN line. On the first start a token
//! is generated, stored in the root-only config, and copied to the boot
//! partition so it can be read by putting the SD card in any computer. The
//! Bluetooth setup page can also read it until the device is claimed.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use crate::config::{parse_env, update_env_file};

pub const TOKEN_FILE: &str = "guidenco-token.txt";
const TOKEN_LEN: usize = 32;
const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// A random alphanumeric token, unbiased (rejection sampling).
pub fn new_token() -> String {
    let mut out = String::with_capacity(TOKEN_LEN);
    let mut buf = [0u8; 64];
    while out.len() < TOKEN_LEN {
        getrandom::getrandom(&mut buf).expect("the kernel random source is unavailable");
        for b in buf {
            // 248 = 62 * 4: values above it would favour the first letters.
            if b < 248 && out.len() < TOKEN_LEN {
                out.push(ALPHABET[(b % 62) as usize] as char);
            }
        }
    }
    out
}

/// Generate the token when the config has none. Returns the new token, or
/// None when one already existed (or API_TOKEN was deliberately left empty).
pub fn ensure_token(config_file: &Path, boot_dir: Option<&Path>) -> io::Result<Option<String>> {
    let existing = fs::read_to_string(config_file).unwrap_or_default();
    if parse_env(&existing).iter().any(|(k, _)| k == "API_TOKEN") {
        return Ok(None);
    }
    let token = new_token();
    update_env_file(
        config_file,
        &[("API_TOKEN", &token), ("GUIDENCO_CLAIMED", "0")],
    )?;
    if let Some(dir) = boot_dir {
        if let Err(e) = write_token_file(dir, &token) {
            tracing::warn!("[firstboot] could not copy the token to the boot partition: {e}");
        }
    }
    Ok(Some(token))
}

fn write_token_file(dir: &Path, token: &str) -> io::Result<()> {
    let mut f = fs::File::create(dir.join(TOKEN_FILE))?;
    writeln!(f, "{token}")?;
    writeln!(f)?;
    writeln!(f, "This is this guidenco's API token. Send it as")?;
    writeln!(f, "  Authorization: Bearer {token}")?;
    writeln!(
        f,
        "To use your own, add API_TOKEN=... to guidenco.txt on this partition."
    )?;
    f.sync_all()
}

/// Record that the token has been handed over, so Bluetooth stops showing it.
pub fn save_claim(config_file: &Path) -> io::Result<()> {
    update_env_file(config_file, &[("GUIDENCO_CLAIMED", "1")])
}

/// Clear the rfkill soft block on Wi-Fi and Bluetooth, which Raspberry Pi OS
/// applies until a country is set. Without this BlueZ cannot power the radio
/// and fails with a bare "Failed".
pub fn unblock_radios() {
    const RFKILL_OP_CHANGE_ALL: u8 = 3;
    let mut f = match fs::OpenOptions::new().write(true).open("/dev/rfkill") {
        Ok(f) => f,
        Err(e) => {
            tracing::debug!("[firstboot] /dev/rfkill unavailable: {e}");
            return;
        }
    };
    // struct rfkill_event { u32 idx; u8 type; u8 op; u8 soft; u8 hard; }
    for kind in [1u8 /* WLAN */, 2 /* BLUETOOTH */] {
        let event = [0, 0, 0, 0, kind, RFKILL_OP_CHANGE_ALL, 0, 0];
        if let Err(e) = f.write_all(&event) {
            tracing::warn!("[firstboot] could not unblock radio type {kind}: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::collections::HashMap;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("guidenco-fb-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn tokens_are_long_random_and_alphanumeric() {
        let a = new_token();
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_ne!(a, new_token());
    }

    #[test]
    fn a_token_is_made_once_and_copied_to_the_boot_partition() {
        let d = tmp("once");
        let cfg = d.join("config.env");
        fs::write(&cfg, "# shipped\nBLE_NAME=guidenco\n").unwrap();
        let token = ensure_token(&cfg, Some(&d)).unwrap().expect("a new token");
        let text = fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("# shipped") && text.contains("BLE_NAME=guidenco"));
        let map: HashMap<_, _> = parse_env(&text).into_iter().collect();
        let c = Config::from_map(&map);
        assert_eq!(c.api_token, token);
        assert!(!c.claimed);
        assert!(fs::read_to_string(d.join(TOKEN_FILE))
            .unwrap()
            .starts_with(&token));
        assert_eq!(
            ensure_token(&cfg, Some(&d)).unwrap(),
            None,
            "never regenerated"
        );
        save_claim(&cfg).unwrap();
        let map: HashMap<_, _> = parse_env(&fs::read_to_string(&cfg).unwrap())
            .into_iter()
            .collect();
        assert!(Config::from_map(&map).claimed);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_deliberately_empty_token_is_respected() {
        let d = tmp("empty");
        let cfg = d.join("config.env");
        fs::write(&cfg, "API_TOKEN=\n").unwrap();
        assert_eq!(ensure_token(&cfg, None).unwrap(), None);
        let _ = fs::remove_dir_all(&d);
    }
}
