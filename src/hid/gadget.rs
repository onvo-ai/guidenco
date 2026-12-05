//! Configure the USB HID gadget through configfs: a boot keyboard on hidg0
//! and an absolute mouse with a wheel on hidg1.
//!
//! Two interfaces rather than one composite: Windows only enables "allow this
//! device to wake the computer" for a true boot keyboard (dedicated interface,
//! subclass 1, protocol 1, 8-byte report, no report IDs). The IDs mimic a
//! Logitech Unifying Receiver, which Windows treats as wake-capable.

use std::fs;
use std::io;
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

pub const GADGET: &str = "/sys/kernel/config/usb_gadget/hid_keyboard";
pub const UDC_FILE: &str = "/sys/kernel/config/usb_gadget/hid_keyboard/UDC";

pub const KEYBOARD_REPORT_DESC: [u8; 63] = [
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01,
    0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x03, 0x95, 0x05, 0x75, 0x01,
    0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91, 0x03, 0x95, 0x06,
    0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xc0,
];

pub const MOUSE_REPORT_DESC: [u8; 72] = [
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x03,
    0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x05, 0x75, 0x01, 0x81, 0x03,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x00, 0x26, 0xff, 0x7f, 0x35, 0x00, 0x46, 0xff, 0x7f,
    0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x35, 0x00, 0x45, 0x00,
    0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xc0, 0xc0,
];

pub fn first_udc() -> Option<String> {
    let mut names: Vec<String> = fs::read_dir("/sys/class/udc")
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.into_iter().next()
}

fn w(path: impl AsRef<Path>, value: impl AsRef<[u8]>) {
    let _ = fs::write(path, value);
}

/// Recreate the gadget from scratch and bind it. Idempotent.
pub fn setup() -> io::Result<String> {
    let g = Path::new(GADGET);
    if !Path::new("/sys/kernel/config/usb_gadget").exists() {
        return Err(io::Error::other(
            "configfs usb_gadget is not available (is libcomposite loaded?)",
        ));
    }
    // Force-unbind so descriptor changes take effect, then tear down.
    w(g.join("UDC"), "\n");
    sleep(Duration::from_millis(300));
    for link in ["configs/c.1/hid.usb0", "configs/c.1/hid.usb1"] {
        let _ = fs::remove_file(g.join(link));
    }
    for dir in [
        "functions/hid.usb0",
        "functions/hid.usb1",
        "configs/c.1/strings/0x409",
        "configs/c.1",
        "strings/0x409",
        "",
    ] {
        let _ = fs::remove_dir(g.join(dir));
    }
    sleep(Duration::from_millis(200));

    for dir in [
        "strings/0x409",
        "configs/c.1/strings/0x409",
        "functions/hid.usb0",
        "functions/hid.usb1",
    ] {
        fs::create_dir_all(g.join(dir))?;
    }
    w(g.join("idVendor"), "0x046d");
    w(g.join("idProduct"), "0xc52b");
    w(g.join("bcdDevice"), "0x0200");
    w(g.join("bcdUSB"), "0x0200");
    w(g.join("strings/0x409/serialnumber"), "d5e4f3a2b1c07061");
    w(g.join("strings/0x409/manufacturer"), "Logitech");
    w(g.join("strings/0x409/product"), "USB Receiver");
    w(g.join("configs/c.1/strings/0x409/configuration"), "HID");
    // Self-powered and remote-wakeup capable: the Pi has its own supply.
    w(g.join("configs/c.1/bmAttributes"), "0xe0");
    w(g.join("configs/c.1/MaxPower"), "0");

    w(g.join("functions/hid.usb0/protocol"), "1");
    w(g.join("functions/hid.usb0/subclass"), "1");
    w(g.join("functions/hid.usb0/report_length"), "8");
    fs::write(
        g.join("functions/hid.usb0/report_desc"),
        KEYBOARD_REPORT_DESC,
    )?;

    w(g.join("functions/hid.usb1/protocol"), "0");
    w(g.join("functions/hid.usb1/subclass"), "0");
    w(g.join("functions/hid.usb1/report_length"), "6");
    fs::write(g.join("functions/hid.usb1/report_desc"), MOUSE_REPORT_DESC)?;

    // Keyboard first so Windows enumerates it as interface 0.
    for f in ["hid.usb0", "hid.usb1"] {
        let _ =
            std::os::unix::fs::symlink(g.join("functions").join(f), g.join("configs/c.1").join(f));
    }
    let udc = first_udc().ok_or_else(|| {
        io::Error::other("no USB device controller (is dwc2 in peripheral mode?)")
    })?;
    fs::write(g.join("UDC"), &udc)?;
    Ok(udc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors_have_the_documented_lengths() {
        assert_eq!(KEYBOARD_REPORT_DESC.len(), 63);
        assert_eq!(*KEYBOARD_REPORT_DESC.last().unwrap(), 0xc0);
        assert_eq!(
            &MOUSE_REPORT_DESC[MOUSE_REPORT_DESC.len() - 2..],
            &[0xc0, 0xc0]
        );
    }
}
