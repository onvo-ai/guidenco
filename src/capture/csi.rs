//! HDMI-to-CSI adapter (Toshiba TC358743), read natively through V4L2.
//!
//! The bridge needs negotiating before it delivers frames: an EDID must be
//! advertised to the source, and DV timings latched from the live signal.
//! Both emit source-change events that abort the next frame's DMA, so they
//! are done once and redone only after a signal loss. Starting the stream also
//! emits one, so the first buffers are dropped.
//!
//! Frames arrive as raw UYVY and are encoded with libjpeg-turbo, at most
//! STREAM_FPS times a second.

use std::io;
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant};

use bytes::Bytes;
use serde_json::{json, Value};

use super::edid;
use super::jpeg::{trim_frame, Encoder, RawFormat};
use super::v4l2::{self, Device, MmapStream};
use super::{Backend, FrameStream, Opened};
use crate::config::Config;

pub const EDID_DESCRIPTION: &str = "built-in 1080p30";

/// The TC358743's subdevice node, found by its sysfs name.
pub fn find_subdev() -> Option<String> {
    v4l2::nodes("v4l-subdev")
        .into_iter()
        .find(|n| v4l2::sysfs_name(n).is_some_and(|name| name.to_lowercase().contains("tc358743")))
}

/// The unicam capture node the bridge feeds.
pub fn find_unicam_node() -> Option<String> {
    v4l2::nodes("video").into_iter().find(|n| {
        v4l2::sysfs_name(n).is_some_and(|name| {
            let name = name.to_lowercase();
            name.contains("unicam") && !name.contains("embedded")
        })
    })
}

/// The hardware operations, so the negotiation logic can be tested.
pub trait CsiHw: Send + Sync {
    fn load_driver(&self) -> bool;
    fn video_present(&self) -> bool;
    fn subdev(&self) -> Option<String>;
    fn set_edid(&self, subdev: &str, edid: &[u8]) -> io::Result<()>;
    fn query_dv_timings(&self) -> Option<(u32, u32)>;
    fn latch_dv_timings(&self) -> io::Result<(u32, u32)>;
    fn drain_events(&self, timeout: Duration);
    fn video_dev(&self) -> String;
}

pub struct RealHw {
    video_dev: String,
}

impl RealHw {
    fn open(&self) -> io::Result<Device> {
        Device::open(&self.video_dev)
    }
}

impl CsiHw for RealHw {
    fn load_driver(&self) -> bool {
        let _ = std::process::Command::new("modprobe")
            .arg("tc358743")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        for _ in 0..10 {
            if self.video_present() {
                return true;
            }
            sleep(Duration::from_millis(500));
        }
        tracing::warn!("[csi] device {} not found after modprobe", self.video_dev);
        false
    }
    fn video_present(&self) -> bool {
        std::path::Path::new(&self.video_dev).exists()
    }
    fn subdev(&self) -> Option<String> {
        find_subdev().or_else(|| {
            std::path::Path::new("/dev/v4l-subdev0")
                .exists()
                .then(|| "/dev/v4l-subdev0".into())
        })
    }
    fn set_edid(&self, subdev: &str, edid: &[u8]) -> io::Result<()> {
        Device::open(subdev)?.set_edid(edid)
    }
    fn query_dv_timings(&self) -> Option<(u32, u32)> {
        let t = self.open().ok()?.query_dv_timings()?;
        Some((t.width(), t.height()))
    }
    fn latch_dv_timings(&self) -> io::Result<(u32, u32)> {
        self.open()?.latch_dv_timings()
    }
    fn drain_events(&self, timeout: Duration) {
        if let Ok(d) = self.open() {
            if d.subscribe_source_change().is_ok() {
                let n = d.drain_events(timeout);
                if n > 0 {
                    tracing::debug!("[csi] drained {n} source-change event(s)");
                }
            }
        }
    }
    fn video_dev(&self) -> String {
        self.video_dev.clone()
    }
}

#[derive(Default)]
struct Link {
    initialized: bool,
    edid_set: bool,
}

pub struct CsiBackend {
    hw: Box<dyn CsiHw>,
    link: Mutex<Link>,
    edid: Vec<u8>,
    stream: (u32, u32),
    fps: u32,
    quality: i32,
    /// Seconds to let a source renegotiate after a fresh EDID (3s on hardware).
    settle: Duration,
}

impl CsiBackend {
    pub fn new(cfg: &Config) -> CsiBackend {
        let video_dev = if cfg.video_dev_set {
            cfg.video_dev.clone()
        } else {
            find_unicam_node().unwrap_or_else(|| cfg.video_dev.clone())
        };
        CsiBackend::with_hw(Box::new(RealHw { video_dev }), cfg)
    }

    pub fn with_hw(hw: Box<dyn CsiHw>, cfg: &Config) -> CsiBackend {
        CsiBackend {
            hw,
            link: Mutex::new(Link::default()),
            edid: edid::build("guidenco"),
            stream: (cfg.stream_w, cfg.stream_h),
            fps: cfg.stream_fps.max(1),
            quality: cfg.jpeg_quality,
            settle: Duration::from_secs(3),
        }
    }

