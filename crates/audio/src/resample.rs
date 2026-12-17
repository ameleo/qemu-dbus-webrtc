// SPDX-License-Identifier: MPL-2.0

//! A stream of interleaved samples from one rate to another, in pieces of any length, with
//! rubato's FFT resampler. The same rate goes through untouched.

use anyhow::{Result, anyhow};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler as _};

/// The frames the resampler takes at once: 10 ms at 48 kHz.
const CHUNK: usize = 480;

/// The most frames either side of the resampler's FFT may span. Rubato sizes it from the rates'
/// ratio, not from `CHUNK`: two rates with a small common divisor make it as long as the rates
/// themselves (47999 Hz to 48 kHz: a second), and a rate near 2³² Hz would take tens of
/// gigabytes. 65536 takes every rate below it, and the common ones above.
const MAX_FFT_FRAMES: u64 = 1 << 16;

/// The frames on each side of the FFT rubato's `Fft::new` builds for these rates (neither 0),
/// as rubato 5.1 computes them (`synchro.rs`, `new_custom`, with `FixedSync::Input` and the
/// sub chunks `new` picks).
fn fft_frames(from: u32, to: u32) -> (u64, u64) {
    let (from, to) = (u64::from(from), u64::from(to));
    let gcd = {
        let (mut a, mut b) = (from, to);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    };
    let sub_chunks = (CHUNK / 256).max(1) as u64;
    let chunks = (CHUNK as u64 / sub_chunks).div_ceil(from / gcd).max(1);
    (chunks * from / gcd, chunks * to / gcd)
}

pub struct Resampler {
    /// `None` when the rates are the same.
    fft: Option<Fft<f32>>,
    channels: usize,
    /// Samples not resampled yet: less than a chunk.
    pending: Vec<f32>,
}

impl Resampler {
    pub fn new(from: u32, to: u32, channels: usize) -> Result<Self> {
        let fft = if from == to {
            None
        } else {
            if from == 0 || to == 0 {
                return Err(anyhow!("resampler from {from} to {to} Hz: no rate"));
            }
            let (frames_in, frames_out) = fft_frames(from, to);
            if frames_in.max(frames_out) > MAX_FFT_FRAMES {
                return Err(anyhow!(
                    "resampler from {from} to {to} Hz: an FFT of {frames_in} to {frames_out} \
                     frames, beyond {MAX_FFT_FRAMES}"
                ));
            }
            Some(
                Fft::<f32>::new(
                    from as usize,
                    to as usize,
                    CHUNK,
                    channels.max(1),
                    FixedSync::Input,
                )
                .map_err(|e| anyhow!("resampler from {from} to {to} Hz: {e}"))?,
            )
        };
        Ok(Self {
            fft,
            channels: channels.max(1),
            pending: Vec::new(),
        })
    }

    /// Resample `samples`, interleaved: what comes out is what whole chunks gave so far; the
    /// rest waits for the next samples.
    pub fn process(&mut self, samples: &[f32]) -> Vec<f32> {
        let Some(fft) = &mut self.fft else {
            return samples.to_vec();
        };
        self.pending.extend_from_slice(samples);
        let mut out = Vec::new();
        loop {
            let needed = fft.input_frames_next();
            if self.pending.len() < needed * self.channels {
                break;
            }
            let capacity = fft.output_frames_max();
            let mut output = vec![0.0; capacity * self.channels];
            let input = InterleavedSlice::new(&self.pending, self.channels, needed)
                .expect("the samples of `needed` frames");
            let mut output_adapter =
                InterleavedSlice::new_mut(&mut output, self.channels, capacity)
                    .expect("room for the most frames out");
            match fft.process_into_buffer(&input, &mut output_adapter, None) {
                Ok((used, written)) => {
                    self.pending.drain(..used * self.channels);
                    out.extend_from_slice(&output[..written * self.channels]);
                }
                Err(_) => {
                    // Cannot happen with buffers of these sizes; never loop on it.
                    self.pending.clear();
                    break;
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second at 48 kHz comes out as about a second at 44.1 kHz, a tone kept.
    #[test]
    fn rates_change() {
        let mut resampler = Resampler::new(48_000, 44_100, 1).unwrap();
        let tone: Vec<f32> = (0..48_000)
            .map(|i| (i as f32 * 1000.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5)
            .collect();
        // In pieces of 441 samples, as QEMU might give them.
        let out: Vec<f32> = tone
            .chunks(441)
            .flat_map(|c| resampler.process(c))
            .collect();
        // All but the last chunk's worth.
        assert!((43_000..=44_100).contains(&out.len()), "{}", out.len());
        // The tone's power (0.5²/2) is kept, past the resampler's start.
        let tail = &out[out.len() / 2..];
        let power = tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32;
        assert!((0.11..0.14).contains(&power), "power {power}");
        // The same rate goes through untouched.
        let mut same = Resampler::new(48_000, 48_000, 2).unwrap();
        assert_eq!(same.process(&[0.1, 0.2]), [0.1, 0.2]);
    }

    /// The FFT's size follows the rates' ratio: bounded, and as rubato computes it.
    #[test]
    fn the_fft_is_bounded() {
        assert_eq!(fft_frames(48_000, 44_100), (480, 441));
        assert_eq!(fft_frames(44_100, 48_000), (588, 640));
        assert_eq!(fft_frames(47_999, 48_000), (47_999, 48_000));
        for rate in [
            8_000, 11_025, 16_000, 22_050, 44_100, 65_535, 96_000, 192_000, 384_000,
        ] {
            assert!(Resampler::new(rate, 48_000, 2).is_ok(), "{rate}");
            assert!(Resampler::new(48_000, rate, 2).is_ok(), "{rate}");
        }
        // A prime rate near 2³²: refused before anything is allocated.
        assert!(Resampler::new(4_294_967_291, 48_000, 2).is_err());
        assert!(Resampler::new(48_000, 4_294_967_291, 2).is_err());
        assert!(Resampler::new(65_537, 48_000, 2).is_err());
        assert!(Resampler::new(0, 48_000, 2).is_err());
        assert!(Resampler::new(48_000, 0, 2).is_err());
    }
}
