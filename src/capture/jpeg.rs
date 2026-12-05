//! JPEG helpers: frame splitting, header parsing and raw-frame encoding.
//!
//! JPEG is the native currency: USB cards emit MJPEG and the API serves JPEG,
//! so those frames pass through untouched. Only raw sources (the CSI bridge's
//! UYVY, or a card without MJPEG) pay for an encode, done by libjpeg-turbo.

use bytes::Bytes;
use fast_image_resize as fr;
use turbojpeg::{Compressor, OutputBuf, Subsamp};

/// Frames this small are fragments, not pictures.
pub const MIN_FRAME_BYTES: usize = 256;

/// Width and height from a JPEG's start-of-frame marker. Walks the segments
/// because the headers before SOF vary between encoders.
pub fn jpeg_size(frame: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    while i + 9 < frame.len() {
        if frame[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = frame[i + 1];
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let h = u16::from_be_bytes([frame[i + 5], frame[i + 6]]) as u32;
            let w = u16::from_be_bytes([frame[i + 7], frame[i + 8]]) as u32;
            return Some((w, h));
        }
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            i += 2;
            continue;
        }
        let len = u16::from_be_bytes([frame[i + 2], frame[i + 3]]) as usize;
        if len < 2 {
            return None;
        }
        i += 2 + len;
    }
    None
}

/// Split a byte stream into complete JPEG frames on SOI/EOI markers.
#[derive(Default)]
pub struct MjpegSplitter {
    buf: Vec<u8>,
}

impl MjpegSplitter {
    pub fn push(&mut self, data: &[u8], out: &mut Vec<Bytes>) {
        self.buf.extend_from_slice(data);
        loop {
            let Some(start) = memchr::memmem::find(&self.buf, &[0xFF, 0xD8]) else {
                self.buf.clear();
                return;
            };
            let Some(end) =
                memchr::memmem::find(&self.buf[start + 2..], &[0xFF, 0xD9]).map(|e| e + start + 2)
            else {
                self.buf.drain(..start);
                return;
            };
            let frame = &self.buf[start..end + 2];
            if frame.len() > MIN_FRAME_BYTES {
                out.push(Bytes::copy_from_slice(frame));
            }
            self.buf.drain(..end + 2);
        }
    }
}

pub fn split_all(data: &[u8]) -> Vec<Bytes> {
    let mut out = Vec::new();
    MjpegSplitter::default().push(data, &mut out);
    out
}

/// Trim a buffer from a capture device to one JPEG: it must start with SOI,
/// and anything after the last EOI is driver padding.
pub fn trim_frame(data: &[u8]) -> Option<&[u8]> {
    if data.len() <= MIN_FRAME_BYTES || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let end = memchr::memmem::rfind(data, &[0xFF, 0xD9])?;
    Some(&data[..end + 2])
}

/// Raw pixel layouts a capture device may deliver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawFormat {
    /// Packed 4:2:2, U Y0 V Y1 (the TC358743's output).
    Uyvy,
    /// Packed 4:2:2, Y0 U Y1 V.
    Yuyv,
    /// Planar 4:2:0 with interleaved chroma.
    Nv12,
    /// Planar 4:2:0, I420.
    Yu12,
    Rgb24,
    Bgr24,
}

/// Encodes raw frames to JPEG, optionally scaling first. Reuses its buffers,
/// so steady-state encoding allocates only the output.
pub struct Encoder {
    format: RawFormat,
    width: usize,
    height: usize,
    out_w: usize,
    out_h: usize,
    compressor: Compressor,
    planes: [Vec<u8>; 3],
    scaled: [Vec<u8>; 3],
    resizer: fr::Resizer,
}

impl Encoder {
    pub fn new(
        format: RawFormat,
        width: u32,
        height: u32,
        out: Option<(u32, u32)>,
        quality: i32,
    ) -> anyhow_lite::Result<Encoder> {
        let mut compressor = Compressor::new().map_err(anyhow_lite::err)?;
        compressor.set_quality(quality).map_err(anyhow_lite::err)?;
        let (out_w, out_h) = out
            .filter(|&(w, h)| w > 0 && h > 0 && (w, h) != (width, height))
            .unwrap_or((width, height));
        // Even dimensions keep chroma subsampling exact.
        let (out_w, out_h) = ((out_w & !1) as usize, (out_h & !1) as usize);
        Ok(Encoder {
            format,
            width: width as usize,
            height: height as usize,
            out_w,
            out_h,
            compressor,
            planes: Default::default(),
            scaled: Default::default(),
            resizer: fr::Resizer::new(),
        })
    }

