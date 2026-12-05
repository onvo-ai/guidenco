//! Drive the target machine's mouse and keyboard over the USB HID gadget.
//!
//! Two gadget interfaces (set up by [`gadget::setup`]):
//!   /dev/hidg0  boot keyboard, 8-byte report: modifiers, reserved, 6 key slots
//!   /dev/hidg1  absolute mouse, 6-byte report: buttons, X (LE16), Y (LE16), wheel
//!
//! Pointer moves are interpolated rather than teleported: a cursor that jumps
//! never crosses the pixels in between, so hover states never fire and
//! drag-and-drop often fails outright.

pub mod gadget;
pub mod keys;

use std::fs::File;
use std::io::{self, Write};
use std::sync::{Mutex, RwLock};
use std::thread::sleep;
use std::time::Duration;

use serde_json::{json, Value};

use crate::config::{Config, Toggle, ABS_MAX};
use crate::util::py_repr;

pub const KB_DEVICE: &str = "/dev/hidg0";
pub const MS_DEVICE: &str = "/dev/hidg1";
const KB_RELEASE: [u8; 8] = [0; 8];

const PRESS_MS: u64 = 90;
/// Pause after the pointer arrives, before the button goes down, so the host
/// has settled on what is under the cursor before it hit-tests the press.
const HOVER_MS: u64 = 150;
const KEYSTROKE_MS: u64 = 12;

#[derive(Debug, Clone, PartialEq)]
pub enum HidError {
    /// The gadget is not usable.
    Unavailable(String),
    /// A bad argument (Python's ValueError).
    Invalid(String),
}

impl std::fmt::Display for HidError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HidError::Unavailable(m) | HidError::Invalid(m) => f.write_str(m),
        }
    }
}

pub type HidResult<T> = Result<T, HidError>;

pub fn button_bit(name: &str) -> HidResult<u8> {
    match name {
        "left" => Ok(0x01),
        "right" => Ok(0x02),
        "middle" => Ok(0x04),
        _ => Err(HidError::Invalid(format!(
            "unknown button {}; expected one of ['left', 'middle', 'right']",
            py_repr(name)
        ))),
    }
}

/// Where reports go. The real one writes the gadget device nodes; tests record.
pub trait Gadget: Send + Sync {
    fn write(&self, keyboard: bool, data: &[u8]) -> io::Result<()>;
    /// The USB device controller's link state, e.g. "configured".
    fn host_state(&self) -> Option<String>;
    /// Jolt a sleeping host awake and reopen the devices. True on success.
    fn wakeup(&self) -> bool;
}

/// The real gadget: /dev/hidg0 and /dev/hidg1.
pub struct DevGadget {
    files: Mutex<(Option<File>, Option<File>)>,
}

fn open_dev(path: &str) -> io::Result<File> {
    let mut last = None;
    for _ in 0..8 {
        match std::fs::OpenOptions::new().write(true).open(path) {
            Ok(f) => return Ok(f),
            Err(e) => match e.raw_os_error() {
                Some(libc::ESHUTDOWN | libc::ENODEV | libc::EPIPE | libc::ENOENT) => {
                    last = Some(e);
                    sleep(Duration::from_secs(1));
                }
                _ => return Err(e),
            },
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other(format!("cannot open {path}"))))
}

pub fn udc_state() -> Option<String> {
    let mut entries: Vec<_> = std::fs::read_dir("/sys/class/udc")
        .ok()?
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    let first = entries.first()?;
    std::fs::read_to_string(first.path().join("state"))
        .ok()
        .map(|s| s.trim().to_string())
}

impl DevGadget {
    pub fn open() -> io::Result<DevGadget> {
        let g = DevGadget {
            files: Mutex::new((None, None)),
        };
        g.reopen()?;
        Ok(g)
    }

    fn reopen(&self) -> io::Result<()> {
        let mut files = self.files.lock().unwrap();
        if files.0.is_none() {
            files.0 = Some(open_dev(KB_DEVICE)?);
        }
        if files.1.is_none() {
            files.1 = Some(open_dev(MS_DEVICE)?);
        }
        Ok(())
    }
}

