// SPDX-License-Identifier: MPL-2.0

//! Every message a client sends, decoded as the server decodes it: the signalling (before the
//! client is authenticated), then the data channels' input, control, clipboard, camera, drive
//! and printer messages. Whatever the bytes, decoding must not panic; a message that decodes
//! comes back the same once encoded and decoded again.
//!
//! ```
//! cargo +nightly fuzz run client_messages
//! ```

#![no_main]

use libfuzzer_sys::fuzz_target;
use qdw_protocol::Message;
use qdw_protocol::v1::{
    CameraMessage, ClientMessage, ClipboardFileList, ClipboardMessage, ControlMessage,
    DriveMessage, Input, PrinterMessage,
};

/// `bytes` decoded as an `M`; when it decodes, its encoding decodes to the same message.
fn check<M: Message + Default + PartialEq + std::fmt::Debug>(bytes: &[u8]) {
    if let Ok(message) = M::decode(bytes) {
        let again =
            M::decode(message.encode_to_vec().as_slice()).expect("an encoded message decodes");
        assert_eq!(message, again);
    }
}

fuzz_target!(|data: &[u8]| {
    // The first byte picks the channel, as the server knows it by where the bytes came from.
    let Some((&channel, bytes)) = data.split_first() else {
        return;
    };
    match channel % 8 {
        0 => check::<ClientMessage>(bytes),
        1 => check::<Input>(bytes),
        2 => check::<ControlMessage>(bytes),
        3 => check::<ClipboardMessage>(bytes),
        4 => check::<ClipboardFileList>(bytes),
        5 => check::<CameraMessage>(bytes),
        6 => check::<DriveMessage>(bytes),
        _ => check::<PrinterMessage>(bytes),
    }
});
