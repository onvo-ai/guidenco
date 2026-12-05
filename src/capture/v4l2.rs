//! The slice of the V4L2 API this service needs, as raw ioctls.
//!
//! Struct layouts and request numbers are for 64-bit Linux and were checked
//! against linux/videodev2.h on aarch64; the size assertions in the tests
//! keep them honest.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

pub const BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub const MEMORY_MMAP: u32 = 1;
pub const FIELD_NONE: u32 = 1;
pub const FRMSIZE_TYPE_DISCRETE: u32 = 1;
pub const BUF_FLAG_ERROR: u32 = 0x40;
pub const EVENT_SOURCE_CHANGE: u32 = 5;
pub const CAP_VIDEO_CAPTURE: u32 = 0x1;
pub const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
pub const CAP_TIMEPERFRAME: u32 = 0x1000;

pub const VIDIOC_QUERYCAP: u64 = 0x8068_5600;
pub const VIDIOC_ENUM_FMT: u64 = 0xc040_5602;
pub const VIDIOC_G_FMT: u64 = 0xc0d0_5604;
pub const VIDIOC_S_FMT: u64 = 0xc0d0_5605;
pub const VIDIOC_REQBUFS: u64 = 0xc014_5608;
pub const VIDIOC_QUERYBUF: u64 = 0xc058_5609;
pub const VIDIOC_QBUF: u64 = 0xc058_560f;
pub const VIDIOC_DQBUF: u64 = 0xc058_5611;
pub const VIDIOC_STREAMON: u64 = 0x4004_5612;
pub const VIDIOC_STREAMOFF: u64 = 0x4004_5613;
pub const VIDIOC_G_PARM: u64 = 0xc0cc_5615;
pub const VIDIOC_S_PARM: u64 = 0xc0cc_5616;
pub const VIDIOC_ENUM_FRAMESIZES: u64 = 0xc02c_564a;
pub const VIDIOC_SUBSCRIBE_EVENT: u64 = 0x4020_565a;
pub const VIDIOC_DQEVENT: u64 = 0x8088_5659;
pub const VIDIOC_QUERY_DV_TIMINGS: u64 = 0x8084_5663;
pub const VIDIOC_S_DV_TIMINGS: u64 = 0xc084_5657;
pub const VIDIOC_S_EDID: u64 = 0xc028_5629;

pub const fn fourcc(s: &[u8; 4]) -> u32 {
    (s[0] as u32) | (s[1] as u32) << 8 | (s[2] as u32) << 16 | (s[3] as u32) << 24
}

pub fn fourcc_str(f: u32) -> String {
    f.to_le_bytes()
        .iter()
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '?'
            }
        })
        .collect()
}

pub const PIX_MJPG: u32 = fourcc(b"MJPG");
pub const PIX_JPEG: u32 = fourcc(b"JPEG");
pub const PIX_UYVY: u32 = fourcc(b"UYVY");
pub const PIX_YUYV: u32 = fourcc(b"YUYV");
pub const PIX_NV12: u32 = fourcc(b"NV12");
pub const PIX_YU12: u32 = fourcc(b"YU12");
pub const PIX_RGB3: u32 = fourcc(b"RGB3");
pub const PIX_BGR3: u32 = fourcc(b"BGR3");

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Capability {
    pub driver: [u8; 16],
    pub card: [u8; 32],
    pub bus_info: [u8; 32],
    pub version: u32,
    pub capabilities: u32,
    pub device_caps: u32,
    pub reserved: [u32; 3],
}

