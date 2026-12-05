//! Find the part of the frame that is actually the screen.
//!
//! When the source's aspect ratio differs from the capture size it pads with
//! black bars. Pointer position is sent as a fraction of the target's screen,
//! so ignoring the bars puts every click off by up to a bar's width.
//!
//! This is the same algorithm as ffmpeg's cropdetect (limit 24, round 2) run
//! natively on the decoded luma plane: no subprocess, ~tens of ms per frame.

use turbojpeg::{Decompressor, Image, PixelFormat};

/// Luma at or below this counts as black (ffmpeg's default).
pub const BLACK_LIMIT: u64 = 24;
/// Refuse a detection covering less of the frame than this: a very dark
/// screen would otherwise be mistaken for bars.
pub const MIN_AREA_FRACTION: f64 = 0.40;
/// How far the two bars on an axis may differ and still count as padding.
const SYMMETRY_TOLERANCE_PX: i64 = 8;
const ROUND: i64 = 2;

pub type Area = (u32, u32, u32, u32);

/// cropdetect on a grayscale plane. Returns (x, y, w, h), which may be
/// nonsensical (w or h <= 0) for an all-black frame, as ffmpeg's is.
pub fn cropdetect(
    pixels: &[u8],
    width: usize,
    height: usize,
    stride: usize,
) -> (i64, i64, i64, i64) {
    let row_lit = |y: usize| {
        let row = &pixels[y * stride..y * stride + width];
        row.iter().map(|&p| p as u64).sum::<u64>() > BLACK_LIMIT * width as u64
    };
    let col_lit = |x: usize| {
        (0..height)
            .map(|y| pixels[y * stride + x] as u64)
            .sum::<u64>()
            > BLACK_LIMIT * height as u64
    };

    let (w, h) = (width as i64, height as i64);
    let y1 = (0..h).find(|&y| row_lit(y as usize)).unwrap_or(h - 1);
    let y2 = (0..h)
        .rev()
        .take_while(|&y| y > y1)
        .find(|&y| row_lit(y as usize))
        .unwrap_or(0);
    let x1 = (0..w).find(|&x| col_lit(x as usize)).unwrap_or(w - 1);
    let x2 = (0..w)
        .rev()
        .take_while(|&x| x > x1)
        .find(|&x| col_lit(x as usize))
        .unwrap_or(0);

    let mut x = (x1 + 1) & !1;
    let mut y = (y1 + 1) & !1;
    let mut cw = x2 - x + 1;
    let mut ch = y2 - y + 1;
    let shrink = cw.rem_euclid(ROUND);
    cw -= shrink;
    x += (shrink / 2 + 1) & !1;
    let shrink = ch.rem_euclid(ROUND);
    ch -= shrink;
    y += (shrink / 2 + 1) & !1;
    (x, y, cw, ch)
}

/// The active screen area within a frame. None means "could not tell", which
/// is not the same as "no bars": the caller keeps what it already had.
pub fn detect(jpeg: &[u8], width: u32, height: u32) -> Option<Area> {
    if jpeg.is_empty() || width == 0 || height == 0 {
        return None;
    }
    let mut d = Decompressor::new().ok()?;
    let header = match d.read_header(jpeg) {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(
                "[letterbox] could not decode the frame ({e}); keeping the area already in use"
            );
            return None;
        }
    };
    let (dw, dh) = (header.width, header.height);
    let mut pixels = vec![0u8; dw * dh];
    let image = Image {
        pixels: pixels.as_mut_slice(),
        width: dw,
        pitch: dw,
        height: dh,
        format: PixelFormat::GRAY,
    };
    if let Err(e) = d.decompress(jpeg, image) {
        tracing::warn!(
            "[letterbox] could not decode the frame ({e}); keeping the area already in use"
        );
        return None;
    }
    judge(cropdetect(&pixels, dw, dh, dw), width, height)
}