impl Gadget for DevGadget {
    fn write(&self, keyboard: bool, data: &[u8]) -> io::Result<()> {
        let mut files = self.files.lock().unwrap();
        let f = if keyboard { &mut files.0 } else { &mut files.1 };
        match f {
            Some(f) => f.write_all(data),
            None => Err(io::Error::other("gadget device is not open")),
        }
    }

    fn host_state(&self) -> Option<String> {
        udc_state()
    }

    fn wakeup(&self) -> bool {
        // A suspended host leaves writes failing with EAGAIN indefinitely.
        // Unbinding and rebinding the UDC looks like a re-plug, which wakes it.
        let ok = (|| -> io::Result<bool> {
            let Some(udc) = gadget::first_udc() else {
                return Ok(false);
            };
            *self.files.lock().unwrap() = (None, None);
            std::fs::write(gadget::UDC_FILE, "\n")?;
            sleep(Duration::from_millis(300));
            std::fs::write(gadget::UDC_FILE, &udc)?;
            for _ in 0..30 {
                sleep(Duration::from_millis(100));
                if udc_state().as_deref() == Some("configured") {
                    sleep(Duration::from_millis(800));
                    return Ok(true);
                }
            }
            Ok(false)
        })();
        match ok {
            Ok(true) => self.reopen().is_ok(),
            Ok(false) => false,
            Err(e) => {
                tracing::error!("[hid] wakeup failed: {e}");
                false
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct Motion {
    pub smooth: bool,
    pub base_ms: f64,
    pub per_root_px_ms: f64,
    pub max_ms: f64,
    pub step_ms: f64,
}

impl Motion {
    pub fn from_config(c: &Config) -> Motion {
        Motion {
            smooth: c.mouse_smooth,
            base_ms: c.mouse_move_base_ms,
            per_root_px_ms: c.mouse_move_per_root_px_ms,
            max_ms: c.mouse_move_max_ms,
            step_ms: c.mouse_step_ms.max(0.1),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Screen {
    frame: (i32, i32),
    active: (i32, i32, i32, i32),
}

#[derive(Default)]
struct Pointer {
    buttons: u8,
    x: i32,
    y: i32,
}

pub struct Hid {
    gadget: Option<Box<dyn Gadget>>,
    reason: String,
    motion: Motion,
    screen: RwLock<Screen>,
    /// Serialises whole gestures so a click never interleaves with a drag.
    op: Mutex<Pointer>,
}

/// Python's round(): halves go to the even neighbour.
fn py_round(v: f64) -> i32 {
    v.round_ties_even() as i32
}

fn ease_in_out_cubic(t: f64) -> f64 {
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

/// A frame coordinate to the target's absolute range, measured across the
/// active area (the target's real screen inside any letterbox bars).
pub fn to_abs(value: f64, origin: i32, span: i32) -> i32 {
    if span <= 1 {
        return 0;
    }
    let fraction = (value - origin as f64) / (span - 1) as f64;
    py_round(fraction * ABS_MAX as f64).clamp(0, ABS_MAX)
}

pub fn mouse_report(buttons: u8, x: i32, y: i32, wheel: i8) -> [u8; 6] {
    let (x, y) = (x as u16, y as u16);
    [
        buttons & 0x07,
        x as u8,
        (x >> 8) as u8,
        y as u8,
        (y >> 8) as u8,
        wheel as u8,
    ]
}

fn kb_report(modifiers: u8, usage: u8) -> [u8; 8] {
    [modifiers, 0, usage, 0, 0, 0, 0, 0]
}

impl Hid {
    /// Open the real gadget, honouring HID_ENABLED.
    pub fn init(cfg: &Config) -> Hid {
        let motion = Motion::from_config(cfg);
        if cfg.hid_enabled == Toggle::Off {
            tracing::info!("[hid] disabled by config — screen only");
            return Hid::unavailable(motion, "disabled by configuration");
        }
        if !(std::path::Path::new(KB_DEVICE).exists() && std::path::Path::new(MS_DEVICE).exists()) {
            let reason = format!(
                "{KB_DEVICE} and {MS_DEVICE} are missing — the USB gadget is not bound. On a Pi Zero \
                 the single USB port cannot be both a HID gadget and a capture-card host."
            );
            if cfg.hid_enabled == Toggle::On {
                tracing::error!("[hid] {reason}");
            } else {
                tracing::warn!("[hid] {reason}");
            }
            return Hid::unavailable(motion, &reason);
        }
        match DevGadget::open() {
            Ok(g) => {
                tracing::info!("[hid] gadget ready ({KB_DEVICE}, {MS_DEVICE})");
                Hid::with_gadget(motion, Box::new(g))
            }
            Err(e) => {
                let reason = format!("could not open gadget devices: {e}");
                tracing::error!("[hid] {reason}");
                Hid::unavailable(motion, &reason)
            }
        }
    }

    pub fn with_gadget(motion: Motion, gadget: Box<dyn Gadget>) -> Hid {
        Hid {
            gadget: Some(gadget),
            reason: "ready".into(),
            motion,
            screen: RwLock::new(Screen::default()),
            op: Mutex::new(Pointer::default()),
        }
    }

    pub fn unavailable(motion: Motion, reason: &str) -> Hid {
        Hid {
            gadget: None,
            reason: reason.into(),
            motion,
            screen: RwLock::new(Screen::default()),
            op: Mutex::new(Pointer::default()),
        }
    }

    /// Whether input works right now, with a reason. The host link is read
    /// live, because an unplugged lead leaves the devices open while every
    /// write fails.
    pub fn live_state(&self) -> (bool, String) {
        let Some(g) = &self.gadget else {
            return (false, self.reason.clone());
        };
        match g.host_state().as_deref() {
            Some("configured") => (true, "ready".into()),
            None => (false, "no USB device controller found".into()),
            Some("suspended") => (true, "the target is attached but asleep; it wakes on the first input".into()),
            Some(state) => (
                false,
                format!(
                    "the USB host is not attached (link state: {state}) — the target is not connected to \
                     the gadget over USB, or the cable is power-only"
                ),
            ),
        }
    }

    pub fn available(&self) -> bool {
        self.live_state().0
    }

    pub fn status(&self) -> Value {
        let s = *self.screen.read().unwrap();
        let (x, y, w, h) = s.active;
        let (ok, detail) = self.live_state();
        json!({
            "available": ok, "detail": detail,
            "keyboard": KB_DEVICE, "mouse": MS_DEVICE,
            "frame": {"width": s.frame.0, "height": s.frame.1},
            "active_area": {"x": x, "y": y, "width": w, "height": h},
            "letterboxed": (x, y, w, h) != (0, 0, s.frame.0, s.frame.1),
        })
    }

    /// Tell the module what pixel space incoming coordinates are in: the whole
    /// captured frame, and the part of it that is really the target's screen.
    pub fn set_screen(&self, width: i32, height: i32, active: Option<(i32, i32, i32, i32)>) {
        *self.screen.write().unwrap() = Screen {
            frame: (width, height),
            active: active.unwrap_or((0, 0, width, height)),
        };
    }

    fn require(&self) -> HidResult<&dyn Gadget> {
        self.gadget
            .as_deref()
            .ok_or_else(|| HidError::Unavailable(self.reason.clone()))
    }

    fn write(&self, g: &dyn Gadget, keyboard: bool, data: &[u8]) -> HidResult<()> {
        match g.write(keyboard, data) {
            Ok(()) => Ok(()),
            Err(first) => {
                if !g.wakeup() {
                    return Err(HidError::Unavailable(format!(
                        "write to the gadget failed: {first}"
                    )));
                }
                g.write(keyboard, data)
                    .map_err(|e| HidError::Unavailable(format!("write to the gadget failed: {e}")))
            }
        }
    }

    fn emit(&self, g: &dyn Gadget, p: &mut Pointer, x: i32, y: i32, wheel: i8) -> HidResult<()> {
        p.x = x;
        p.y = y;
        self.write(g, false, &mouse_report(p.buttons, x, y, wheel))
    }

    fn move_duration_ms(&self, dx: i32, dy: i32) -> f64 {
        let span = self.screen.read().unwrap().active.2.max(1) as f64;
        let pixels = (dx as f64).hypot(dy as f64) / ABS_MAX.max(1) as f64 * span;
        let ms = self.motion.base_ms + self.motion.per_root_px_ms * pixels.max(0.0).sqrt();
        ms.min(self.motion.max_ms)
    }

    fn glide(&self, g: &dyn Gadget, p: &mut Pointer, tx: i32, ty: i32) -> HidResult<()> {
        let (sx, sy) = (p.x, p.y);
        let (dx, dy) = (tx - sx, ty - sy);
        if dx == 0 && dy == 0 {
            return self.emit(g, p, tx, ty, 0);
        }
        let duration = self.move_duration_ms(dx, dy);
        let steps = ((duration / self.motion.step_ms) as i64).clamp(1, 240) as i32;
        let step = Duration::from_secs_f64((duration / steps as f64 / 1000.0).max(0.0));
        for i in 1..=steps {
            let progress = ease_in_out_cubic(i as f64 / steps as f64);
            let x = py_round(sx as f64 + dx as f64 * progress);
            let y = py_round(sy as f64 + dy as f64 * progress);
            self.emit(g, p, x, y, 0)?;
            if i < steps {
                sleep(step);
            }
        }
        // Land exactly on the target: a click must not be a unit off.
        if (p.x, p.y) != (tx, ty) {
            self.emit(g, p, tx, ty, 0)?;
        }
        Ok(())
    }

    fn goto(
        &self,
        g: &dyn Gadget,
        p: &mut Pointer,
        x: f64,
        y: f64,
        smooth: Option<bool>,
    ) -> HidResult<()> {
        let (ax, ay, aw, ah) = self.screen.read().unwrap().active;
        let (tx, ty) = (to_abs(x, ax, aw), to_abs(y, ay, ah));
        if smooth.unwrap_or(self.motion.smooth) {
            self.glide(g, p, tx, ty)
        } else {
            self.emit(g, p, tx, ty, 0)
        }
    }

    pub fn move_to(&self, x: f64, y: f64, smooth: Option<bool>) -> HidResult<()> {
        let g = self.require()?;
        let mut p = self.op.lock().unwrap();
        self.goto(g, &mut p, x, y, smooth)
    }

    pub fn click(
        &self,
        x: f64,
        y: f64,
        button: &str,
        count: i64,
        smooth: Option<bool>,
    ) -> HidResult<()> {
        let g = self.require()?;
        if !(1..=3).contains(&count) {
            return Err(HidError::Invalid("count must be 1, 2 or 3".into()));
        }
        let bit = button_bit(button)?;
        let mut p = self.op.lock().unwrap();
        self.goto(g, &mut p, x, y, smooth)?;
        sleep(Duration::from_millis(HOVER_MS));
        for n in 0..count {
            p.buttons = bit;
            let (cx, cy) = (p.x, p.y);
            self.emit(g, &mut p, cx, cy, 0)?;
            sleep(Duration::from_millis(PRESS_MS));
            p.buttons = 0;
            self.emit(g, &mut p, cx, cy, 0)?;
            if n + 1 < count {
                sleep(Duration::from_millis(60)); // inside every OS's double-click interval
            }
        }
        Ok(())
    }

    pub fn drag(
        &self,
        from: (f64, f64),
        to: (f64, f64),
        button: &str,
        smooth: Option<bool>,
    ) -> HidResult<()> {
        let g = self.require()?;
        let bit = button_bit(button)?;
        let mut p = self.op.lock().unwrap();
        let result = (|| {
            self.goto(g, &mut p, from.0, from.1, smooth)?;
            sleep(Duration::from_millis(HOVER_MS));
            p.buttons = bit;
            let (cx, cy) = (p.x, p.y);
            self.emit(g, &mut p, cx, cy, 0)?;
            sleep(Duration::from_millis(PRESS_MS));
            self.goto(g, &mut p, to.0, to.1, smooth)?;
            sleep(Duration::from_millis(PRESS_MS));
            p.buttons = 0;
            let (cx, cy) = (p.x, p.y);
            self.emit(g, &mut p, cx, cy, 0)
        })();
        p.buttons = 0;
        result
    }

    /// Scroll by a signed number of notches: positive up, negative down.
    pub fn scroll(&self, x: f64, y: f64, amount: i64, smooth: Option<bool>) -> HidResult<()> {
        let g = self.require()?;
        if amount == 0 {
            return Ok(());
        }
        let step: i8 = if amount > 0 { 1 } else { -1 };
        let mut p = self.op.lock().unwrap();
        self.goto(g, &mut p, x, y, smooth)?;
        for _ in 0..amount.unsigned_abs() {
            let (cx, cy) = (p.x, p.y);
            self.emit(g, &mut p, cx, cy, step)?;
            // A notch is an edge, not a state: clear it.
            self.emit(g, &mut p, cx, cy, 0)?;
            sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    fn tap(&self, g: &dyn Gadget, modifiers: u8, usage: u8, hold_ms: u64) -> HidResult<()> {
        self.write(g, true, &kb_report(modifiers, usage))?;
        sleep(Duration::from_millis(hold_ms));
        self.write(g, true, &KB_RELEASE)
    }

    /// Type a string. Returns the characters with no US-layout mapping, which
    /// are skipped so one stray emoji does not lose the sentence.
    pub fn type_text(&self, text: &str) -> HidResult<Vec<char>> {
        let g = self.require()?;
        let mut skipped = Vec::new();
        let _p = self.op.lock().unwrap();
        for c in text.chars() {
            match keys::char_key(c) {
                Some((usage, shift)) => self.tap(
                    g,
                    if shift { keys::MOD_LSHIFT } else { 0 },
                    usage,
                    KEYSTROKE_MS,
                )?,
                None => skipped.push(c),
            }
        }
        Ok(skipped)
    }

    pub fn press_key(&self, combo: &str) -> HidResult<()> {
        let g = self.require()?;
        let (modifiers, usage) = keys::parse_combo(combo).map_err(HidError::Invalid)?;
        let _p = self.op.lock().unwrap();
        self.tap(g, modifiers, usage, 50)
    }

    pub fn release_all(&self) {
        let Some(g) = self.gadget.as_deref() else {
            return;
        };
        let mut p = self.op.lock().unwrap_or_else(|e| e.into_inner());
        p.buttons = 0;
        let _ = g.write(true, &KB_RELEASE);
        let _ = g.write(false, &mouse_report(0, p.x, p.y, 0));
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;

    #[derive(Default)]
    pub struct Recorded {
        pub mouse: Vec<[u8; 6]>,
        pub keyboard: Vec<[u8; 8]>,
    }

    /// Records every report instead of writing a device.
    #[derive(Clone)]
    pub struct RecordingGadget {
        pub log: Arc<Mutex<Recorded>>,
        pub state: Arc<Mutex<Option<String>>>,
    }

    impl RecordingGadget {
        pub fn new() -> RecordingGadget {
            RecordingGadget {
                log: Arc::default(),
                state: Arc::new(Mutex::new(Some("configured".into()))),
            }
        }
        pub fn positions(&self) -> Vec<(i32, i32)> {
            self.log
                .lock()
                .unwrap()
                .mouse
                .iter()
                .map(|r| {
                    (
                        u16::from_le_bytes([r[1], r[2]]) as i32,
                        u16::from_le_bytes([r[3], r[4]]) as i32,
                    )
                })
                .collect()
        }
        pub fn buttons(&self) -> Vec<u8> {
            self.log
                .lock()
                .unwrap()
                .mouse
                .iter()
                .map(|r| r[0])
                .collect()
        }
        pub fn wheels(&self) -> Vec<i8> {
            self.log
                .lock()
                .unwrap()
                .mouse
                .iter()
                .map(|r| r[5] as i8)
                .collect()
        }
        pub fn keyboard(&self) -> Vec<[u8; 8]> {
            self.log.lock().unwrap().keyboard.clone()
        }
        pub fn clear(&self) {
            *self.log.lock().unwrap() = Recorded::default();
        }
    }

    impl Gadget for RecordingGadget {
        fn write(&self, keyboard: bool, data: &[u8]) -> io::Result<()> {
            let mut log = self.log.lock().unwrap();
            if keyboard {
                log.keyboard.push(data.try_into().unwrap());
            } else {
                log.mouse.push(data.try_into().unwrap());
            }
            Ok(())
        }
        fn host_state(&self) -> Option<String> {
            self.state.lock().unwrap().clone()
        }
        fn wakeup(&self) -> bool {
            false
        }
    }

    pub fn motion(smooth: bool) -> Motion {
        Motion {
            smooth,
            base_ms: 80.0,
            per_root_px_ms: 14.0,
            max_ms: 600.0,
            step_ms: 8.0,
        }
    }

    pub fn recording_hid(w: i32, h: i32) -> (Hid, RecordingGadget) {
        let g = RecordingGadget::new();
        let hid = Hid::with_gadget(motion(true), Box::new(g.clone()));
        hid.set_screen(w, h, None);
        (hid, g)
    }

    #[test]
    fn smooth_moves_interpolate_and_land_exactly() {
        let (hid, g) = recording_hid(1920, 1080);
        hid.move_to(1800.0, 1000.0, Some(true)).unwrap();
        let pos = g.positions();
        assert!(pos.len() > 10, "{} reports", pos.len());
        assert_eq!(
            *pos.last().unwrap(),
            (to_abs(1800.0, 0, 1920), to_abs(1000.0, 0, 1080))
        );
        assert!(
            pos.windows(2).all(|w| w[1].0 >= w[0].0 && w[1].1 >= w[0].1),
            "monotonic"
        );
    }

    #[test]
    fn unsmoothed_moves_teleport() {
        let (hid, g) = recording_hid(1920, 1080);
        hid.move_to(1800.0, 1000.0, Some(false)).unwrap();
        assert_eq!(g.positions().len(), 1);
    }

    #[test]
    fn the_path_is_eased() {
        let (hid, g) = recording_hid(1920, 1080);
        hid.move_to(1919.0, 0.0, Some(true)).unwrap();
        let xs: Vec<f64> = g.positions().iter().map(|p| p.0 as f64).collect();
        let span = *xs.last().unwrap();
        let quarter = xs[xs.len() / 4];
        let half = xs[xs.len() / 2];
        assert!(
            quarter / span < 0.2,
            "first quarter covered {}",
            quarter / span
        );
        assert!((half / span - 0.5).abs() < 0.12, "half {}", half / span);
    }

    #[test]
    fn a_zero_distance_smooth_move_reports_once() {
        let (hid, g) = recording_hid(1920, 1080);
        hid.move_to(0.0, 0.0, Some(true)).unwrap();
        assert_eq!(g.positions(), vec![(0, 0)]);
    }

    #[test]
    fn corners_map_to_the_ends_of_the_range() {
        assert_eq!(to_abs(0.0, 0, 1920), 0);
        assert_eq!(to_abs(1919.0, 0, 1920), ABS_MAX);
        assert_eq!(to_abs(-50.0, 0, 1920), 0);
        assert_eq!(to_abs(5000.0, 0, 1920), ABS_MAX);
        assert_eq!(to_abs(10.0, 0, 1), 0);
    }

    #[test]
    fn letterboxed_coordinates_are_measured_across_the_active_area() {
        let (hid, g) = recording_hid(1920, 1080);
        hid.set_screen(1920, 1080, Some((128, 0, 1663, 1080)));
        hid.move_to(959.5, 540.0, Some(false)).unwrap();
        let (x, _) = g.positions()[0];
        let px = x as f64 / ABS_MAX as f64 * 1662.0 + 128.0;
        assert!((px - 959.5).abs() < 1.0);
        g.clear();
        hid.move_to(1360.0, 93.0, Some(false)).unwrap();
        let (x, _) = g.positions()[0];
        let naive = to_abs(1360.0, 0, 1920);
        let drift = (x - naive) as f64 / ABS_MAX as f64 * 1920.0;
        assert!((35.0..70.0).contains(&drift.abs()), "drift {drift}");
        let s = hid.status();
        assert_eq!(s["letterboxed"], true);
        assert_eq!(s["active_area"]["x"], 128);
        hid.set_screen(1920, 1080, Some((0, 60, 1920, 960)));
        g.clear();
        hid.move_to(0.0, 60.0, Some(false)).unwrap();
        assert_eq!(g.positions()[0], (0, 0));
    }

    #[test]
    fn clicks_hover_then_press_in_place() {
        let (hid, g) = recording_hid(1920, 1080);
        let start = Instant::now();
        hid.click(500.0, 400.0, "left", 1, Some(false)).unwrap();
        assert!(start.elapsed().as_secs_f64() >= 0.15);
        let (pos, buttons) = (g.positions(), g.buttons());
        let press = buttons.iter().position(|&b| b == 1).unwrap();
        assert!(press > 0 && pos[press] == pos[press - 1]);
        assert_eq!(*buttons.last().unwrap(), 0);
    }

    #[test]
    fn double_and_other_buttons() {
        let (hid, g) = recording_hid(1920, 1080);
        hid.click(10.0, 10.0, "left", 2, Some(false)).unwrap();
        let presses = g
            .buttons()
            .windows(2)
            .filter(|w| w[0] == 0 && w[1] == 1)
            .count();
        assert_eq!(presses, 2);
        g.clear();
        hid.click(10.0, 10.0, "right", 1, Some(false)).unwrap();
        assert!(g.buttons().contains(&2));
        g.clear();
        hid.click(10.0, 10.0, "middle", 1, Some(false)).unwrap();
        assert!(g.buttons().contains(&4));
        assert_eq!(
            hid.click(1.0, 1.0, "side", 1, None),
            Err(HidError::Invalid(
                "unknown button 'side'; expected one of ['left', 'middle', 'right']".into()
            ))
        );
        assert_eq!(
            hid.click(1.0, 1.0, "side", 4, None),
            Err(HidError::Invalid("count must be 1, 2 or 3".into()))
        );
    }

    #[test]
    fn a_smooth_drag_holds_the_button_through_the_motion() {
        let (hid, g) = recording_hid(1920, 1080);
        hid.drag((100.0, 100.0), (900.0, 700.0), "left", Some(true))
            .unwrap();
        let held = g.buttons().iter().filter(|&&b| b == 1).count();
        assert!(held > 5, "held for {held}");
        assert_eq!(*g.buttons().last().unwrap(), 0);
    }

    #[test]
    fn scroll_notches_are_edges() {
        let (hid, g) = recording_hid(1920, 1080);
        hid.scroll(10.0, 10.0, 3, Some(false)).unwrap();
        let nonzero: Vec<i8> = g.wheels().into_iter().filter(|&w| w != 0).collect();
        assert_eq!(nonzero, vec![1, 1, 1]);
        assert_eq!(*g.wheels().last().unwrap(), 0);
        g.clear();
        hid.scroll(10.0, 10.0, -2, Some(false)).unwrap();
        let nonzero: Vec<i8> = g.wheels().into_iter().filter(|&w| w != 0).collect();
        assert_eq!(nonzero, vec![-1, -1]);
    }

    #[test]
    fn typing() {
        let (hid, g) = recording_hid(1920, 1080);
        assert!(hid.type_text("ab").unwrap().is_empty());
        let kb = g.keyboard();
        assert_eq!(kb.len(), 4);
        assert_eq!(kb[0][2], 0x04);
        assert_eq!(kb[1], [0; 8]);
        g.clear();
        hid.type_text("A").unwrap();
        assert_eq!(g.keyboard()[0][0], keys::MOD_LSHIFT);
        let skipped = hid.type_text("a—b😀").unwrap();
        assert_eq!(skipped, vec!['—', '😀']);
        assert!(hid.type_text("Hello, World! 123").unwrap().is_empty());
    }

    #[test]
    fn host_link_states() {
        let (hid, g) = recording_hid(1920, 1080);
        assert_eq!(hid.live_state(), (true, "ready".into()));
        *g.state.lock().unwrap() = Some("not attached".into());
        let (ok, detail) = hid.live_state();
        assert!(!ok && detail.contains("not attached"));
        *g.state.lock().unwrap() = Some("suspended".into());
        assert!(hid.available());
        *g.state.lock().unwrap() = None;
        assert_eq!(
            hid.live_state(),
            (false, "no USB device controller found".into())
        );
        let off = Hid::unavailable(motion(true), "disabled by configuration");
        assert_eq!(
            off.move_to(1.0, 1.0, None),
            Err(HidError::Unavailable("disabled by configuration".into()))
        );
        assert_eq!(off.status()["available"], false);
    }
}
