//! The EDID the CSI adapter advertises to the source.
//!
//! The TC358743 has no EDID of its own; whatever we hand it decides what the
//! source sends. The Pi Zero 2 W wires two CSI lanes to the adapter: enough
//! for 1080p30, not for 1080p60, so 1080p60 must never be advertised.
//! Built from readable timings so the checksums are always right.

pub const BLOCK: usize = 128;
pub const DESCRIPTOR: usize = 18;

fn seal(mut block: Vec<u8>) -> Vec<u8> {
    assert!(
        block.len() < BLOCK,
        "block is {} bytes, over the {} limit",
        block.len(),
        BLOCK - 1
    );
    block.resize(BLOCK - 1, 0);
    let sum: u32 = block.iter().map(|&b| b as u32).sum();
    block.push((256 - (sum % 256)) as u8);
    block
}

fn manufacturer(code: &str) -> [u8; 2] {
    let bits = code.bytes().fold(0u16, |acc, l| {
        (acc << 5) | (l.to_ascii_uppercase() - b'A' + 1) as u16
    });
    bits.to_be_bytes()
}

#[derive(Clone, Copy)]
pub struct Timing {
    pub pixel_clock_khz: u32,
    pub h_active: u32,
    pub h_front: u32,
    pub h_sync: u32,
    pub h_blank: u32,
    pub v_active: u32,
    pub v_front: u32,
    pub v_sync: u32,
    pub v_blank: u32,
    pub width_mm: u32,
    pub height_mm: u32,
}

/// 1920x1080 at 30 Hz, CEA format 34. The porches are the format's own.
pub const TIMING_1080P30: Timing = Timing {
    pixel_clock_khz: 74250,
    h_active: 1920,
    h_front: 88,
    h_sync: 44,
    h_blank: 280,
    v_active: 1080,
    v_front: 4,
    v_sync: 5,
    v_blank: 45,
    width_mm: 520,
    height_mm: 290,
};

/// One 18-byte detailed timing descriptor.
pub fn detailed_timing(t: &Timing) -> Result<[u8; DESCRIPTOR], String> {
    if t.pixel_clock_khz % 10 != 0 {
        return Err("pixel clock must be a multiple of 10 kHz".into());
    }
    let clock = t.pixel_clock_khz / 10;
    if !(1..=0xFFFF).contains(&clock) {
        return Err("pixel clock out of range".into());
    }
    let b = |v: u32| (v & 0xFF) as u8;
    Ok([
        b(clock),
        b(clock >> 8),
        b(t.h_active),
        b(t.h_blank),
        (((t.h_active >> 8) & 0x0F) << 4 | ((t.h_blank >> 8) & 0x0F)) as u8,
        b(t.v_active),
        b(t.v_blank),
        (((t.v_active >> 8) & 0x0F) << 4 | ((t.v_blank >> 8) & 0x0F)) as u8,
        b(t.h_front),
        b(t.h_sync),
        (((t.v_front & 0x0F) << 4) | (t.v_sync & 0x0F)) as u8,
        ((((t.h_front >> 8) & 0x03) << 6)
            | (((t.h_sync >> 8) & 0x03) << 4)
            | (((t.v_front >> 4) & 0x03) << 2)
            | ((t.v_sync >> 4) & 0x03)) as u8,
        b(t.width_mm),
        b(t.height_mm),
        (((t.width_mm >> 8) & 0x0F) << 4 | ((t.height_mm >> 8) & 0x0F)) as u8,
        0x00,
        0x00,
        0x1E, // digital separate sync, both polarities +
    ])
}

fn text_descriptor(tag: u8, text: &str) -> Vec<u8> {
    let mut body: Vec<u8> = text.bytes().filter(u8::is_ascii).take(13).collect();
    if body.len() < 13 {
        body.push(0x0A);
        body.resize(13, 0x20);
    }
    let mut d = vec![0x00, 0x00, 0x00, tag, 0x00];
    d.extend(body);
    d
}

fn range_limits(v_min: u8, v_max: u8, h_min: u8, h_max: u8, max_clock_mhz: u32) -> [u8; 18] {
    [
        0x00,
        0x00,
        0x00,
        0xFD,
        0x00,
        v_min,
        v_max,
        h_min,
        h_max,
        // Units of 10 MHz, rounded up so no accepted mode is advertised away.
        max_clock_mhz.div_ceil(10) as u8,
        0x00,
        0x0A,
        0x20,
        0x20,
        0x20,
        0x20,
        0x20,
        0x20,
    ]
}

fn base_block(name: &str) -> Vec<u8> {
    let dtd = detailed_timing(&TIMING_1080P30).unwrap();
    let mut b = vec![0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00];
    b.extend(manufacturer("GDC"));
    b.extend(1u16.to_le_bytes()); // product code
    b.extend(0u32.to_le_bytes()); // serial
    b.extend([0x01, 0x22]); // week 1, 2024
    b.extend([0x01, 0x03]); // EDID 1.3
    b.push(0x80); // digital input
    b.extend([52, 29]); // screen size, cm
    b.push(0x78); // gamma 2.2
    b.push(0x0E); // RGB, sRGB, preferred timing
    b.extend([0xEE, 0x91, 0xA3, 0x54, 0x4C, 0x99, 0x26, 0x0F, 0x50, 0x54]);
    b.extend([0x20, 0x00, 0x00]); // established: 640x480@60 only
    for _ in 0..8 {
        b.extend([0x01, 0x01]); // no standard timings
    }
    b.extend(dtd);
    b.extend(range_limits(24, 75, 15, 70, 75));
    b.extend(text_descriptor(0xFC, name));
    b.extend([0x00, 0x00, 0x00, 0x10, 0x00]);
    b.extend([0u8; 13]);
    b.push(0x01); // one extension block
    seal(b)
}

