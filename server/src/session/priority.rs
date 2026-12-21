// SPDX-License-Identifier: MPL-2.0

//! What goes first into the session's SCTP association, whose data channels share one send
//! buffer and leave in the order they went in: a pointer update written behind a file copy
//! waits for the copy's bytes.
//!
//! The channels that carry what the user feels at once (the pointer, the control messages,
//! the cameras' control) go as soon as the association takes them. The bulk ones (the
//! clipboard, USB devices, printers and scanners) go only while the association holds little
//! (`BULK_BUFFERED`), in turn; past that, SCTP's own congestion control paces them.
//!
//! They are not held to the bandwidth estimate, which counts RTP only: on a still screen the
//! media send little, and the estimate, cut to 0.85 times the media's received rate at the
//! first delay increase, falls to its floor and stays there. Held to it, a copy to a USB disk
//! went at some 0.4 MB/s on a LAN; without, at 5 MB/s, and the video lost fewer frames during
//! it (measured).

use super::transport::Channel;

/// The user's channels, in the order they are given to the association: before any transfer.
pub const USERS: [Channel; 4] = [
    Channel::Pointer,
    Channel::Control,
    Channel::Input,
    Channel::Camera,
];

/// The channels that carry transfers, which give way to the user's channels: taken in turn, so that one long transfer does not hold the others.
pub const BULK: [Channel; 3] = [Channel::Clipboard, Channel::Ipp, Channel::Usb];

/// The most the association holds for a bulk message to go in: what a message of the user's
/// channels may find ahead of it. A bulk message is at most one data channel message (about
/// 64 KiB), so at worst some 128 KiB are ahead, a few milliseconds of a fast link.
pub const BULK_BUFFERED: usize = 64 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    /// Every channel is the user's or a transfer's, not both.
    #[test]
    fn each_channel_has_its_class() {
        assert_eq!(USERS.len() + BULK.len(), Channel::ALL.len());
        assert!(
            Channel::ALL
                .iter()
                .all(|c| USERS.contains(c) != BULK.contains(c))
        );
    }
}