/// Sanity, minimum-area and symmetry rules applied to a raw crop.
pub fn judge(crop: (i64, i64, i64, i64), width: u32, height: u32) -> Option<Area> {
    let (mut x, mut y, mut w, mut h) = crop;
    let (fw, fh) = (width as i64, height as i64);
    if w <= 0 || h <= 0 || x < 0 || y < 0 || x + w > fw || y + h > fh {
        tracing::warn!("[letterbox] ignoring nonsensical crop {w}x{h}+{x}+{y}");
        return None;
    }
    if ((w * h) as f64) < (fw * fh) as f64 * MIN_AREA_FRACTION {
        tracing::info!(
            "[letterbox] detected area {w}x{h} is under {:.0}% of the frame; treating the whole frame as the \
             screen. A very dark screen can look like letterboxing.",
            MIN_AREA_FRACTION * 100.0
        );
        return Some((0, 0, width, height));
    }
    // Scaler padding is centred; dark content at one edge is not.
    if (x - (fw - (x + w))).abs() > SYMMETRY_TOLERANCE_PX {
        tracing::info!(
            "[letterbox] left/right bars differ ({x}px vs {}px); that is dark content rather than padding, so \
             the full width is used",
            fw - (x + w)
        );
        x = 0;
        w = fw;
    }
    if (y - (fh - (y + h))).abs() > SYMMETRY_TOLERANCE_PX {
        tracing::info!(
            "[letterbox] top/bottom bars differ ({y}px vs {}px); that is dark content rather than padding, so \
             the full height is used",
            fh - (y + h)
        );
        y = 0;
        h = fh;
    }
    if (x, y, w, h) != (0, 0, fw, fh) {
        tracing::info!(
            "[letterbox] screen occupies {w}x{h} at +{x}+{y} of the {fw}x{fh} frame (bars: {x} left, {} right, \
             {y} top, {} bottom)",
            fw - (x + w),
            fh - (y + h)
        );
    }
    Some((x as u32, y as u32, w as u32, h as u32))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A JPEG of a black frame with a bright box at (bx, by, bw, bh).
    pub fn boxed_jpeg(w: usize, h: usize, bx: usize, by: usize, bw: usize, bh: usize) -> Vec<u8> {
        let mut pixels = vec![0u8; w * h];
        for y in by..by + bh {
            for x in bx..bx + bw {
                pixels[y * w + x] = 200;
            }
        }
        let image = Image {
            pixels: pixels.as_slice(),
            width: w,
            pitch: w,
            height: h,
            format: PixelFormat::GRAY,
        };
        turbojpeg::compress(image, 90, turbojpeg::Subsamp::Gray)
            .unwrap()
            .to_vec()
    }

    #[test]
    fn no_bars_is_the_full_frame() {
        assert_eq!(
            detect(&boxed_jpeg(640, 480, 0, 0, 640, 480), 640, 480),
            Some((0, 0, 640, 480))
        );
    }

    #[test]
    fn a_pillarbox_is_found() {
        let (x, y, w, h) = detect(&boxed_jpeg(640, 480, 80, 0, 480, 480), 640, 480).unwrap();
        assert!(
            (x as i64 - 80).abs() <= 4 && (w as i64 - 480).abs() <= 8,
            "{x} {w}"
        );
        assert_eq!((y, h), (0, 480));
    }

    #[test]
    fn a_letterbox_is_found() {
        let (_, y, _, h) = detect(&boxed_jpeg(640, 480, 0, 60, 640, 360), 640, 480).unwrap();
        assert!(
            (y as i64 - 60).abs() <= 4 && (h as i64 - 360).abs() <= 8,
            "{y} {h}"
        );
    }

    #[test]
    fn a_small_bright_region_is_not_mistaken_for_the_screen() {
        // Either "could not tell" (keep the current area) or the whole frame,
        // never a 40px screen.
        let r = detect(&boxed_jpeg(640, 480, 300, 220, 40, 40), 640, 480);
        assert!(matches!(r, None | Some((0, 0, 640, 480))), "{r:?}");
        let r = detect(&boxed_jpeg(640, 480, 200, 140, 240, 200), 640, 480);
        assert_eq!(r, Some((0, 0, 640, 480)), "under 40% of the frame");
    }

    #[test]
    fn all_black_and_garbage_are_unknown() {
        assert_eq!(detect(&boxed_jpeg(64, 64, 0, 0, 0, 0), 64, 64), None);
        assert_eq!(detect(b"not a jpeg", 64, 64), None);
        assert_eq!(detect(b"", 64, 64), None);
    }

    #[test]
    fn symmetric_bars_within_tolerance_are_kept() {
        assert_eq!(
            judge((129, 0, 1662, 1080), 1920, 1080),
            Some((129, 0, 1662, 1080))
        );
    }

    #[test]
    fn an_asymmetric_axis_resets_to_full() {
        assert_eq!(
            judge((129, 36, 1662, 1044), 1920, 1080),
            Some((129, 0, 1662, 1080))
        );
    }

    #[test]
    fn matches_cropdetect_rounding() {
        // A 1512-wide picture centred in 1920 (204px bars).
        let w = 1920;
        let h = 8;
        let mut px = vec![0u8; w * h];
        for y in 0..h {
            for x in 204..204 + 1512 {
                px[y * w + x] = 255;
            }
        }
        assert_eq!(cropdetect(&px, w, h, w), (204, 0, 1512, 8));
    }
}
