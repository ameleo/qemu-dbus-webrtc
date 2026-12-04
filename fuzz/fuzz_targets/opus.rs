// SPDX-License-Identifier: MPL-2.0

//! The Opus packets of a client's microphone, decoded by libopus through the server's
//! decoder: whatever the bytes, it must not panic nor write past its buffer.
//!
//! ```
//! cargo +nightly fuzz run opus
//! ```

#![no_main]

use libfuzzer_sys::fuzz_target;
use qdw_audio::Decoder;

fuzz_target!(|data: &[u8]| {
    let mut decoder = Decoder::new().expect("a decoder");
    // Several packets in a row, as a stream: the decoder keeps state between them.
    for packet in data.split(|&b| b == 0xff) {
        let _ = decoder.decode(packet);
    }
});
