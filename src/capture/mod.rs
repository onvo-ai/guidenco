//! On-demand HDMI capture.
//!
//! The pipeline runs only while something is reading from it: ask for a frame
//! and it starts, stays warm briefly in case more requests follow, and stops
//! when nobody is asking. A frame returned by [`CaptureManager::frame`] is
//! always one captured after the request.

pub mod csi;
pub mod edid;
pub mod framebuffer;
pub mod jpeg;
pub mod letterbox;
pub mod test_source;
pub mod usb;
pub mod v4l2;

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use serde_json::{json, Value};

pub use framebuffer::Framebuffer;

use crate::config::Config;

const BACKOFF: Duration = Duration::from_secs(2);
/// How often to re-check for letterbox bars, which appear when the source
/// changes display arrangement without changing resolution.
const LETTERBOX_RECHECK: Duration = Duration::from_secs(60);
const REAP_INTERVAL: Duration = Duration::from_secs(1);

/// A stream of complete JPEG frames.
pub trait FrameStream: Send {
    /// The next frame; Ok(None) at end of stream. May return
    /// `ErrorKind::TimedOut` so the caller can check whether to stop.
    fn next_frame(&mut self) -> io::Result<Option<Bytes>>;
}

pub struct Opened {
    pub stream: Box<dyn FrameStream>,
    pub width: u32,
    pub height: u32,
}

pub trait Backend: Send + Sync {
    fn name(&self) -> &'static str;
    /// The device node in use, for /health.
    fn device(&self) -> String {
        String::new()
    }
    /// Per-restart readiness check; false backs off and retries.
    fn prepare(&self) -> bool {
        true
    }
    /// Make the input ready to receive a signal without starting capture.
    fn ensure_link(&self) -> io::Result<bool> {
        Ok(true)
    }
    /// What the input can see, for diagnostics.
    fn link_state(&self) -> io::Result<Value> {
        Ok(json!({"negotiated": null, "signal": null,
                  "detail": "this backend does not negotiate with the source"}))
    }
    fn open(&self) -> io::Result<Opened>;
}

/// A resettable flag that can be waited on, like Python's threading.Event.
#[derive(Default)]
pub struct Event {
    flag: Mutex<bool>,
    cond: Condvar,
}

impl Event {
    pub fn set(&self) {
        *self.flag.lock().unwrap() = true;
        self.cond.notify_all();
    }
    pub fn clear(&self) {
        *self.flag.lock().unwrap() = false;
    }
    pub fn is_set(&self) -> bool {
        *self.flag.lock().unwrap()
    }
    /// Wait until set or the timeout passes; returns whether it is set.
    pub fn wait(&self, timeout: Duration) -> bool {
        let guard = self.flag.lock().unwrap();
        let (guard, _) = self
            .cond
            .wait_timeout_while(guard, timeout, |set| !*set)
            .unwrap();
        *guard
    }
}

/// Pick the capture source. "auto" looks for a TC358743 bridge (CSI) first,
/// then a UVC capture card, so one image works with either.
pub fn make_backend(cfg: &Config) -> Arc<dyn Backend> {
    let kind = match cfg.capture_type.as_str() {
        "auto" => {
            if csi::find_subdev().is_some() {
                "csi"
            } else {
                "usb"
            }
        }
        other => other,
    };
    match kind {
        "csi" => Arc::new(csi::CsiBackend::new(cfg)),
        "test" => Arc::new(test_source::TestBackend::new(0, 0, cfg.stream_fps)),
        _ => Arc::new(usb::UsbBackend::new(cfg)),
    }
}

struct State {
    running: bool,
    holders: u32,
    reaper: bool,
}

struct Inner {
    framebuffer: Framebuffer,
    backend: Arc<dyn Backend>,
    state: Mutex<State>,
    run_stop: Event,
    shutdown: Event,
    /// Milliseconds since `epoch` when the pipeline was last asked for.
    last_used: AtomicU64,
    epoch: Instant,
    detecting: AtomicBool,
    checked_at: Mutex<Option<Instant>>,
    idle_timeout: Duration,
    warmup: Duration,
}

#[derive(Clone)]
pub struct CaptureManager(Arc<Inner>);

/// Keeps the pipeline running while alive (used by streaming).
pub struct Hold(CaptureManager);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0 .0.state.lock().unwrap().holders -= 1;
        self.0.touch();
    }
}

