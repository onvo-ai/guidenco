//! A capture source that replays a recorded MJPEG fixture, for development
//! and tests without hardware.

use std::io;
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::jpeg::{jpeg_size, split_all};
use super::{Backend, FrameStream, Opened};

pub const FIXTURE: &[u8] = include_bytes!("../../assets/testpattern.mjpeg");

pub struct TestBackend {
    frames: Vec<Bytes>,
    width: u32,
    height: u32,
    fps: u32,
}

impl TestBackend {
    /// Width and height default to the fixture's own, so /health never
    /// advertises a size the frames contradict.
    pub fn new(width: u32, height: u32, fps: u32) -> TestBackend {
        let frames = split_all(FIXTURE);
        let native = frames
            .first()
            .and_then(|f| jpeg_size(f))
            .unwrap_or((1920, 1080));
        TestBackend {
            frames,
            width: if width > 0 { width } else { native.0 },
            height: if height > 0 { height } else { native.1 },
            fps: fps.max(1),
        }
    }
}

struct Replay {
    frames: Vec<Bytes>,
    index: usize,
    interval: Duration,
    next: Instant,
}

impl FrameStream for Replay {
    fn next_frame(&mut self) -> io::Result<Option<Bytes>> {
        let now = Instant::now();
        if self.next > now {
            std::thread::sleep(self.next - now);
        }
        self.next = Instant::now() + self.interval;
        let f = self.frames[self.index % self.frames.len()].clone();
        self.index += 1;
        Ok(Some(f))
    }
}

impl Backend for TestBackend {
    fn device(&self) -> String {
        "synthetic test pattern".into()
    }

    fn name(&self) -> &'static str {
        "TestBackend"
    }

    fn open(&self) -> io::Result<Opened> {
        if self.frames.is_empty() {
            return Err(io::Error::other("the test fixture holds no frames"));
        }
        Ok(Opened {
            stream: Box::new(Replay {
                frames: self.frames.clone(),
                index: 0,
                interval: Duration::from_secs_f64(1.0 / self.fps as f64),
                next: Instant::now(),
            }),
            width: self.width,
            height: self.height,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn produces_whole_jpeg_frames_at_the_requested_size() {
        let b = TestBackend::new(64, 64, 30);
        let mut o = b.open().unwrap();
        assert_eq!((o.width, o.height), (64, 64));
        for _ in 0..3 {
            let f = o.stream.next_frame().unwrap().unwrap();
            assert_eq!(&f[..2], &[0xFF, 0xD8]);
            assert_eq!(&f[f.len() - 2..], &[0xFF, 0xD9]);
        }
    }
}