    /// Tell the source what we accept so it enables its output. Idempotent;
    /// redone only after a signal loss, because each write costs a frame.
    pub fn advertise_edid(&self) -> bool {
        if self.link.lock().unwrap().edid_set {
            return true;
        }
        if !self.hw.load_driver() {
            return false;
        }
        let Some(subdev) = self.hw.subdev() else {
            tracing::warn!("[csi] TC358743 subdevice not found");
            return false;
        };
        if let Err(e) = self.hw.set_edid(&subdev, &self.edid) {
            tracing::warn!("[csi] could not set EDID on {subdev}: {e}");
            return false;
        }
        self.link.lock().unwrap().edid_set = true;
        tracing::info!("[csi] EDID advertised on {subdev} ({EDID_DESCRIPTION})");
        true
    }
}

struct CsiStream {
    stream: MmapStream,
    encoder: Option<Encoder>,
    stride: usize,
    skip: u32,
    interval: Duration,
    last: Option<Instant>,
}

impl FrameStream for CsiStream {
    fn next_frame(&mut self) -> io::Result<Option<Bytes>> {
        loop {
            let d = self.stream.dequeue(Duration::from_secs(2))?;
            let mut frame = None;
            if self.skip > 0 {
                // Starting the stream emitted a source-change event, which
                // aborted these buffers part-way through.
                self.skip -= 1;
            } else if d.flags & v4l2::BUF_FLAG_ERROR == 0
                && !self.last.is_some_and(|l| l.elapsed() < self.interval)
            {
                let data = self.stream.data(&d);
                frame = match &mut self.encoder {
                    Some(e) if data.len() >= e.frame_bytes() => match e.encode(data, self.stride) {
                        Ok(f) => Some(f),
                        Err(err) => {
                            tracing::debug!("[csi] encode failed: {err}");
                            None
                        }
                    },
                    Some(_) => None,
                    None => trim_frame(data).map(Bytes::copy_from_slice),
                };
            }
            self.stream.queue(d.index)?;
            if let Some(f) = frame {
                self.last = Some(Instant::now());
                return Ok(Some(f));
            }
        }
    }
}

impl Backend for CsiBackend {
    fn device(&self) -> String {
        self.hw.video_dev()
    }

