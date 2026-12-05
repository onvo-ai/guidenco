//! USB UVC capture cards, read natively through V4L2.
//!
//! MJPEG is preferred: the card compresses on the wire and its frames are
//! served untouched, so an idle-to-busy Pi spends almost nothing on video.
//! Otherwise a raw format is encoded with libjpeg-turbo.
//!
//! Size is not "the largest mode offered": a card advertises what its chip can
//! do, not what is plugged in. Take the largest mode within CAPTURE_MAX_W/H,
//! preferring an exact match; CAPTURE_W/H pin a mode.

use std::io;
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::jpeg::{trim_frame, Encoder, RawFormat, Transcoder};
use super::v4l2::{self, Device, MmapStream};
use super::{Backend, FrameStream, Opened};
use crate::config::Config;

pub struct UsbBackend {
    video_dev: String,
    video_dev_set: bool,
    capture: (u32, u32),
    pinned: bool,
    max: (u32, u32),
    stream: (u32, u32),
    fps: u32,
    quality: i32,
}

/// The raw formats we can encode, in preference order.
fn raw_format(fourcc: u32) -> Option<RawFormat> {
    Some(match fourcc {
        v4l2::PIX_YUYV => RawFormat::Yuyv,
        v4l2::PIX_UYVY => RawFormat::Uyvy,
        v4l2::PIX_NV12 => RawFormat::Nv12,
        v4l2::PIX_YU12 => RawFormat::Yu12,
        v4l2::PIX_RGB3 => RawFormat::Rgb24,
        v4l2::PIX_BGR3 => RawFormat::Bgr24,
        _ => return None,
    })
}

/// Largest size within the ceiling, preferring an exact match; the smallest
/// when every mode exceeds it, since something beats nothing.
pub fn best_size(sizes: &[(u32, u32)], max: (u32, u32)) -> Option<(u32, u32)> {
    if sizes.is_empty() {
        return None;
    }
    if sizes.contains(&max) {
        return Some(max);
    }
    let area = |s: &&(u32, u32)| s.0 as u64 * s.1 as u64;
    if let Some(s) = sizes
        .iter()
        .filter(|s| s.0 <= max.0 && s.1 <= max.1)
        .max_by_key(area)
    {
        return Some(*s);
    }
    let smallest = *sizes.iter().min_by_key(area).unwrap();
    tracing::warn!(
        "[usb] every advertised mode exceeds {}x{}; using the smallest ({}x{})",
        max.0,
        max.1,
        smallest.0,
        smallest.1
    );
    Some(smallest)
}