fn cea_block() -> Vec<u8> {
    // Accepted formats, most preferred first. 1080p60 (16) deliberately absent.
    let video = [(2 << 5) | 3, 34 | 0x80, 4, 1];
    // HDMI vendor block; without it the source treats us as DVI.
    let vendor = [(3 << 5) | 5, 0x03, 0x0C, 0x00, 0x10, 0x00];
    let mut b = vec![0x02, 0x03, (4 + video.len() + vendor.len()) as u8, 0x01];
    b.extend(video);
    b.extend(vendor);
    b.extend(detailed_timing(&TIMING_1080P30).unwrap());
    seal(b)
}

/// The full EDID: base block plus CEA extension.
pub fn build(name: &str) -> Vec<u8> {
    let mut e = base_block(name);
    e.extend(cea_block());
    e
}

/// Plain hex, 16 bytes to a line.
#[cfg(test)]
pub fn to_hex(edid: &[u8]) -> String {
    let mut s = String::new();
    for chunk in edid.chunks(16) {
        for b in chunk {
            s.push_str(&format!("{b:02x}"));
        }
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOLDEN: &str = "00ffffffffffff001c830100000000000122010380341d780eee91a3544c99260f505420000001010101010101010101010101010101011d801871382d40582c450008222100001e000000fd00184b0f4608000a202020202020000000fc0067756964656e636f0a20202020000000100000000000000000000000000000011a02030e0143a2040165030c001000011d801871382d40582c450008222100001e000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000080";

    fn video_formats(cea: &[u8]) -> Vec<u8> {
        let (mut off, end, mut found) = (4usize, cea[2] as usize, vec![]);
        while off < end {
            let (tag, len) = (cea[off] >> 5, (cea[off] & 0x1F) as usize);
            if tag == 2 {
                found = cea[off + 1..off + 1 + len]
                    .iter()
                    .map(|b| b & 0x7F)
                    .collect();
            }
            off += 1 + len;
        }
        found
    }

    #[test]
    fn byte_for_byte_identical_to_the_python_build() {
        assert_eq!(to_hex(&build("guidenco")).replace('\n', ""), GOLDEN);
    }

    #[test]
    fn both_blocks_sum_to_zero() {
        let e = build("guidenco");
        assert_eq!(e.len(), 256);
        for block in e.chunks(128) {
            assert_eq!(block.iter().map(|&b| b as u32).sum::<u32>() % 256, 0);
        }
    }

    #[test]
    fn base_block() {
        let b = &build("guidenco")[..128];
        assert_eq!(&b[..8], &[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
        assert_eq!(&b[18..20], &[0x01, 0x03]);
        assert_eq!(b[20] & 0x80, 0x80);
        assert_eq!(b[126], 1);
        let dtd = &b[54..72];
        let clock = u16::from_le_bytes([dtd[0], dtd[1]]) as u32 * 10;
        let h = dtd[2] as u32 | ((dtd[4] as u32 >> 4) << 8);
        let v = dtd[5] as u32 | ((dtd[7] as u32 >> 4) << 8);
        assert_eq!((clock, h, v), (74250, 1920, 1080));
    }

    #[test]
    fn cea_block_advertises_1080p30_and_never_1080p60() {
        let cea = &build("guidenco")[128..];
        assert_eq!(&cea[..2], &[0x02, 0x03]);
        let formats = video_formats(cea);
        assert!(formats.contains(&34));
        assert!(!formats.contains(&16) && !formats.contains(&31));
        assert!(
            cea.windows(3).any(|w| w == [0x03, 0x0C, 0x00]),
            "HDMI vendor block"
        );
    }

    #[test]
    fn timing_math_splits_values_across_the_shared_high_byte() {
        let d = detailed_timing(&TIMING_1080P30).unwrap();
        assert_eq!(d.len(), DESCRIPTOR);
        assert_eq!(d[2], (1920 & 0xFF) as u8);
        assert_eq!(d[3], (280 & 0xFF) as u8);
        assert_eq!(d[4], ((1920 >> 8) << 4 | (280 >> 8)) as u8);
        assert_eq!((d[8], d[9], d[10]), (88, 44, (4 << 4) | 5));
        let bad = Timing {
            pixel_clock_khz: 74251,
            ..TIMING_1080P30
        };
        assert!(detailed_timing(&bad).is_err());
    }

    #[test]
    fn hex_is_sixteen_bytes_a_line() {
        let hex = to_hex(&build("guidenco"));
        let lines: Vec<&str> = hex.trim().lines().collect();
        assert_eq!(lines.len(), 16);
        assert!(lines.iter().all(|l| l.len() == 32));
    }
}