    fn name(&self) -> &'static str {
        "CsiBackend"
    }

    fn ensure_link(&self) -> io::Result<bool> {
        Ok(self.advertise_edid())
    }

    fn link_state(&self) -> io::Result<Value> {
        let negotiated = self.link.lock().unwrap().edid_set;
        let video_dev = self.hw.video_dev();
        let (signal, detail) = if !self.hw.video_present() {
            (
                false,
                format!(
                    "{video_dev} is not present — check the CSI ribbon cable and the boot overlay"
                ),
            )
        } else if let Some((w, h)) = self.hw.query_dv_timings() {
            (true, format!("{w}x{h} from the source"))
        } else if !negotiated {
            (
                false,
                "no EDID advertised yet, so the source has not been told to send anything".into(),
            )
        } else {
            (false, "EDID is advertised but no signal is arriving — check the HDMI cable and that the source is awake".into())
        };
        Ok(
            json!({"negotiated": negotiated, "edid": EDID_DESCRIPTION, "signal": signal, "detail": detail}),
        )
    }

    fn prepare(&self) -> bool {
        if !self.hw.load_driver() {
            return false;
        }
        let initialized = self.link.lock().unwrap().initialized;
        if initialized {
            // Already negotiated: touching timings again would cost a frame.
            if self.hw.query_dv_timings().is_some() {
                self.hw.drain_events(Duration::from_secs(3));
                return true;
            }
            tracing::info!("[csi] signal lost — re-initialising adapter");
            *self.link.lock().unwrap() = Link::default();
        }
        let was_advertised = self.link.lock().unwrap().edid_set;
        self.advertise_edid();
        if !was_advertised {
            sleep(self.settle);
        }
        match self.hw.latch_dv_timings() {
            Ok((w, h)) => tracing::info!("[csi] latched DV timings {w}x{h}"),
            Err(_) => {
                tracing::debug!(
                    "[csi] no DV signal yet on {} — will retry",
                    self.hw.video_dev()
                );
                return false;
            }
        }
        sleep(self.settle.min(Duration::from_secs(2)));
        self.hw.drain_events(Duration::from_secs(3));
        self.link.lock().unwrap().initialized = true;
        tracing::info!("[csi] adapter initialised: {}", self.hw.video_dev());
        true
    }

    fn open(&self) -> io::Result<Opened> {
        let path = self.hw.video_dev();
        let dev = Device::open(&path)?;
        let fmt = dev.get_format()?;
        let (w, h) = (fmt.width, fmt.height);
        if w == 0 || h == 0 {
            return Err(io::Error::other("the adapter reports no frame size"));
        }
        let scaling = self.stream.0 > 0 && self.stream.1 > 0;
        let raw = match fmt.pixelformat {
            v4l2::PIX_UYVY => Some(RawFormat::Uyvy),
            v4l2::PIX_YUYV => Some(RawFormat::Yuyv),
            v4l2::PIX_NV12 => Some(RawFormat::Nv12),
            v4l2::PIX_YU12 => Some(RawFormat::Yu12),
            v4l2::PIX_RGB3 => Some(RawFormat::Rgb24),
            v4l2::PIX_BGR3 => Some(RawFormat::Bgr24),
            v4l2::PIX_MJPG | v4l2::PIX_JPEG => None,
            other => {
                return Err(io::Error::other(format!(
                    "unsupported pixel format {}",
                    v4l2::fourcc_str(other)
                )))
            }
        };
        let encoder = match raw {
            Some(r) => Some(Encoder::new(
                r,
                w,
                h,
                scaling.then_some(self.stream),
                self.quality,
            )?),
            None => None,
        };
        let out = encoder.as_ref().map_or((w, h), |e| e.output_size());
        tracing::info!(
            "[csi] device fmt={} {w}x{h}, encoding to JPEG {}x{} at up to {} fps",
            v4l2::fourcc_str(fmt.pixelformat),
            out.0,
            out.1,
            self.fps
        );
        let stride = fmt.bytesperline as usize;
        let stream = dev.into_stream(4)?;
        Ok(Opened {
            stream: Box::new(CsiStream {
                stream,
                encoder,
                stride,
                skip: 2,
                interval: Duration::from_secs_f64(1.0 / self.fps as f64),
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
    use std::sync::Arc;

    #[derive(Default)]
    struct FakeHw {
        edid_writes: Mutex<Vec<(String, Vec<u8>)>>,
        timings: Mutex<Option<(u32, u32)>>,
    }

    impl CsiHw for Arc<FakeHw> {
        fn load_driver(&self) -> bool {
            true
        }
        fn video_present(&self) -> bool {
            true
        }
        fn subdev(&self) -> Option<String> {
            Some("/dev/v4l-subdev0".into())
        }
        fn set_edid(&self, subdev: &str, edid: &[u8]) -> io::Result<()> {
            self.edid_writes
                .lock()
                .unwrap()
                .push((subdev.into(), edid.to_vec()));
            Ok(())
        }
        fn query_dv_timings(&self) -> Option<(u32, u32)> {
            *self.timings.lock().unwrap()
        }
        fn latch_dv_timings(&self) -> io::Result<(u32, u32)> {
            self.timings
                .lock()
                .unwrap()
                .ok_or_else(|| io::Error::other("no signal"))
        }
        fn drain_events(&self, _: Duration) {}
        fn video_dev(&self) -> String {
            "/dev/video0".into()
        }
    }

    fn backend() -> (CsiBackend, Arc<FakeHw>) {
        let hw = Arc::new(FakeHw::default());
        let mut b = CsiBackend::with_hw(Box::new(hw.clone()), &Config::default());
        b.settle = Duration::ZERO;
        (b, hw)
    }

    #[test]
    fn edid_is_advertised_once_without_capturing() {
        let (b, hw) = backend();
        assert!(b.ensure_link().unwrap());
        assert!(b.ensure_link().unwrap());
        let writes = hw.edid_writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, "/dev/v4l-subdev0");
        assert_eq!(writes[0].1, edid::build("guidenco"));
    }

    #[test]
    fn link_state_before_negotiation() {
        let (b, _) = backend();
        let s = b.link_state().unwrap();
        assert_eq!(s["negotiated"], false);
        assert_eq!(s["signal"], false);
        assert!(s["detail"].as_str().unwrap().contains("EDID"));
    }

    #[test]
    fn link_state_reports_the_size_once_a_signal_arrives() {
        let (b, hw) = backend();
        *hw.timings.lock().unwrap() = Some((1920, 1080));
        b.ensure_link().unwrap();
        let s = b.link_state().unwrap();
        assert_eq!(s["signal"], true);
        assert!(s["detail"].as_str().unwrap().contains("1920x1080"));
    }

    #[test]
    fn a_silent_source_is_told_apart_from_a_silent_us() {
        let (b, _) = backend();
        b.ensure_link().unwrap();
        let s = b.link_state().unwrap();
        assert_eq!(s["negotiated"], true);
        assert!(s["detail"]
            .as_str()
            .unwrap()
            .contains("no signal is arriving"));
    }

    #[test]
    fn prepare_latches_once_and_readvertises_after_a_loss() {
        let (b, hw) = backend();
        assert!(!b.prepare(), "no signal yet");
        *hw.timings.lock().unwrap() = Some((1920, 1080));
        assert!(b.prepare());
        assert!(b.prepare());
        assert_eq!(hw.edid_writes.lock().unwrap().len(), 1);
        *hw.timings.lock().unwrap() = None;
        assert!(!b.prepare());
        assert_eq!(
            hw.edid_writes.lock().unwrap().len(),
            2,
            "a lost signal re-advertises"
        );
    }
}
