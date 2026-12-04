// SPDX-License-Identifier: MPL-2.0

//! Low-latency video encoding of a desktop on Intel and AMD GPUs, straight on VA-API.
//!
//! ```no_run
//! # fn main() -> qdw_video_vaapi::Result<()> {
//! use qdw_video_vaapi::{Codec, Encoder, Frame, PixelFormat, Settings, VideoEncoder};
//!
//! let mut encoder = Encoder::open(None, Settings::new(Codec::Hevc, 10_000_000))?;
//! # let (pixels, width, height) = (vec![0; 1920 * 1080 * 4], 1920, 1080);
//! let frame = Frame {
//!     pixels: &pixels,
//!     format: PixelFormat::Bgrx,
//!     width,
//!     height,
//!     stride: width as usize * 4,
//!     bottom_up: false,
//! };
//! let packet = encoder.encode(&frame, false)?;
//! # Ok(())
//! # }
//! ```
//!
//! AV1 in 4:2:0, HEVC in 4:2:0 and 4:4:4, both in 8 and 10 bits; VP9 in 4:2:0 and 4:4:4,
//! 8 bits. A frame in a DMA-BUF is read by the GPU where it is ([`Encoder::import`]).

mod av1_encoder;
mod common;
mod convert;
mod hevc;
mod va;
mod vp9_encoder;

use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use qdw_video::{Codec, Error, Frame, Packet, PixelFormat, Result, Settings, VideoEncoder};

use av1_encoder::Av1;
use convert::Converter;
use hevc::Hevc;
use va::Display;
use vp9_encoder::Vp9;

/// A frame in a DMA-BUF of one plane: GPU memory, or memory a DMA-BUF exports (a guest's
/// framebuffer, with udmabuf). The GPU reads it where it is.
#[derive(Debug, Clone, Copy)]
pub struct DmaBuf<'a> {
    pub fd: BorrowedFd<'a>,
    /// The size of the whole buffer, in bytes.
    pub size: u32,
    /// The DRM format: `XB24`, `AB24`, `XR24` or `AR24` (`DRM_FORMAT_XBGR8888`...).
    pub fourcc: u32,
    /// The DRM format modifier: 0 for linear.
    pub modifier: u64,
    /// Where the first row is, and the bytes of a row.
    pub offset: u32,
    pub stride: u32,
    pub width: u32,
    pub height: u32,
    /// The rows go from the bottom of the picture (see [`Frame::bottom_up`]).
    pub bottom_up: bool,
}

/// A DMA-BUF imported by an encoder, to encode as often as its contents change.
pub struct Imported {
    surface: va::Surface,
    format: PixelFormat,
    width: u32,
    height: u32,
    bottom_up: bool,
}

/// The pixel format and libva's format of a DRM format (drm_fourcc.h names the bytes of a
/// 32-bit little-endian word from the most significant: `XBGR8888` is R, G, B, X in memory).
fn drm_format(fourcc: u32) -> Option<(PixelFormat, u32)> {
    match &fourcc.to_le_bytes() {
        b"XB24" => Some((PixelFormat::Rgbx, va::fourcc(b"RGBX"))),
        b"AB24" => Some((PixelFormat::Rgbx, va::fourcc(b"RGBA"))),
        b"XR24" => Some((PixelFormat::Bgrx, va::fourcc(b"BGRX"))),
        b"AR24" => Some((PixelFormat::Bgrx, va::fourcc(b"BGRA"))),
        _ => None,
    }
}

/// The encoder of a codec, for frames of one size.
enum CodecEncoder {
    Av1(Av1),
    Hevc(Hevc),
    Vp9(Vp9),
}

impl CodecEncoder {
    fn new(display: &Arc<Display>, settings: &Settings, width: u32, height: u32) -> Result<Self> {
        Ok(match settings.codec {
            Codec::Av1 => Self::Av1(Av1::new(display, settings, width, height)?),
            Codec::Hevc => Self::Hevc(Hevc::new(display, settings, width, height)?),
            Codec::Vp9 => Self::Vp9(Vp9::new(display, settings, width, height)?),
        })
    }