    pub fn output_size(&self) -> (u32, u32) {
        (self.out_w as u32, self.out_h as u32)
    }

    /// Expected bytes in one raw frame (excluding any stride padding).
    pub fn frame_bytes(&self) -> usize {
        let (w, h) = (self.width, self.height);
        match self.format {
            RawFormat::Uyvy | RawFormat::Yuyv => w * h * 2,
            RawFormat::Nv12 | RawFormat::Yu12 => w * h * 3 / 2,
            RawFormat::Rgb24 | RawFormat::Bgr24 => w * h * 3,
        }
    }

    /// Encode one raw frame. `stride` is bytes per line of the first plane.
    pub fn encode(&mut self, data: &[u8], stride: usize) -> anyhow_lite::Result<Bytes> {
        let (w, h) = (self.width, self.height);
        match self.format {
            RawFormat::Rgb24 | RawFormat::Bgr24 => {
                let format = if self.format == RawFormat::Rgb24 {
                    turbojpeg::PixelFormat::RGB
                } else {
                    turbojpeg::PixelFormat::BGR
                };
                let pitch = stride.max(w * 3);
                let (ow, oh) = (self.out_w, self.out_h);
                let image = if (ow, oh) != (w, h) {
                    let mut packed = std::mem::take(&mut self.planes[0]);
                    packed.clear();
                    for row in 0..h {
                        packed.extend_from_slice(&data[row * pitch..row * pitch + w * 3]);
                    }
                    self.scaled[0].resize(ow * oh * 3, 0);
                    let src =
                        fr::images::ImageRef::new(w as u32, h as u32, &packed, fr::PixelType::U8x3)
                            .map_err(anyhow_lite::err)?;
                    let mut dst = fr::images::Image::from_slice_u8(
                        ow as u32,
                        oh as u32,
                        &mut self.scaled[0],
                        fr::PixelType::U8x3,
                    )
                    .map_err(anyhow_lite::err)?;
                    let options = fr::ResizeOptions::new()
                        .resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::Bilinear));
                    self.resizer
                        .resize(&src, &mut dst, &options)
                        .map_err(anyhow_lite::err)?;
                    self.planes[0] = packed;
                    turbojpeg::Image {
                        pixels: &self.scaled[0][..],
                        width: ow,
                        pitch: ow * 3,
                        height: oh,
                        format,
                    }
                } else {
                    turbojpeg::Image {
                        pixels: data,
                        width: w,
                        pitch,
                        height: h,
                        format,
                    }
                };
                let mut out = OutputBuf::new_owned();
                self.compressor
                    .set_subsamp(Subsamp::Sub2x2)
                    .map_err(anyhow_lite::err)?;
                self.compressor
                    .compress(image, &mut out)
                    .map_err(anyhow_lite::err)?;
                return Ok(Bytes::copy_from_slice(&out));
            }
            _ => {}
        }
        let (cw, ch, subsamp) = match self.format {
            RawFormat::Uyvy | RawFormat::Yuyv => (w / 2, h, Subsamp::Sub2x1),
            _ => (w / 2, h / 2, Subsamp::Sub2x2),
        };
        for (i, p) in self.planes.iter_mut().enumerate() {
            p.resize(if i == 0 { w * h } else { cw * ch }, 0);
        }
        let [yp, up, vp] = &mut self.planes;
        match self.format {
            RawFormat::Uyvy | RawFormat::Yuyv => {
                let stride = stride.max(w * 2);
                let (yo, uo, vo) = if self.format == RawFormat::Uyvy {
                    (1, 0, 2)
                } else {
                    (0, 1, 3)
                };
                for row in 0..h {
                    let line = &data[row * stride..row * stride + w * 2];
                    let ydst = &mut yp[row * w..(row + 1) * w];
                    let udst = &mut up[row * cw..(row + 1) * cw];
                    let vdst = &mut vp[row * cw..(row + 1) * cw];
                    for (i, px) in line.chunks_exact(4).enumerate() {
                        ydst[2 * i] = px[yo];
                        ydst[2 * i + 1] = px[yo + 2];
                        udst[i] = px[uo];
                        vdst[i] = px[vo];
                    }
                }
            }
            RawFormat::Nv12 => {
                let stride = stride.max(w);
                for row in 0..h {
                    yp[row * w..(row + 1) * w]
                        .copy_from_slice(&data[row * stride..row * stride + w]);
                }
                let base = stride * h;
                for row in 0..ch {
                    let line = &data[base + row * stride..base + row * stride + cw * 2];
                    for (i, px) in line.chunks_exact(2).enumerate() {
                        up[row * cw + i] = px[0];
                        vp[row * cw + i] = px[1];
                    }
                }
            }
            RawFormat::Yu12 => {
                let stride = stride.max(w);
                let cs = stride / 2;
                for row in 0..h {
                    yp[row * w..(row + 1) * w]
                        .copy_from_slice(&data[row * stride..row * stride + w]);
                }
                let ub = stride * h;
                let vb = ub + cs * ch;
                for row in 0..ch {
                    up[row * cw..(row + 1) * cw]
                        .copy_from_slice(&data[ub + row * cs..ub + row * cs + cw]);
                    vp[row * cw..(row + 1) * cw]
                        .copy_from_slice(&data[vb + row * cs..vb + row * cs + cw]);
                }
            }
            _ => unreachable!(),
        }
        let (ow, oh) = (self.out_w, self.out_h);
        let (ocw, och) = if subsamp == Subsamp::Sub2x1 {
            (ow / 2, oh)
        } else {
            (ow / 2, oh / 2)
        };
        let scaling = (ow, oh) != (w, h);
        if scaling {
            let dims = [(w, h, ow, oh), (cw, ch, ocw, och), (cw, ch, ocw, och)];
            let options = fr::ResizeOptions::new()
                .resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::Bilinear));
            for (i, &(sw, sh, dw, dh)) in dims.iter().enumerate() {
                self.scaled[i].resize(dw * dh, 0);
                let src = fr::images::ImageRef::new(
                    sw as u32,
                    sh as u32,
                    &self.planes[i],
                    fr::PixelType::U8,
                )
                .map_err(anyhow_lite::err)?;
                let mut dst = fr::images::Image::from_slice_u8(
                    dw as u32,
                    dh as u32,
                    &mut self.scaled[i],
                    fr::PixelType::U8,
                )
                .map_err(anyhow_lite::err)?;
                self.resizer
                    .resize(&src, &mut dst, &options)
                    .map_err(anyhow_lite::err)?;
            }
        }
        let p = if scaling { &self.scaled } else { &self.planes };
        let mut out = OutputBuf::new_owned();
        self.compressor
            .compress_yuv_planes(
                &turbojpeg::YuvPlanesImage {
                    y_plane: &p[0],
                    u_plane: &p[1],
                    v_plane: &p[2],
                    width: ow,
                    height: oh,
                    y_stride: ow,
                    u_stride: ocw,
                    v_stride: ocw,
                    subsamp,
                },
                &mut out,
            )
            .map_err(anyhow_lite::err)?;
        Ok(Bytes::copy_from_slice(&out))
    }
}

