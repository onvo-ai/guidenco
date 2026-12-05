//! The most recent JPEG frame: a latest-value box that sync and async
//! consumers can wait on.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::watch;

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub width: u32,
    pub height: u32,
    /// The part of the frame that is really the screen, as (x, y, w, h).
    pub active: (u32, u32, u32, u32),
    pub frame: Option<Bytes>,
    /// Incremented for every frame, so consumers can tell "newer" cheaply.
    pub sequence: u64,
}

pub struct Framebuffer {
    state: Mutex<Snapshot>,
    cond: Condvar,
    /// Bumped on every change, for async waiters.
    changed: watch::Sender<u64>,
}

impl Default for Framebuffer {
    fn default() -> Self {
        Framebuffer::new(0, 0)
    }
}

impl Framebuffer {
    pub fn new(width: u32, height: u32) -> Framebuffer {
        Framebuffer {
            state: Mutex::new(Snapshot {
                width,
                height,
                active: (0, 0, width, height),
                ..Default::default()
            }),
            cond: Condvar::new(),
            changed: watch::channel(0).0,
        }
    }

    fn notify(&self) {
        self.cond.notify_all();
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn snapshot(&self) -> Snapshot {
        self.state.lock().unwrap().clone()
    }

    pub fn sequence(&self) -> u64 {
        self.state.lock().unwrap().sequence
    }

    pub fn size(&self) -> (u32, u32) {
        let s = self.state.lock().unwrap();
        (s.width, s.height)
    }

    #[cfg(test)]
    pub fn active(&self) -> (u32, u32, u32, u32) {
        self.state.lock().unwrap().active
    }

    pub fn ready(&self) -> bool {
        self.state.lock().unwrap().frame.is_some()
    }

    /// A new geometry invalidates the frame and any detected screen area.
    pub fn resize(&self, width: u32, height: u32) {
        let mut s = self.state.lock().unwrap();
        if (width, height) == (s.width, s.height) {
            return;
        }
        s.width = width;
        s.height = height;
        s.active = (0, 0, width, height);
        s.frame = None;
        drop(s);
        self.notify();
    }

    pub fn set_active(&self, area: (u32, u32, u32, u32)) {
        self.state.lock().unwrap().active = area;
    }

    pub fn update(&self, frame: Bytes) {
        let mut s = self.state.lock().unwrap();
        s.frame = Some(frame);
        s.sequence += 1;
        drop(s);
        self.notify();
    }

    /// The current frame, waiting up to `timeout` for the first one.
    pub fn latest(&self, timeout: Duration) -> (Option<Bytes>, u64) {
        let deadline = Instant::now() + timeout;
        let mut s = self.state.lock().unwrap();
        while s.frame.is_none() {
            let now = Instant::now();
            if now >= deadline {
                return (None, s.sequence);
            }
            s = self.cond.wait_timeout(s, deadline - now).unwrap().0;
        }
        (s.frame.clone(), s.sequence)
    }

    /// Block until a frame newer than `sequence` arrives. Waits in a loop:
    /// resize() wakes every waiter before any frame exists.
    pub fn next_after(&self, sequence: u64, timeout: Duration) -> (Option<Bytes>, u64) {
        let deadline = Instant::now() + timeout;
        let mut s = self.state.lock().unwrap();
        while s.sequence <= sequence {
            let now = Instant::now();
            if now >= deadline {
                return (None, sequence);
            }
            s = self.cond.wait_timeout(s, deadline - now).unwrap().0;
        }
        (s.frame.clone(), s.sequence)
    }

    /// Async version of [`next_after`](Self::next_after).
    pub async fn next_after_async(&self, sequence: u64, timeout: Duration) -> (Option<Bytes>, u64) {
        let mut rx = self.changed.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                let s = self.state.lock().unwrap();
                if s.sequence > sequence {
                    return (s.frame.clone(), s.sequence);
                }
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => continue,
                _ => return (None, sequence),
            }
        }
    }

    /// Async version of [`latest`](Self::latest).
    pub async fn latest_async(&self, timeout: Duration) -> (Option<Bytes>, u64) {
        let mut rx = self.changed.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            {
                let s = self.state.lock().unwrap();
                if s.frame.is_some() {
                    return (s.frame.clone(), s.sequence);
                }
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => continue,
                _ => {
                    let s = self.state.lock().unwrap();
                    return (s.frame.clone(), s.sequence);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn waits_for_a_newer_frame_across_a_resize() {
        let fb = Arc::new(Framebuffer::new(0, 0));
        let f2 = fb.clone();
        let t = std::thread::spawn(move || f2.next_after(0, Duration::from_secs(2)));
        std::thread::sleep(Duration::from_millis(50));
        fb.resize(10, 10);
        std::thread::sleep(Duration::from_millis(50));
        fb.update(Bytes::from_static(b"x"));
        assert_eq!(t.join().unwrap(), (Some(Bytes::from_static(b"x")), 1));
        assert_eq!(fb.next_after(1, Duration::from_millis(20)), (None, 1));
    }

    #[test]
    fn resizing_resets_the_active_area_only_on_change() {
        let fb = Framebuffer::new(10, 10);
        fb.set_active((1, 0, 8, 10));
        fb.resize(10, 10);
        assert_eq!(fb.active(), (1, 0, 8, 10));
        fb.resize(20, 10);
        assert_eq!(fb.active(), (0, 0, 20, 10));
    }

    #[tokio::test]
    async fn async_waiters_see_updates() {
        let fb = Arc::new(Framebuffer::new(1, 1));
        let f2 = fb.clone();
        let t = tokio::spawn(async move { f2.next_after_async(0, Duration::from_secs(2)).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        fb.update(Bytes::from_static(b"y"));
        assert_eq!(t.await.unwrap().1, 1);
        assert_eq!(fb.latest_async(Duration::from_millis(10)).await.1, 1);
    }
}
