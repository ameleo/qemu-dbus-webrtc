// SPDX-License-Identifier: MPL-2.0

//! The reassembly of the drive and printer messages a client sends in fragments: any sequence
//! of data channel messages must not panic, nor hold more than the message type's maximum
//! (the reassembler drops what goes past it). A message cut in fragments by
//! `fragment::encode` comes back whole.
//!
//! ```
//! cargo +nightly fuzz run fragments
//! ```

#![no_main]

use libfuzzer_sys::fuzz_target;
use qdw_protocol::fragment::{Fragmented, Reassembler, encode};
use qdw_protocol::v1::{DriveMessage, PrinterMessage};

/// The data channel messages of `data`: each behind a little-endian 16-bit length.
fn messages(mut data: &[u8]) -> Vec<&[u8]> {
    let mut messages = Vec::new();
    while let [low, high, rest @ ..] = data {
        let length = usize::from(u16::from_le_bytes([*low, *high])).min(rest.len());
        messages.push(&rest[..length]);
        data = &rest[length..];
    }
    messages
}

fn check<M: Fragmented + Clone + PartialEq + std::fmt::Debug>(data: &[u8]) {
    let mut reassembler = Reassembler::<M>::default();
    for message in messages(data) {
        if let Ok(Some(whole)) = reassembler.push(message) {
            assert!(whole.encoded_len() <= M::MAX.max(qdw_protocol::MAX_CHUNK) + 64);
        }
    }
    // A whole message (not itself a fragment), cut and put back together.
    if let Ok(message) = M::decode(data)
        && message.encoded_len() <= M::MAX
        && message.clone().into_fragment().is_err()
    {
        let mut reassembler = Reassembler::<M>::default();
        let mut whole = None;
        for part in encode(&message) {
            assert!(whole.is_none(), "a message before its last fragment");
            whole = reassembler.push(&part).expect("a fragment of ours");
        }
        assert_eq!(whole.as_ref(), Some(&message));
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&kind, data)) = data.split_first() else {
        return;
    };
    if kind % 2 == 0 {
        check::<DriveMessage>(data);
    } else {
        check::<PrinterMessage>(data);
    }
});