/// Decode a JPEG and re-encode it at another size (used only when STREAM_W/H
/// ask a JPEG source to be scaled).
pub struct Transcoder {
    decompressor: turbojpeg::Decompressor,
    rgb: Vec<u8>,
    encoder: Option<(u32, u32, Encoder)>,
    out: (u32, u32),
    quality: i32,
}

impl Transcoder {
    pub fn new(out: (u32, u32), quality: i32) -> anyhow_lite::Result<Transcoder> {
        Ok(Transcoder {
            decompressor: turbojpeg::Decompressor::new().map_err(anyhow_lite::err)?,
            rgb: Vec::new(),
            encoder: None,
            out,
            quality,
        })
    }

    pub fn transcode(&mut self, jpeg: &[u8]) -> anyhow_lite::Result<Bytes> {
        let header = self
            .decompressor
            .read_header(jpeg)
            .map_err(anyhow_lite::err)?;
        let (w, h) = (header.width, header.height);
        self.rgb.resize(w * h * 3, 0);
        let image = turbojpeg::Image {
            pixels: self.rgb.as_mut_slice(),
            width: w,
            pitch: w * 3,
            height: h,
            format: turbojpeg::PixelFormat::RGB,
        };
        self.decompressor
            .decompress(jpeg, image)
            .map_err(anyhow_lite::err)?;
        let fresh =
            !matches!(&self.encoder, Some((ew, eh, _)) if (*ew, *eh) == (w as u32, h as u32));
        if fresh {
            self.encoder = Some((
                w as u32,
                h as u32,
                Encoder::new(
                    RawFormat::Rgb24,
                    w as u32,
                    h as u32,
                    Some(self.out),
                    self.quality,
                )?,
            ));
        }
        let (_, _, enc) = self.encoder.as_mut().unwrap();
        enc.encode(&self.rgb, w * 3)
    }
}

