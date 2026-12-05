//! Environment-driven configuration.
//!
//! Later layers win: defaults, `/etc/guidenco/config.env` (written on first
//! boot), `guidenco.txt` on the boot partition, then the environment. Every
//! setting has a working default so the binary also runs straight from a
//! checkout for development.

use std::collections::HashMap;
use std::path::Path;

pub const CONFIG_FILE: &str = "/etc/guidenco/config.env";

/// Optional overrides on the SD card's FAT boot partition, so a setting can be
/// changed from any computer without logging in to the Pi.
pub const BOOT_DIRS: [&str; 2] = ["/boot/firmware", "/boot"];
pub const BOOT_SETTINGS: &str = "guidenco.txt";

/// The boot partition, if mounted.
pub fn boot_dir() -> Option<&'static Path> {
    BOOT_DIRS
        .iter()
        .map(Path::new)
        .find(|d| d.join("config.txt").exists())
}

/// USB HID absolute pointer range.
pub const ABS_MAX: i32 = 32767;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Toggle {
    On,
    Off,
    Auto,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub capture_type: String,
    pub video_dev: String,
    /// True when VIDEO_DEV was set explicitly, so detection must not move it.
    pub video_dev_set: bool,
    pub capture_w: u32,
    pub capture_h: u32,
    /// True when CAPTURE_W was set explicitly, pinning the USB mode.
    pub capture_size_pinned: bool,
    pub capture_max_w: u32,
    pub capture_max_h: u32,
    pub stream_w: u32,
    pub stream_h: u32,
    pub stream_fps: u32,
    pub jpeg_quality: i32,
    pub capture_idle_timeout_s: u64,
    pub capture_warmup_s: u64,
    pub action_settle_ms: u64,
    pub api_host: String,
    pub api_port: u16,
    pub api_token: String,
    pub stream_timeout_s: u64,
    pub tunnel_enabled: bool,
    pub ble_enabled: bool,
    pub ble_name: String,
    pub hid_enabled: Toggle,
    pub mouse_smooth: bool,
    pub mouse_move_base_ms: f64,
    pub mouse_move_per_root_px_ms: f64,
    pub mouse_move_max_ms: f64,
    pub mouse_step_ms: f64,
    pub claimed: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config::from_map(&HashMap::new())
    }
}

/// Parse a `KEY=VALUE` file, ignoring blank lines and comments. Values may be
/// wrapped in single or double quotes, as systemd's EnvironmentFile allows.
pub fn parse_env(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (key, value) = line.split_once('=')?;
            let mut value = value.trim();
            if value.len() >= 2
                && ((value.starts_with('"') && value.ends_with('"'))
                    || (value.starts_with('\'') && value.ends_with('\'')))
            {
                value = &value[1..value.len() - 1];
            }
            Some((key.trim().to_string(), value.to_string()))
        })
        .collect()
}

impl Config {
    /// Read every layer; the environment wins.
    pub fn load() -> Config {
        let mut map: HashMap<String, String> = HashMap::new();
        if let Ok(text) = std::fs::read_to_string(Path::new(CONFIG_FILE)) {
            map.extend(parse_env(&text));
        }
        if let Some(dir) = boot_dir() {
            if let Ok(text) = std::fs::read_to_string(dir.join(BOOT_SETTINGS)) {
                // The claim is the device's own record, not a user setting.
                map.extend(
                    parse_env(&text)
                        .into_iter()
                        .filter(|(k, _)| k != "GUIDENCO_CLAIMED"),
                );
            }
        }
        map.extend(std::env::vars());
        Config::from_map(&map)
    }

