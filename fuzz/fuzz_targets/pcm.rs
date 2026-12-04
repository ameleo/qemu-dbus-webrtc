// SPDX-License-Identifier: MPL-2.0

//! The guest's sound in the sample format QEMU describes, which the guest chooses: whatever
//! the format and the bytes, the conversions must not panic, give whole frames, and keep the
//! samples in [-1, 1].
//!
//! ```
//! cargo +nightly fuzz run pcm
//! ```

#![no_main]

use libfuzzer_sys::fuzz_target;
use qdw_audio::Pcm;
use qdw_audio::pcm::{from_stereo, to_stereo};

fuzz_target!(|data: &[u8]| {
    let [bits, flags, channels, bytes @ ..] = data else {
        return;
    };
    let pcm = Pcm {
        bits: *bits,
        signed: flags & 1 != 0,
        float: flags & 2 != 0,
        big_endian: flags & 4 != 0,
        rate: 48_000,
        channels: *channels,
    };
    let samples = pcm.to_float(bytes);
    if pcm.is_supported() {
        let frame = pcm.frame_bytes();
        assert_eq!(
            samples.len(),
            bytes.len() / frame * usize::from(pcm.channels)
        );
        // Floats are the guest's own: NaN or out of range pass through; the integers do not.
        if !pcm.float {
            assert!(samples.iter().all(|s| (-1.0..=1.0).contains(s)));
        }
        assert_eq!(
            pcm.from_float(&samples).len(),
            samples.len() / usize::from(pcm.channels) * frame
        );
        let channels = usize::from(pcm.channels);
        let stereo = to_stereo(&samples, channels);
        assert_eq!(stereo.len(), samples.len() / channels * 2);
        assert_eq!(from_stereo(&stereo, channels).len(), samples.len());
    } else {
        assert!(samples.is_empty());
    }
});