    fn coded_size(&self) -> (u32, u32) {
        match self {
            Self::Av1(codec) => codec.coded_size(),
            Self::Hevc(codec) => codec.coded_size(),
            Self::Vp9(codec) => codec.coded_size(),
        }
    }

    fn input(&self) -> &va::Surface {
        match self {
            Self::Av1(codec) => codec.input(),
            Self::Hevc(codec) => codec.input(),
            Self::Vp9(codec) => codec.input(),
        }
    }

    fn set_bitrate(&mut self, bitrate: u32) {
        match self {
            Self::Av1(codec) => codec.set_bitrate(bitrate),
            Self::Hevc(codec) => codec.set_bitrate(bitrate),
            Self::Vp9(codec) => codec.set_bitrate(bitrate),
        }
    }

    fn skip(&mut self) {
        match self {
            Self::Av1(codec) => codec.skip(),
            Self::Hevc(codec) => codec.skip(),
            Self::Vp9(codec) => codec.skip(),
        }
    }

    fn encode(&mut self, keyframe: bool) -> Result<Packet> {
        match self {
            Self::Av1(codec) => codec.encode(keyframe),
            Self::Hevc(codec) => codec.encode(keyframe),
            Self::Vp9(codec) => codec.encode(keyframe),
        }
    }
}

/// What encodes frames of one size and format.
struct Session {
    converter: Converter,
    codec: CodecEncoder,
}

/// A GPU of the host that VA-API drives.
pub struct Gpu {
    /// Its render node: `/dev/dri/renderD128`.
    pub device: PathBuf,
    /// Its driver, by its own words.
    pub driver: String,
    display: Arc<Display>,
}

impl Gpu {
    /// The host's GPUs, in the order of their render nodes.
    pub fn all() -> Vec<Self> {
        Display::nodes()
            .into_iter()
            .filter_map(|device| {
                let display = Display::open(&device).ok()?;
                Some(Self {
                    driver: display.vendor(),
                    device,
                    display,
                })
            })
            .collect()
    }

    /// Whether the GPU encodes `codec` in this chroma and depth.
    pub fn encodes(&self, codec: Codec, full_chroma: bool, ten_bits: bool) -> bool {
        encodes(&self.display, codec, full_chroma, ten_bits)
    }
}

/// Whether `display`'s GPU encodes `codec` in this chroma and depth.
fn encodes(display: &Display, codec: Codec, full_chroma: bool, ten_bits: bool) -> bool {
    match codec {
        Codec::Av1 => av1_encoder::supported(display, full_chroma, ten_bits),
        Codec::Hevc => hevc::supported(display, full_chroma, ten_bits),
        Codec::Vp9 => vp9_encoder::supported(display, full_chroma, ten_bits),
    }
}

/// An encoder of one video stream on a GPU.
pub struct Encoder {
    display: Arc<Display>,
    settings: Settings,
    session: Option<Session>,
}

impl Encoder {
    /// An encoder on the GPU of the DRM render node `device` (`/dev/dri/renderD128`), or on
    /// the first GPU of the host that encodes `settings`.
    pub fn open(device: Option<&Path>, settings: Settings) -> Result<Self> {
        if settings.bitrate == 0 || settings.framerate == 0 {
            return Err(Error::Unsupported("no bitrate or no frame rate".into()));
        }
        let encodes = |display: &Display| {
            encodes(
                display,
                settings.codec,
                settings.full_chroma,
                settings.ten_bits,
            )
        };
        let display = match device {
            Some(device) => {
                let display = Display::open(device)?;
                if !encodes(&display) {
                    return Err(Error::Unsupported(format!(
                        "{settings:?} on {}",
                        device.display()
                    )));
                }
                display
            }
            None => Display::nodes()
                .iter()
                .filter_map(|node| Display::open(node).ok())
                .find(|display| encodes(display))
                .ok_or_else(|| Error::Unsupported(format!("{settings:?} on any GPU")))?,
        };
        Ok(Self {
            display,
            settings,
            session: None,
        })
    }