    pub fn from_map(map: &HashMap<String, String>) -> Config {
        let s = |k: &str, d: &str| map.get(k).cloned().unwrap_or_else(|| d.to_string());
        let lower = |k: &str, d: &str| s(k, d).trim().to_lowercase();
        fn num<T: std::str::FromStr>(map: &HashMap<String, String>, k: &str, d: T) -> T {
            map.get(k).and_then(|v| v.trim().parse().ok()).unwrap_or(d)
        }
        let hid = match lower("HID_ENABLED", "auto").as_str() {
            "on" => Toggle::On,
            "off" => Toggle::Off,
            _ => Toggle::Auto,
        };
        Config {
            capture_type: lower("CAPTURE_TYPE", "auto"),
            video_dev: s("VIDEO_DEV", "/dev/video0"),
            video_dev_set: map.contains_key("VIDEO_DEV"),
            capture_w: num(map, "CAPTURE_W", 1920),
            capture_h: num(map, "CAPTURE_H", 1080),
            capture_size_pinned: map.contains_key("CAPTURE_W"),
            capture_max_w: num(map, "CAPTURE_MAX_W", 1920),
            capture_max_h: num(map, "CAPTURE_MAX_H", 1080),
            stream_w: num(map, "STREAM_W", 0),
            stream_h: num(map, "STREAM_H", 0),
            stream_fps: num(map, "STREAM_FPS", 10),
            jpeg_quality: num(map, "JPEG_QUALITY", 85).clamp(1, 100),
            capture_idle_timeout_s: num(map, "CAPTURE_IDLE_TIMEOUT_S", 300),
            capture_warmup_s: num(map, "CAPTURE_WARMUP_S", 20),
            action_settle_ms: num(map, "ACTION_SETTLE_MS", 400),
            api_host: s("API_HOST", "0.0.0.0"),
            api_port: num(map, "API_PORT", 8080),
            api_token: s("API_TOKEN", ""),
            stream_timeout_s: num(map, "STREAM_TIMEOUT_S", 10),
            tunnel_enabled: lower("TUNNEL_ENABLED", "off") == "on",
            ble_enabled: lower("BLE_ENABLED", "on") != "off",
            ble_name: s("BLE_NAME", "guidenco"),
            hid_enabled: hid,
            mouse_smooth: lower("MOUSE_SMOOTH", "on") != "off",
            mouse_move_base_ms: num(map, "MOUSE_MOVE_BASE_MS", 80.0),
            mouse_move_per_root_px_ms: num(map, "MOUSE_MOVE_PER_ROOT_PX_MS", 14.0),
            mouse_move_max_ms: num(map, "MOUSE_MOVE_MAX_MS", 600.0),
            mouse_step_ms: num(map, "MOUSE_STEP_MS", 8.0),
            claimed: lower("GUIDENCO_CLAIMED", "1") != "0",
        }
    }
}

/// Set (or add) keys in a `KEY=VALUE` file, keeping every other line and its
/// comments as they were. Written atomically and readable by root only,
/// because it holds the API token.
pub fn update_env_file(path: &Path, updates: &[(&str, &str)]) -> std::io::Result<()> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    for (key, value) in updates {
        let prefix = format!("{key}=");
        let line = format!("{key}={value}");
        match lines
            .iter()
            .position(|l| l.trim_start().starts_with(&prefix))
        {
            Some(i) => lines[i] = line,
            None => lines.push(line),
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_documented_values() {
        let c = Config::default();
        assert_eq!(c.api_port, 8080);
        assert_eq!(c.stream_fps, 10);
        assert_eq!(c.hid_enabled, Toggle::Auto);
        assert!(c.ble_enabled && !c.tunnel_enabled && c.mouse_smooth);
        assert_eq!(c.capture_type, "auto");
    }

    #[test]
    fn env_files_parse_like_systemd() {
        let parsed = parse_env("# c\n\nA=1\nB=\"two words\"\nexport C='x'\nbad line\n");
        assert_eq!(
            parsed,
            vec![
                ("A".into(), "1".into()),
                ("B".into(), "two words".into()),
                ("C".into(), "x".into())
            ]
        );
    }

    #[test]
    fn updating_keeps_comments_and_replaces_in_place() {
        let dir = std::env::temp_dir().join(format!("gdc-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.env");
        std::fs::write(&path, "# keep\nA=1\nB=2\n").unwrap();
        update_env_file(&path, &[("B", "3"), ("C", "4")]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# keep\nA=1\nB=3\nC=4\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