impl Capability {
    /// The capabilities of this node specifically, not the whole device.
    pub fn caps(&self) -> u32 {
        if self.capabilities & CAP_DEVICE_CAPS != 0 {
            self.device_caps
        } else {
            self.capabilities
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FmtDesc {
    pub index: u32,
    pub type_: u32,
    pub flags: u32,
    pub description: [u8; 32],
    pub pixelformat: u32,
    pub mbus_code: u32,
    pub reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PixFormat {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub bytesperline: u32,
    pub sizeimage: u32,
    pub colorspace: u32,
    pub priv_: u32,
    pub flags: u32,
    pub ycbcr_enc: u32,
    pub quantization: u32,
    pub xfer_func: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Format {
    pub type_: u32,
    // The union holds pointers in some members, so it is 8-aligned.
    pub fmt: [u64; 25],
}

impl Format {
    pub fn pix(&self) -> PixFormat {
        unsafe { std::ptr::read_unaligned(self.fmt.as_ptr() as *const PixFormat) }
    }
    pub fn set_pix(&mut self, p: PixFormat) {
        unsafe { std::ptr::write_unaligned(self.fmt.as_mut_ptr() as *mut PixFormat, p) }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RequestBuffers {
    pub count: u32,
    pub type_: u32,
    pub memory: u32,
    pub capabilities: u32,
    pub flags: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Buffer {
    pub index: u32,
    pub type_: u32,
    pub bytesused: u32,
    pub flags: u32,
    pub field: u32,
    _pad0: u32,
    pub timestamp: [i64; 2],
    pub timecode: [u32; 4],
    pub sequence: u32,
    pub memory: u32,
    /// The `m` union; for MMAP its low 32 bits are the offset.
    pub m: u64,
    pub length: u32,
    pub reserved2: u32,
    pub request_fd: u32,
    _pad1: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct StreamParm {
    pub type_: u32,
    /// captureparm: capability, capturemode, numerator, denominator, ...
    pub parm: [u32; 50],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FrmSizeEnum {
    pub index: u32,
    pub pixel_format: u32,
    pub type_: u32,
    /// discrete: [width, height]; stepwise uses all six.
    pub size: [u32; 6],
    pub reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EventSubscription {
    pub type_: u32,
    pub id: u32,
    pub flags: u32,
    pub reserved: [u32; 5],
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct Event(pub [u8; 136]);

/// struct v4l2_dv_timings is packed: type at 0, bt.width at 4, bt.height at 8.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DvTimings(pub [u8; 132]);

impl DvTimings {
    fn u32_at(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.0[off..off + 4].try_into().unwrap())
    }
    pub fn width(&self) -> u32 {
        self.u32_at(4)
    }
    pub fn height(&self) -> u32 {
        self.u32_at(8)
    }
}

#[repr(C)]
pub struct Edid {
    pub pad: u32,
    pub start_block: u32,
    pub blocks: u32,
    pub reserved: [u32; 5],
    pub edid: *mut u8,
}

fn zeroed<T>() -> T {
    unsafe { std::mem::zeroed() }
}

/// An ioctl, retried on EINTR.
pub fn xioctl<T>(fd: RawFd, request: u64, arg: *mut T) -> io::Result<()> {
    loop {
        let r = unsafe { libc::ioctl(fd, request as _, arg) };
        if r != -1 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINTR) {
            return Err(e);
        }
    }
}

/// Wait for `fd` to become readable (or report an event when `pri`).
pub fn poll_fd(fd: RawFd, timeout: Duration, pri: bool) -> io::Result<bool> {
    let mut p = libc::pollfd {
        fd,
        events: if pri { libc::POLLPRI } else { libc::POLLIN },
        revents: 0,
    };
    loop {
        let r = unsafe { libc::poll(&mut p, 1, timeout.as_millis().min(i32::MAX as u128) as i32) };
        if r >= 0 {
            return Ok(r > 0);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINTR) {
            return Err(e);
        }
    }
}

pub struct Device {
    fd: OwnedFd,
}

impl AsRawFd for Device {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl Device {
    pub fn open(path: &str) -> io::Result<Device> {
        let c = CString::new(path).map_err(io::Error::other)?;
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Device {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    fn ioctl<T>(&self, request: u64, arg: &mut T) -> io::Result<()> {
        xioctl(self.fd.as_raw_fd(), request, arg as *mut T)
    }

    pub fn querycap(&self) -> io::Result<Capability> {
        let mut c: Capability = zeroed();
        self.ioctl(VIDIOC_QUERYCAP, &mut c)?;
        Ok(c)
    }

    pub fn formats(&self) -> Vec<u32> {
        let mut out = Vec::new();
        for index in 0..64 {
            let mut d: FmtDesc = zeroed();
            d.index = index;
            d.type_ = BUF_TYPE_VIDEO_CAPTURE;
            if self.ioctl(VIDIOC_ENUM_FMT, &mut d).is_err() {
                break;
            }
            out.push(d.pixelformat);
        }
        out
    }

    /// Every discrete frame size advertised for a pixel format.
    pub fn frame_sizes(&self, pixelformat: u32) -> Vec<(u32, u32)> {
        let mut out: Vec<(u32, u32)> = Vec::new();
        for index in 0..256 {
            let mut f: FrmSizeEnum = zeroed();
            f.index = index;
            f.pixel_format = pixelformat;
            if self.ioctl(VIDIOC_ENUM_FRAMESIZES, &mut f).is_err() {
                break;
            }
            if f.type_ != FRMSIZE_TYPE_DISCRETE {
                // Stepwise/continuous: offer the maximum, which S_FMT clamps.
                let s = (f.size[1], f.size[3]);
                if !out.contains(&s) {
                    out.push(s);
                }
                break;
            }
            let s = (f.size[0], f.size[1]);
            if !out.contains(&s) {
                out.push(s);
            }
        }
        out
    }

    pub fn get_format(&self) -> io::Result<PixFormat> {
        let mut f: Format = zeroed();
        f.type_ = BUF_TYPE_VIDEO_CAPTURE;
        self.ioctl(VIDIOC_G_FMT, &mut f)?;
        Ok(f.pix())
    }

    /// Ask for a format; the driver answers with what it will really do.
    pub fn set_format(&self, width: u32, height: u32, pixelformat: u32) -> io::Result<PixFormat> {
        let mut f: Format = zeroed();
        f.type_ = BUF_TYPE_VIDEO_CAPTURE;
        f.set_pix(PixFormat {
            width,
            height,
            pixelformat,
            field: FIELD_NONE,
            ..Default::default()
        });
        self.ioctl(VIDIOC_S_FMT, &mut f)?;
        Ok(f.pix())
    }

    /// Request a frame rate, if the driver supports choosing one.
    pub fn set_fps(&self, fps: u32) -> io::Result<()> {
        let mut p: StreamParm = zeroed();
        p.type_ = BUF_TYPE_VIDEO_CAPTURE;
        if self.ioctl(VIDIOC_G_PARM, &mut p).is_err() || p.parm[0] & CAP_TIMEPERFRAME == 0 {
            return Ok(());
        }
        p.parm[2] = 1;
        p.parm[3] = fps.max(1);
        self.ioctl(VIDIOC_S_PARM, &mut p)
    }

    pub fn subscribe_source_change(&self) -> io::Result<()> {
        let mut s: EventSubscription = zeroed();
        s.type_ = EVENT_SOURCE_CHANGE;
        self.ioctl(VIDIOC_SUBSCRIBE_EVENT, &mut s)
    }

    /// Dequeue every pending event, returning how many there were.
    pub fn drain_events(&self, timeout: Duration) -> usize {
        let deadline = std::time::Instant::now() + timeout;
        let mut drained = 0;
        while std::time::Instant::now() < deadline {
            match poll_fd(self.as_raw_fd(), Duration::from_millis(50), true) {
                Ok(true) => {}
                Ok(false) if drained > 0 => break,
                Ok(false) => continue,
                Err(_) => break,
            }
            let mut e = Event([0; 136]);
            if self.ioctl(VIDIOC_DQEVENT, &mut e).is_err() {
                break;
            }
            drained += 1;
        }
        drained
    }

    /// The timings of the signal arriving now, or None without a signal.
    pub fn query_dv_timings(&self) -> Option<DvTimings> {
        let mut t = DvTimings([0; 132]);
        self.ioctl(VIDIOC_QUERY_DV_TIMINGS, &mut t).ok()?;
        (t.width() > 0 && t.height() > 0).then_some(t)
    }

    /// Latch the live signal's timings (v4l2-ctl --set-dv-bt-timings query).
    pub fn latch_dv_timings(&self) -> io::Result<(u32, u32)> {
        let mut t = DvTimings([0; 132]);
        self.ioctl(VIDIOC_QUERY_DV_TIMINGS, &mut t)?;
        if t.width() == 0 || t.height() == 0 {
            return Err(io::Error::other("no signal"));
        }
        self.ioctl(VIDIOC_S_DV_TIMINGS, &mut t)?;
        Ok((t.width(), t.height()))
    }

    pub fn set_edid(&self, edid: &[u8]) -> io::Result<()> {
        let mut data = edid.to_vec();
        let mut e = Edid {
            pad: 0,
            start_block: 0,
            blocks: (data.len() / 128) as u32,
            reserved: [0; 5],
            edid: data.as_mut_ptr(),
        };
        self.ioctl(VIDIOC_S_EDID, &mut e)
    }

    /// Start streaming into `count` mmap buffers.
    pub fn into_stream(self, count: u32) -> io::Result<MmapStream> {
        let mut req: RequestBuffers = zeroed();
        req.count = count;
        req.type_ = BUF_TYPE_VIDEO_CAPTURE;
        req.memory = MEMORY_MMAP;
        self.ioctl(VIDIOC_REQBUFS, &mut req)?;
        if req.count == 0 {
            return Err(io::Error::other("the driver granted no buffers"));
        }
        let mut s = MmapStream {
            dev: self,
            maps: Vec::new(),
            on: false,
        };
        for index in 0..req.count {
            let mut b = s.new_buffer();
            b.index = index;
            s.dev.ioctl(VIDIOC_QUERYBUF, &mut b)?;
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    b.length as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    s.dev.as_raw_fd(),
                    (b.m & 0xFFFF_FFFF) as libc::off_t,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            s.maps.push((ptr as *mut u8, b.length as usize));
        }
        for index in 0..req.count {
            s.queue(index)?;
        }
        let mut t = BUF_TYPE_VIDEO_CAPTURE;
        s.dev.ioctl(VIDIOC_STREAMON, &mut t)?;
        s.on = true;
        Ok(s)
    }
}

pub struct MmapStream {
    dev: Device,
    maps: Vec<(*mut u8, usize)>,
    on: bool,
}

// The mappings are only touched by the thread that owns the stream.
unsafe impl Send for MmapStream {}

pub struct Dequeued {
    pub index: u32,
    pub bytesused: usize,
    pub flags: u32,
}

impl MmapStream {
    fn new_buffer(&self) -> Buffer {
        let mut b: Buffer = zeroed();
        b.type_ = BUF_TYPE_VIDEO_CAPTURE;
        b.memory = MEMORY_MMAP;
        b
    }

    pub fn queue(&self, index: u32) -> io::Result<()> {
        let mut b = self.new_buffer();
        b.index = index;
        self.dev.ioctl(VIDIOC_QBUF, &mut b)
    }

    /// The next filled buffer, or TimedOut. Requeue it with [`queue`].
    pub fn dequeue(&self, timeout: Duration) -> io::Result<Dequeued> {
        if !poll_fd(self.dev.as_raw_fd(), timeout, false)? {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "no frame within the timeout",
            ));
        }
        let mut b = self.new_buffer();
        match self.dev.ioctl(VIDIOC_DQBUF, &mut b) {
            Ok(()) => Ok(Dequeued {
                index: b.index,
                bytesused: b.bytesused as usize,
                flags: b.flags,
            }),
            Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => {
                Err(io::Error::new(io::ErrorKind::TimedOut, "no frame ready"))
            }
            Err(e) => Err(e),
        }
    }

    pub fn data(&self, d: &Dequeued) -> &[u8] {
        let (ptr, len) = self.maps[d.index as usize];
        unsafe { std::slice::from_raw_parts(ptr, d.bytesused.min(len)) }
    }
}

impl Drop for MmapStream {
    fn drop(&mut self) {
        if self.on {
            let mut t = BUF_TYPE_VIDEO_CAPTURE;
            let _ = self.dev.ioctl(VIDIOC_STREAMOFF, &mut t);
        }
        for &(ptr, len) in &self.maps {
            unsafe { libc::munmap(ptr as *mut libc::c_void, len) };
        }
        let mut req: RequestBuffers = zeroed();
        req.type_ = BUF_TYPE_VIDEO_CAPTURE;
        req.memory = MEMORY_MMAP;
        let _ = self.dev.ioctl(VIDIOC_REQBUFS, &mut req);
    }
}

/// Read a sysfs attribute of a video4linux node, trimmed.
pub fn sysfs_name(node: &str) -> Option<String> {
    let base = std::path::Path::new(node)
        .file_name()?
        .to_str()?
        .to_string();
    std::fs::read_to_string(format!("/sys/class/video4linux/{base}/name"))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Video4linux nodes matching a prefix ("video", "v4l-subdev"), sorted by number.
pub fn nodes(prefix: &str) -> Vec<String> {
    let mut found: Vec<(u32, String)> = std::fs::read_dir("/sys/class/video4linux")
        .map(|it| {
            it.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let n: u32 = name.strip_prefix(prefix)?.parse().ok()?;
                    Some((n, format!("/dev/{name}")))
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found.into_iter().map(|(_, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn layouts_match_videodev2_h() {
        assert_eq!(size_of::<Capability>(), 104);
        assert_eq!(size_of::<FmtDesc>(), 64);
        assert_eq!(size_of::<Format>(), 208);
        assert_eq!(std::mem::offset_of!(Format, fmt), 8);
        assert_eq!(size_of::<PixFormat>(), 48);
        assert_eq!(size_of::<RequestBuffers>(), 20);
        assert_eq!(size_of::<Buffer>(), 88);
        assert_eq!(std::mem::offset_of!(Buffer, timestamp), 24);
        assert_eq!(std::mem::offset_of!(Buffer, sequence), 56);
        assert_eq!(std::mem::offset_of!(Buffer, m), 64);
        assert_eq!(std::mem::offset_of!(Buffer, length), 72);
        assert_eq!(size_of::<StreamParm>(), 204);
        assert_eq!(size_of::<FrmSizeEnum>(), 44);
        assert_eq!(size_of::<EventSubscription>(), 32);
        assert_eq!(size_of::<Event>(), 136);
        assert_eq!(size_of::<DvTimings>(), 132);
        assert_eq!(size_of::<Edid>(), 40);
    }

    #[test]
    fn request_numbers_encode_the_struct_sizes() {
        let size = |req: u64| (req >> 16) & 0x3FFF;
        assert_eq!(size(VIDIOC_QUERYCAP), 104);
        assert_eq!(size(VIDIOC_S_FMT), 208);
        assert_eq!(size(VIDIOC_QBUF), 88);
        assert_eq!(size(VIDIOC_DQEVENT), 136);
        assert_eq!(size(VIDIOC_S_DV_TIMINGS), 132);
        assert_eq!(size(VIDIOC_S_EDID), 40);
        assert_eq!(size(VIDIOC_S_PARM), 204);
        assert_eq!(size(VIDIOC_ENUM_FRAMESIZES), 44);
    }

    #[test]
    fn fourccs() {
        assert_eq!(fourcc_str(PIX_MJPG), "MJPG");
        assert_eq!(PIX_UYVY, 0x5956_5955);
    }
}
