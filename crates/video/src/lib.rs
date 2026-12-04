// SPDX-License-Identifier: MPL-2.0

//! Low-latency video encoding of a desktop: what every backend shares.
//!
//! A desktop's frames go in as they are in memory (RGB), one call each, and each comes back
//! encoded before the call returns: no frame is held back, none refers to a later one. A
//! keyframe is made when asked, and only then; the bitrate changes with the next frame,
//! without a keyframe.
//!
//! This crate holds what the backends have in common: the frames, the settings, the packets,
//! the errors, the [`VideoEncoder`] trait, and the headers of the streams for the backends
//! that write them ([`av1`], [`h265`]). The encoders are in the backends' crates:
//! `qdw-video-vaapi` (Intel and AMD GPUs) and `qdw-video-software` (libvpx, on the CPU).

pub mod av1;
pub mod bits;
mod error;
pub mod h265;

pub use error::{Error, Result};

/// A video codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// AV1, profile 0 (4:2:0). Royalty free.
    Av1,
    /// H.265. Subject to patent royalties.
    Hevc,
    /// VP9, profile 0 (4:2:0) or 1 (4:4:4). Royalty free.
    Vp9,
}

/// How the pixels of a frame are laid out in memory: four bytes each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Blue, green, red, then a byte that is not looked at (alpha or padding): DRM's
    /// `XRGB8888` and `ARGB8888`.
    Bgrx,
    /// Red, green, blue, then a byte that is not looked at: DRM's `XBGR8888` and `ABGR8888`.
    Rgbx,
}

/// A frame to encode: the desktop as it is now.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    /// The rows, from the top: `stride` bytes each, of which the first `4 * width` are
    /// pixels (the last row may stop after its pixels).
    pub pixels: &'a [u8],
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    /// The rows go from the bottom of the picture, as OpenGL keeps them: the first row of
    /// `pixels` is its last. The picture is encoded the right way up.
    pub bottom_up: bool,
}

/// What to encode to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub codec: Codec,
    /// 4:4:4 instead of 4:2:0: the colours at full resolution, for sharp coloured text.
    pub full_chroma: bool,
    /// 10 bits per component instead of 8.
    pub ten_bits: bool,
    /// The bitrate to start at, in bit/s: see [`VideoEncoder::set_bitrate`].
    pub bitrate: u32,
    /// The highest bitrate the stream will be set to, in bit/s, when higher than `bitrate`:
    /// the stream says, from its start, what a decoder must be able to take.
    pub max_bitrate: u32,
    /// The most frames encoded in a second: what the stream says a decoder must be able to
    /// take, and what the rate control spreads the bitrate over.
    pub framerate: u32,
    /// Variable bitrate (VBR) instead of constant (CBR): the bitrate is the maximum, and the
    /// driver adds no filler data. Intel's CBR pads every frame up to bitrate / frame rate,
    /// even a frame of an unchanged screen.
    pub variable_bitrate: bool,
}

impl Settings {
    /// 4:2:0, 8 bits, up to 60 frames a second.
    pub fn new(codec: Codec, bitrate: u32) -> Self {
        Self {
            codec,
            full_chroma: false,
            ten_bits: false,
            bitrate,
            max_bitrate: bitrate,
            framerate: 60,
            variable_bitrate: false,
        }
    }
}

/// An encoded frame.
#[derive(Debug, Clone)]
pub struct Packet {
    /// The frame in the codec's stream format: for AV1, a temporal unit of OBUs with their
    /// sizes (the low overhead format of the AV1 specification, 5.2), with the sequence
    /// header before a key frame; for HEVC, an access unit as a byte stream (H.265 annex B),
    /// with the parameter sets before a keyframe; for VP9, a frame.
    pub data: Vec<u8>,
    /// A frame that needs no other to be decoded.
    pub keyframe: bool,
}

/// An encoder of one video stream, whatever does the work.
pub trait VideoEncoder {
    /// Encode a frame. It is a keyframe when `keyframe` asks for one, and when it has to be:
    /// the first frame, the first of another size or format, the one after a failure.
    fn encode(&mut self, frame: &Frame<'_>, keyframe: bool) -> Result<Packet>;

    /// Change the bitrate, in bit/s, from the next frame on, without a keyframe. It should
    /// stay within the `max_bitrate` of the settings.
    fn set_bitrate(&mut self, bitrate: u32) -> Result<()>;

    /// The caller dropped a frame instead of encoding it: for the encoders whose rate control
    /// spreads the bitrate over a count of frames, it still counts. Nothing for those that
    /// follow the frames' times.
    fn skip_frame(&mut self) {}
}