    /// The GPU's driver, by its own words.
    pub fn driver(&self) -> String {
        self.display.vendor()
    }

    /// Import a DMA-BUF, to encode it with [`Encoder::encode_imported`].
    pub fn import(&self, buffer: &DmaBuf<'_>) -> Result<Imported> {
        let (format, fourcc) = drm_format(buffer.fourcc).ok_or_else(|| {
            Error::Frame(format!(
                "DRM format {}",
                String::from_utf8_lossy(&buffer.fourcc.to_le_bytes())
            ))
        })?;
        if buffer.width == 0 || buffer.height == 0 {
            return Err(Error::Frame("no pixels".into()));
        }
        // The GPU would read past the buffer otherwise: rows as long as their pixels, every
        // row within the buffer.
        let row = u64::from(buffer.width) * 4;
        let end = u64::from(buffer.offset)
            + u64::from(buffer.stride) * u64::from(buffer.height - 1)
            + row;
        if u64::from(buffer.stride) < row || end > u64::from(buffer.size) {
            return Err(Error::Frame(format!(
                "{}x{} pixels in rows of {} bytes from {} do not fit {} bytes",
                buffer.width, buffer.height, buffer.stride, buffer.offset, buffer.size
            )));
        }
        let surface = va::Surface::import(
            &self.display,
            buffer.fd,
            buffer.size,
            buffer.fourcc,
            fourcc,
            buffer.modifier,
            (buffer.width, buffer.height),
            buffer.offset,
            buffer.stride,
        )?;
        Ok(Imported {
            surface,
            format,
            width: buffer.width,
            height: buffer.height,
            bottom_up: buffer.bottom_up,
        })
    }

    /// Encode an imported DMA-BUF as it is now, as [`VideoEncoder::encode`] does a frame.
    pub fn encode_imported(&mut self, frame: &Imported, keyframe: bool) -> Result<Packet> {
        let session = self.session(frame.format, frame.width, frame.height)?;
        session.converter.convert_surface(
            &frame.surface,
            frame.bottom_up,
            session.codec.input(),
        )?;
        session.codec.encode(keyframe)
    }

    /// What encodes frames of this format and size: the current session, or a new one.
    fn session(&mut self, format: PixelFormat, width: u32, height: u32) -> Result<&mut Session> {
        if width == 0 || height == 0 {
            return Err(Error::Frame("no pixels".into()));
        }
        if self
            .session
            .as_ref()
            .is_none_or(|session| !session.converter.takes(format, width, height))
        {
            // The old session goes first: its memory is the GPU's.
            self.session = None;
            let codec = CodecEncoder::new(&self.display, &self.settings, width, height)?;
            let converter =
                Converter::new(&self.display, format, (width, height), codec.coded_size())?;
            self.session = Some(Session { converter, codec });
        }
        Ok(self.session.as_mut().expect("a session was just made"))
    }
}

impl VideoEncoder for Encoder {
    fn encode(&mut self, frame: &Frame<'_>, keyframe: bool) -> Result<Packet> {
        let session = self.session(frame.format, frame.width, frame.height)?;
        session.converter.convert(frame, session.codec.input())?;
        session.codec.encode(keyframe)
    }

    fn set_bitrate(&mut self, bitrate: u32) -> Result<()> {
        self.settings.bitrate = bitrate.max(1);
        if let Some(session) = &mut self.session {
            session.codec.set_bitrate(self.settings.bitrate);
        }
        Ok(())
    }

    /// The frame still counts in the frame rate the bitrate is spread over.
    fn skip_frame(&mut self) {
        if let Some(session) = &mut self.session {
            session.codec.skip();
        }
    }
}