/// A tiny error type, so the crate needs no general error dependency.
pub mod anyhow_lite {
    pub type Result<T> = std::result::Result<T, std::io::Error>;
    pub fn err<E: std::fmt::Display>(e: E) -> std::io::Error {
        std::io::Error::other(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_from_a_real_frame() {
        let frames = split_all(include_bytes!("../../assets/testpattern.mjpeg"));
        assert!(!frames.is_empty());
        let (w, h) = jpeg_size(&frames[0]).unwrap();
        assert!(w > 0 && h > 0);
    }

    #[test]
    fn splitting_handles_partial_reads_and_drops_fragments() {
        let mut frame = vec![0xFF, 0xD8];
        frame.extend(b"realframe".repeat(60));
        frame.extend([0xFF, 0xD9]);
        let mut stream = b"junk".to_vec();
        stream.extend(&frame);
        stream.extend([0xFF, 0xD8, 1, 2, 0xFF, 0xD9]); // fragment
        stream.extend(&frame);
        let mut s = MjpegSplitter::default();
        let mut out = vec![];
        for chunk in stream.chunks(7) {
            s.push(chunk, &mut out);
        }
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|f| f[..] == frame[..]));
    }

    #[test]
    fn trimming_drops_padding_after_eoi() {
        let mut f = vec![0xFF, 0xD8];
        f.extend([7u8; 300]);
        f.extend([0xFF, 0xD9, 0, 0, 0]);
        assert_eq!(trim_frame(&f).unwrap().len(), f.len() - 3);
        assert!(trim_frame(&[0u8; 400]).is_none());
    }

    fn uyvy(w: usize, h: usize) -> Vec<u8> {
        let mut d = Vec::with_capacity(w * h * 2);
        for y in 0..h {
            for x in (0..w).step_by(2) {
                d.extend([128, (x % 256) as u8, 128, (y % 256) as u8]);
            }
        }
        d
    }

    #[test]
    fn raw_frames_encode_to_jpegs_of_the_right_size() {
        let mut e = Encoder::new(RawFormat::Uyvy, 64, 48, None, 80).unwrap();
        let j = e.encode(&uyvy(64, 48), 128).unwrap();
        assert_eq!(jpeg_size(&j), Some((64, 48)));
        let mut e = Encoder::new(RawFormat::Uyvy, 64, 48, Some((32, 24)), 80).unwrap();
        assert_eq!(
            jpeg_size(&e.encode(&uyvy(64, 48), 128).unwrap()),
            Some((32, 24))
        );
        let mut e = Encoder::new(RawFormat::Nv12, 64, 48, None, 80).unwrap();
        assert_eq!(
            jpeg_size(&e.encode(&vec![100u8; 64 * 48 * 3 / 2], 64).unwrap()),
            Some((64, 48))
        );
        let mut e = Encoder::new(RawFormat::Yu12, 64, 48, None, 80).unwrap();
        assert_eq!(
            jpeg_size(&e.encode(&vec![100u8; 64 * 48 * 3 / 2], 64).unwrap()),
            Some((64, 48))
        );
        let mut e = Encoder::new(RawFormat::Bgr24, 64, 48, None, 80).unwrap();
        assert_eq!(
            jpeg_size(&e.encode(&vec![100u8; 64 * 48 * 3], 64 * 3).unwrap()),
            Some((64, 48))
        );
        let mut e = Encoder::new(RawFormat::Rgb24, 64, 48, Some((32, 24)), 80).unwrap();
        let j = e.encode(&vec![100u8; 64 * 48 * 3], 64 * 3).unwrap();
        assert_eq!(jpeg_size(&j), Some((32, 24)));
        let mut t = Transcoder::new((16, 12), 80).unwrap();
        assert_eq!(jpeg_size(&t.transcode(&j).unwrap()), Some((16, 12)));
    }
}