/// The first UVC node that can capture video. UVC cards also expose a
/// metadata node, and a Pi has codec/ISP nodes, so /dev/video0 is a guess.
pub fn find_uvc_node() -> Option<String> {
    v4l2::nodes("video").into_iter().find(|node| {
        let base = node.trim_start_matches("/dev/");
        let driver = std::fs::read_link(format!("/sys/class/video4linux/{base}/device/driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
        driver.as_deref() == Some("uvcvideo")
            && Device::open(node)
                .and_then(|d| d.querycap())
                .is_ok_and(|c| c.caps() & v4l2::CAP_VIDEO_CAPTURE != 0)
    })
}

impl UsbBackend {
    pub fn new(cfg: &Config) -> UsbBackend {
        UsbBackend {
            video_dev: cfg.video_dev.clone(),
            video_dev_set: cfg.video_dev_set,
            capture: (cfg.capture_w, cfg.capture_h),
            pinned: cfg.capture_size_pinned,
            max: (cfg.capture_max_w, cfg.capture_max_h),
            stream: (cfg.stream_w, cfg.stream_h),
            fps: cfg.stream_fps.max(1),
            quality: cfg.jpeg_quality,
        }
    }

    fn device_path(&self) -> String {
        if self.video_dev_set {
            return self.video_dev.clone();
        }
        find_uvc_node().unwrap_or_else(|| self.video_dev.clone())
    }
}

enum Mode {
    Passthrough,
    Transcode(Transcoder),
    Encode(Encoder),
}

struct UsbStream {
    stream: MmapStream,
    mode: Mode,
    stride: usize,
    interval: Duration,
    last: Option<Instant>,
}

impl FrameStream for UsbStream {
    fn next_frame(&mut self) -> io::Result<Option<Bytes>> {
        loop {
            let d = self.stream.dequeue(Duration::from_secs(2))?;
            let result = (|| -> io::Result<Option<Bytes>> {
                if d.flags & v4l2::BUF_FLAG_ERROR != 0 {
                    return Ok(None);
                }
                // Encoding is the expensive path: never do it faster than STREAM_FPS.
                let encoding = !matches!(self.mode, Mode::Passthrough);
                if encoding && self.last.is_some_and(|l| l.elapsed() < self.interval) {
                    return Ok(None);
                }
                let data = self.stream.data(&d);
                match &mut self.mode {
                    Mode::Passthrough => Ok(trim_frame(data).map(Bytes::copy_from_slice)),
                    Mode::Transcode(t) => match trim_frame(data) {
                        Some(j) => t.transcode(j).map(Some),
                        None => Ok(None),
                    },
                    Mode::Encode(e) => {
                        if data.len() < e.frame_bytes() {
                            return Ok(None);
                        }
                        e.encode(data, self.stride).map(Some)
                    }
                }
            })();
            self.stream.queue(d.index)?;
            match result {
                Ok(Some(frame)) => {
                    self.last = Some(Instant::now());
                    return Ok(Some(frame));
                }
                Ok(None) => continue,
                Err(e) => tracing::debug!("[usb] dropped a frame: {e}"),
            }
        }
    }
}

impl Backend for UsbBackend {
    fn device(&self) -> String {
        self.device_path()
    }

    fn name(&self) -> &'static str {
        "UsbBackend"
    }

    fn open(&self) -> io::Result<Opened> {
        let path = self.device_path();
        let dev =
            Device::open(&path).map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))?;
        let formats = dev.formats();
        let pick_size = |fourcc: u32| -> (u32, u32) {
            if self.pinned {
                return self.capture;
            }
            best_size(&dev.frame_sizes(fourcc), self.max)
                .or_else(|| {
                    dev.get_format()
                        .ok()
                        .map(|f| (f.width, f.height))
                        .filter(|s| s.0 > 0)
                })
                .unwrap_or(self.capture)
        };
        let (fourcc, size) = if let Some(&f) = formats
            .iter()
            .find(|&&f| f == v4l2::PIX_MJPG || f == v4l2::PIX_JPEG)
        {
            (f, pick_size(f))
        } else if let Some(&f) = formats.iter().find(|&&f| raw_format(f).is_some()) {
            (f, pick_size(f))
        } else {
            tracing::warn!(
                "[usb] could not probe formats; defaulting to MJPEG {}x{}",
                self.capture.0,
                self.capture.1
            );
            (v4l2::PIX_MJPG, self.capture)
        };
        let fmt = dev.set_format(size.0, size.1, fourcc)?;
        let _ = dev.set_fps(self.fps);
        let (w, h) = (fmt.width, fmt.height);
        let scaling = self.stream.0 > 0 && self.stream.1 > 0;
        let out = if scaling { self.stream } else { (w, h) };
        let jpeg_in = fmt.pixelformat == v4l2::PIX_MJPG || fmt.pixelformat == v4l2::PIX_JPEG;
        let interval = Duration::from_secs_f64(1.0 / self.fps as f64);
        let (mode, out) = if jpeg_in && !scaling {
            tracing::info!("[usb] MJPEG passthrough {w}x{h} (no re-encode)");
            (Mode::Passthrough, (w, h))
        } else if jpeg_in {
            tracing::info!(
                "[usb] decoding MJPEG {w}x{h} and re-encoding to {}x{}",
                out.0,
                out.1
            );
            (Mode::Transcode(Transcoder::new(out, self.quality)?), out)
        } else {
            let raw = raw_format(fmt.pixelformat).ok_or_else(|| {
                io::Error::other(format!(
                    "unsupported pixel format {}",
                    v4l2::fourcc_str(fmt.pixelformat)
                ))
            })?;
            let enc = Encoder::new(raw, w, h, scaling.then_some(out), self.quality)?;
            let out = enc.output_size();
            tracing::info!(
                "[usb] no MJPEG; encoding raw {} {w}x{h} to JPEG {}x{}",
                v4l2::fourcc_str(fmt.pixelformat),
                out.0,
                out.1
            );
            (Mode::Encode(enc), out)
        };
        let stride = fmt.bytesperline as usize;
        let stream = dev.into_stream(4)?;
        Ok(Opened {
            stream: Box::new(UsbStream {
                stream,
                mode,
                stride,
                interval,
                last: None,
            }),
            width: out.0,
            height: out.1,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_choice() {
        let max = (1920, 1080);
        assert_eq!(best_size(&[], max), None);
        assert_eq!(
            best_size(&[(2560, 1600), (1920, 1080), (1280, 720)], max),
            Some((1920, 1080))
        );
        assert_eq!(
            best_size(&[(2560, 1600), (1600, 1200), (1280, 720)], max),
            Some((1280, 720))
        );
        assert_eq!(
            best_size(&[(2560, 1600), (3840, 2160)], max),
            Some((2560, 1600))
        );
        assert_eq!(
            best_size(&[(640, 480), (1280, 1024)], max),
            Some((1280, 1024))
        );
    }
}