impl CaptureManager {
    pub fn new(
        backend: Arc<dyn Backend>,
        idle_timeout: Duration,
        warmup: Duration,
    ) -> CaptureManager {
        CaptureManager(Arc::new(Inner {
            framebuffer: Framebuffer::default(),
            backend,
            state: Mutex::new(State {
                running: false,
                holders: 0,
                reaper: false,
            }),
            run_stop: Event::default(),
            shutdown: Event::default(),
            last_used: AtomicU64::new(0),
            epoch: Instant::now(),
            detecting: AtomicBool::new(false),
            checked_at: Mutex::new(None),
            idle_timeout,
            warmup,
        }))
    }

    pub fn from_config(cfg: &Config) -> CaptureManager {
        CaptureManager::new(
            make_backend(cfg),
            Duration::from_secs(cfg.capture_idle_timeout_s),
            Duration::from_secs(cfg.capture_warmup_s),
        )
    }

    pub fn framebuffer(&self) -> &Framebuffer {
        &self.0.framebuffer
    }

    pub fn backend_name(&self) -> &'static str {
        self.0.backend.name()
    }

    pub fn device(&self) -> String {
        self.0.backend.device()
    }

    /// Begin reaping idle pipelines. Does not itself start capturing.
    pub fn start(&self) {
        let mut st = self.0.state.lock().unwrap();
        if st.reaper {
            return;
        }
        st.reaper = true;
        self.0.shutdown.clear();
        let me = self.clone();
        std::thread::Builder::new()
            .name("capture-reaper".into())
            .spawn(move || me.reap_loop())
            .unwrap();
    }

    pub fn stop(&self) {
        self.0.shutdown.set();
        self.0.run_stop.set();
    }

    pub fn capturing(&self) -> bool {
        self.0.state.lock().unwrap().running
    }

    fn touch(&self) {
        self.0
            .last_used
            .store(self.0.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn idle_for(&self) -> Duration {
        let now = self.0.epoch.elapsed().as_millis() as u64;
        Duration::from_millis(now.saturating_sub(self.0.last_used.load(Ordering::Relaxed)))
    }

    /// A frame captured after this call was made. Blocking.
    pub fn frame(&self, timeout: Option<Duration>) -> Option<Bytes> {
        self.touch();
        // Baseline before starting, so a frame arriving during start-up counts.
        let baseline = self.0.framebuffer.sequence();
        self.ensure_running();
        let (frame, _) = self
            .0
            .framebuffer
            .next_after(baseline, timeout.unwrap_or(self.0.warmup));
        self.touch();
        frame
    }

    /// Async version of [`frame`](Self::frame).
    pub async fn frame_async(&self, timeout: Option<Duration>) -> Option<Bytes> {
        self.touch();
        let baseline = self.0.framebuffer.sequence();
        self.ensure_running();
        let (frame, _) = self
            .0
            .framebuffer
            .next_after_async(baseline, timeout.unwrap_or(self.0.warmup))
            .await;
        self.touch();
        frame
    }

    pub fn hold(&self) -> Hold {
        self.0.state.lock().unwrap().holders += 1;
        self.touch();
        self.ensure_running();
        Hold(self.clone())
    }

    pub fn ensure_link(&self) -> bool {
        match self.0.backend.ensure_link() {
            Ok(ok) => ok,
            Err(e) => {
                tracing::error!("[capture] link setup failed: {e}");
                false
            }
        }
    }

    pub fn link_state(&self) -> Value {
        match self.0.backend.link_state() {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("[capture] link state unavailable: {e}");
                json!({"negotiated": null, "signal": null, "detail": "could not read the capture link state"})
            }
        }
    }

    fn ensure_running(&self) {
        let mut st = self.0.state.lock().unwrap();
        // Clearing the stop flag also revives a run that is winding down.
        self.0.run_stop.clear();
        if st.running {
            return;
        }
        st.running = true;
        let me = self.clone();
        std::thread::Builder::new()
            .name("capture".into())
            .spawn(move || me.run_loop())
            .unwrap();
    }

    fn reap_loop(&self) {
        while !self.0.shutdown.wait(REAP_INTERVAL) {
            let st = self.0.state.lock().unwrap();
            let idle = st.holders == 0 && st.running;
            let elapsed = self.idle_for();
            if idle && elapsed >= self.0.idle_timeout {
                tracing::info!(
                    "[capture] idle for {:.0}s — stopping the pipeline",
                    elapsed.as_secs_f64()
                );
                self.0.run_stop.set();
            }
        }
        self.0.state.lock().unwrap().reaper = false;
    }

    fn check_letterbox(&self, frame: Bytes, width: u32, height: u32) {
        if self.0.detecting.swap(true, Ordering::AcqRel) {
            return;
        }
        // Stamped on the attempt, so a failing detection is not retried per frame.
        *self.0.checked_at.lock().unwrap() = Some(Instant::now());
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("letterbox".into())
            .spawn(move || {
                // None means "could not tell": keep the area already in use.
                if let Some(area) = letterbox::detect(&frame, width, height) {
                    me.0.framebuffer.set_active(area);
                }
                me.0.detecting.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            self.0.detecting.store(false, Ordering::Release);
        }
    }

    fn stopping(&self) -> bool {
        self.0.run_stop.is_set() || self.0.shutdown.is_set()
    }

    fn run_loop(&self) {
        let backend = &self.0.backend;
        tracing::info!("[capture] starting ({})", backend.name());
        let started = Instant::now();
        loop {
            while !self.stopping() {
                if !backend.prepare() {
                    if self.0.run_stop.wait(BACKOFF + Duration::from_secs(1)) {
                        break;
                    }
                    continue;
                }
                match backend.open() {
                    Ok(Opened {
                        mut stream,
                        width,
                        height,
                    }) => {
                        tracing::info!(
                            "[capture] streaming {width}x{height} after {:.1}s",
                            started.elapsed().as_secs_f64()
                        );
                        self.0.framebuffer.resize(width, height);
                        while !self.stopping() {
                            match stream.next_frame() {
                                Ok(Some(frame)) => {
                                    self.0.framebuffer.update(frame.clone());
                                    let due = self
                                        .0
                                        .checked_at
                                        .lock()
                                        .unwrap()
                                        .map_or(true, |t| t.elapsed() >= LETTERBOX_RECHECK);
                                    if due {
                                        self.check_letterbox(frame, width, height);
                                    }
                                }
                                Ok(None) => break,
                                Err(e) if e.kind() == io::ErrorKind::TimedOut => continue,
                                Err(e) => {
                                    tracing::error!("[capture] loop error: {e}");
                                    break;
                                }
                            }
                        }
                    }
                    Err(e) => tracing::error!("[capture] loop error: {e}"),
                }
                if self.stopping() {
                    break;
                }
                // The stream ended on its own: unplugged, resolution change.
                if self.0.run_stop.wait(BACKOFF) {
                    break;
                }
            }
            let mut st = self.0.state.lock().unwrap();
            // A request may have revived us while we were winding down.
            if !self.stopping() {
                continue;
            }
            st.running = false;
            tracing::info!("[capture] stopped");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Records how often it is opened and emits numbered frames after a delay.
    struct Scripted {
        opens: AtomicUsize,
        startup: Duration,
        interval: Duration,
    }

    struct ScriptedStream {
        n: u32,
        first: bool,
        startup: Duration,
        interval: Duration,
    }

    impl FrameStream for ScriptedStream {
        fn next_frame(&mut self) -> io::Result<Option<Bytes>> {
            std::thread::sleep(if self.first {
                self.startup
            } else {
                self.interval
            });
            self.first = false;
            let mut f = vec![0xFF, 0xD8];
            for _ in 0..60 {
                f.extend(format!("{:06}", self.n).bytes());
            }
            f.extend([0xFF, 0xD9]);
            self.n += 1;
            Ok(Some(Bytes::from(f)))
        }
    }

    impl Backend for Scripted {
        fn name(&self) -> &'static str {
            "scripted"
        }
        fn open(&self) -> io::Result<Opened> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            Ok(Opened {
                stream: Box::new(ScriptedStream {
                    n: 0,
                    first: true,
                    startup: self.startup,
                    interval: self.interval,
                }),
                width: 320,
                height: 240,
            })
        }
    }

    fn setup() -> (CaptureManager, Arc<Scripted>) {
        let b = Arc::new(Scripted {
            opens: AtomicUsize::new(0),
            startup: Duration::from_millis(50),
            interval: Duration::from_millis(50),
        });
        let m = CaptureManager::new(b.clone(), Duration::from_secs(1), Duration::from_secs(20));
        m.start();
        (m, b)
    }

    fn wait_idle(m: &CaptureManager) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while m.capturing() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    #[test]
    fn starting_the_manager_does_not_start_capturing() {
        let (m, b) = setup();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!m.capturing());
        assert_eq!(b.opens.load(Ordering::SeqCst), 0);
        m.stop();
    }

    #[test]
    fn asking_for_a_frame_starts_the_pipeline_and_returns_a_newer_frame() {
        let (m, b) = setup();
        assert!(m.frame(Some(Duration::from_secs(5))).is_some());
        assert!(m.capturing());
        let before = m.framebuffer().sequence();
        assert!(m.frame(Some(Duration::from_secs(5))).is_some());
        assert!(m.framebuffer().sequence() > before);
        for _ in 0..3 {
            assert!(m.frame(Some(Duration::from_secs(5))).is_some());
        }
        assert_eq!(
            b.opens.load(Ordering::SeqCst),
            1,
            "a warm pipeline is reused"
        );
        m.stop();
    }

    #[test]
    fn it_shuts_down_once_idle_keeps_geometry_and_restarts() {
        let (m, b) = setup();
        m.frame(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(m.framebuffer().size(), (320, 240));
        wait_idle(&m);
        assert!(!m.capturing());
        assert_eq!(m.framebuffer().size(), (320, 240));
        assert!(m.frame(Some(Duration::from_secs(10))).is_some());
        assert_eq!(b.opens.load(Ordering::SeqCst), 2);
        m.stop();
    }

    #[test]
    fn a_hold_keeps_it_running_past_the_idle_window() {
        let (m, _) = setup();
        {
            let _h = m.hold();
            std::thread::sleep(Duration::from_millis(2500));
            assert!(m.capturing());
        }
        wait_idle(&m);
        assert!(!m.capturing());
        m.stop();
    }

    #[test]
    fn concurrent_requests_start_only_one_pipeline() {
        let (m, b) = setup();
        let threads: Vec<_> = (0..5)
            .map(|_| {
                let m = m.clone();
                std::thread::spawn(move || m.frame(Some(Duration::from_secs(10))))
            })
            .collect();
        assert!(threads.into_iter().all(|t| t.join().unwrap().is_some()));
        assert_eq!(b.opens.load(Ordering::SeqCst), 1);
        m.stop();
    }

    struct LinkBackend(AtomicUsize);
    impl Backend for LinkBackend {
        fn name(&self) -> &'static str {
            "link"
        }
        fn ensure_link(&self) -> io::Result<bool> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }
        fn link_state(&self) -> io::Result<Value> {
            Ok(
                json!({"negotiated": self.0.load(Ordering::SeqCst) > 0, "signal": false, "detail": "test backend"}),
            )
        }
        fn open(&self) -> io::Result<Opened> {
            Err(io::Error::other("no"))
        }
    }

    struct Exploding;
    impl Backend for Exploding {
        fn name(&self) -> &'static str {
            "exploding"
        }
        fn ensure_link(&self) -> io::Result<bool> {
            Err(io::Error::other("no adapter"))
        }
        fn link_state(&self) -> io::Result<Value> {
            Err(io::Error::other("no adapter"))
        }
        fn open(&self) -> io::Result<Opened> {
            Err(io::Error::other("no adapter"))
        }
    }

    #[test]
    fn the_link_is_readied_without_starting_capture() {
        let b = Arc::new(LinkBackend(AtomicUsize::new(0)));
        let m = CaptureManager::new(b.clone(), Duration::from_secs(1), Duration::from_secs(1));
        assert!(m.ensure_link());
        assert_eq!(b.0.load(Ordering::SeqCst), 1);
        assert_eq!(m.link_state()["negotiated"], true);
        assert!(!m.capturing());
    }

    #[test]
    fn a_broken_backend_does_not_take_the_service_down() {
        let m = CaptureManager::new(
            Arc::new(Exploding),
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        assert!(!m.ensure_link());
        assert!(m.link_state()["negotiated"].is_null());
    }

    #[test]
    fn the_default_backend_does_not_negotiate() {
        let b = Scripted {
            opens: AtomicUsize::new(0),
            startup: Duration::ZERO,
            interval: Duration::ZERO,
        };
        assert!(b.link_state().unwrap()["negotiated"].is_null());
        assert!(b.ensure_link().unwrap());
    }
}
