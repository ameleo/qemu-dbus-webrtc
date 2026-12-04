// SPDX-License-Identifier: MPL-2.0

//! Low-latency video encoding of a desktop on the CPU, for hosts without a GPU that encodes:
//! VP9 in 4:2:0 and 4:4:4, 8 bits, with libvpx. It takes the same frames and gives the same
//! packets as the GPUs' encoders, and follows the real frame rate.
//!
//! libvpx is the one C codec library here: VP9 has no encoder in Rust fit for real time, and
//! the GPUs that encode it are few. Nothing else is to come in this crate's place (no x264,
//! no FFmpeg).

mod vpx;
mod yuv;

pub use qdw_video::{Codec, Error, Frame, Packet, PixelFormat, Result, Settings, VideoEncoder};

/// An encoder of one video stream on the CPU: VP9, with libvpx.
pub struct CpuEncoder {
    settings: Settings,
    encoder: Option<vpx::Vpx>,
}

impl CpuEncoder {
    pub fn new(settings: Settings) -> Result<Self> {
        if settings.codec != Codec::Vp9 {
            return Err(Error::Unsupported(format!(
                "{:?} on the CPU: VP9 only",
                settings.codec
            )));
        }
        if settings.bitrate == 0 {
            return Err(Error::Unsupported("no bitrate".into()));
        }
        Ok(Self {
            settings,
            encoder: None,
        })
    }
}

impl VideoEncoder for CpuEncoder {
    fn encode(&mut self, frame: &Frame<'_>, keyframe: bool) -> Result<Packet> {
        if frame.width == 0 || frame.height == 0 {
            return Err(Error::Frame("no pixels".into()));
        }
        let needed = frame.stride * (frame.height as usize - 1) + frame.width as usize * 4;
        if frame.stride < frame.width as usize * 4 || frame.pixels.len() < needed {
            return Err(Error::Frame(format!(
                "{} bytes of pixels in rows of {}, for {}x{}",
                frame.pixels.len(),
                frame.stride,
                frame.width,
                frame.height
            )));
        }
        let new = self
            .encoder
            .as_ref()
            .is_none_or(|encoder| !encoder.takes(frame.width, frame.height));
        if new {
            self.encoder = None;
            self.encoder = Some(vpx::Vpx::new(&self.settings, frame.width, frame.height)?);
        }
        let encoder = self.encoder.as_mut().expect("an encoder was just made");
        match encoder.encode(frame, keyframe || new) {
            Ok(packet) => Ok(packet),
            Err(error) => {
                // The next frame starts again, with a keyframe.
                self.encoder = None;
                Err(error)
            }
        }
    }

    fn set_bitrate(&mut self, bitrate: u32) -> Result<()> {
        self.settings.bitrate = bitrate.max(1);
        match &mut self.encoder {
            Some(encoder) => encoder.set_bitrate(self.settings.bitrate),
            None => Ok(()),
        }
    }

    // libvpx spreads its bitrate by the frames' times, not their count: a skipped frame is
    // nothing to tell it.
}
