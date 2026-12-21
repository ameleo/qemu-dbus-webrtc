// SPDX-License-Identifier: MPL-2.0

//! What goes first into the session's SCTP association, whose data channels share one send
//! buffer and leave in the order they went in: a pointer update written behind a file copy
//! waits for the copy's bytes.
//!
//! The channels that carry what the user feels at once (the pointer, the control messages,
//! the cameras' control) go as soon as the association takes them. The bulk ones (the
//! clipboard, USB devices, printers and scanners) go only while the association holds little
//! (`Bulk`), in turn; past that, SCTP's own congestion control paces them.
//!
//! How little is what the association drains in `BULK_DELAY`, as measured while the bulk
//! channels wait for room, between `BULK_FLOOR` and `BULK_CEILING`: about what a message of
//! the user's channels finds ahead of it, plus one bulk message, the limit following a change
//! of the link a few measurements late. A fixed 64 KiB held a copy to a USB disk near 12 MB/s on
//! a LAN, a client acknowledging in bursts every few milliseconds; 1 MiB let it go at 17 MB/s
//! (measured), but would hold the pointer for most of a second behind a copy on a 10 Mbit/s
//! link.
//!
//! They are not held to the bandwidth estimate, which counts RTP only: on a still screen the
//! media send little, and the estimate, cut to 0.85 times the media's received rate at the
//! first delay increase, falls to its floor and stays there. Held to it, a copy to a USB disk
//! went at some 0.4 MB/s on a LAN; without, at 5 MB/s, and the video lost fewer frames during
//! it (measured).

use std::time::{Duration, Instant};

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

/// The least the association may hold for a bulk message to go in, whatever it drains. A bulk
/// message is at most one data channel message (about 64 KiB), so at worst some 128 KiB are
/// ahead, a few milliseconds of a fast link.
pub const BULK_FLOOR: usize = 64 * 1024;

/// The most the association may hold for a bulk message to go in, whatever it drains.
pub const BULK_CEILING: usize = 1024 * 1024;

/// How long a message of the user's channels should wait behind the bulk ones, at the rate
/// the association drains: a target, not a bound (see `Bulk`), and the floor holds below some
/// 13 Mbit/s.
pub const BULK_DELAY: Duration = Duration::from_millis(40);

/// How long each measurement of the drain lasts.
const WINDOW: Duration = Duration::from_millis(50);

/// What the association may hold for a bulk message to go in: what it drains in
/// `BULK_DELAY`, between `BULK_FLOOR` and `BULK_CEILING`.
///
/// The drain is what the association held at the start of a measurement, plus what went in
/// since, less what it holds at its end: the bytes the client acknowledged. It tells the link
/// only while the bulk channels wait for room; otherwise it tells what they had to send, and
/// may only raise what is known.
pub struct Bulk {
    /// The start of the measurement, and what the association held then.
    since: Instant,
    held: usize,
    /// What went into the association since, all channels together.
    written: usize,
    /// Whether a bulk message waited for room since.
    waited: bool,
    /// The drain, in bytes a second.
    rate: f64,
}

impl Bulk {
    pub fn new(now: Instant) -> Self {
        Self {
            since: now,
            held: 0,
            written: 0,
            waited: false,
            rate: 0.0,
        }
    }

    /// `bytes` went into the association, on any channel.
    pub fn wrote(&mut self, bytes: usize) {
        self.written += bytes;
    }

    /// Whether a bulk message may go in, the association holding `held`.
    pub fn room(&mut self, now: Instant, held: usize) -> bool {
        let elapsed = now.saturating_duration_since(self.since);
        if elapsed >= WINDOW {
            let drained = (self.held + self.written).saturating_sub(held);
            let rate = drained as f64 / elapsed.as_secs_f64();
            // Averaged over a few measurements: a client that stops acknowledging for one does
            // not bring the limit down to its floor.
            self.rate = if self.waited {
                self.rate + (rate - self.rate) / 4.0
            } else {
                self.rate.max(rate)
            };
            *self = Self {
                since: now,
                held,
                written: 0,
                waited: false,
                rate: self.rate,
            };
        }
        let room = held < self.limit();
        self.waited |= !room;
        room
    }

    /// What the association may hold for a bulk message to go in.
    pub fn limit(&self) -> usize {
        let limit = self.rate * BULK_DELAY.as_secs_f64();
        (limit as usize).clamp(BULK_FLOOR, BULK_CEILING)
    }
}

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

    /// What a test's association holds, and when.
    struct Link {
        bulk: Bulk,
        now: Instant,
        held: usize,
    }

    /// Drive `link` for `windows` measurements while the client acknowledges up to `drain`
    /// bytes a second, the senders writing `send` bytes a second or, if `None`, keeping the
    /// association at the limit.
    fn drive(link: &mut Link, drain: f64, send: Option<f64>, windows: u32) {
        let step = Duration::from_millis(1);
        let Link { bulk, now, held } = link;
        for _ in 0..windows * 50 {
            *now += step;
            *held = held.saturating_sub((drain * step.as_secs_f64()) as usize);
            match send {
                None => {
                    while bulk.room(*now, *held) {
                        bulk.wrote(16 * 1024);
                        *held += 16 * 1024;
                    }
                }
                Some(send) => {
                    let bytes = (send * step.as_secs_f64()) as usize;
                    bulk.wrote(bytes);
                    *held += bytes;
                    bulk.room(*now, *held);
                }
            }
        }
    }

    /// Nothing measured yet: the floor.
    #[test]
    fn the_limit_starts_at_the_floor() {
        let now = Instant::now();
        let mut bulk = Bulk::new(now);
        assert_eq!(bulk.limit(), BULK_FLOOR);
        assert!(bulk.room(now, BULK_FLOOR - 1));
        assert!(!bulk.room(now, BULK_FLOOR));
    }

    /// A fast drain while the bulk channels wait raises the limit to what drains in
    /// `BULK_DELAY`, to the ceiling at most.
    #[test]
    fn the_limit_follows_the_drain_while_waiting() {
        let now = Instant::now();
        let mut link = Link {
            bulk: Bulk::new(now),
            now,
            held: 0,
        };
        // 17 MB/s: some 680 KB in 40 ms.
        drive(&mut link, 17e6, None, 40);
        let limit = link.bulk.limit();
        assert!((600_000..760_000).contains(&limit), "{limit}");
        drive(&mut link, 200e6, None, 40);
        assert_eq!(link.bulk.limit(), BULK_CEILING);
    }

    /// A slow drain while the bulk channels wait brings the limit back to the floor.
    #[test]
    fn a_slower_drain_lowers_the_limit() {
        let now = Instant::now();
        let mut link = Link {
            bulk: Bulk::new(now),
            now,
            held: 0,
        };
        drive(&mut link, 17e6, None, 40);
        drive(&mut link, 1e6, None, 40);
        assert_eq!(link.bulk.limit(), BULK_FLOOR);
    }

    /// Senders with little to send, on a link that drains it at once, tell what they send, not
    /// the link: the limit does not fall. The measurement across the end of a transfer, which
    /// waited for room and then drained what was held, may lower it once.
    #[test]
    fn little_to_send_keeps_the_limit() {
        let now = Instant::now();
        let mut link = Link {
            bulk: Bulk::new(now),
            now,
            held: 0,
        };
        drive(&mut link, 17e6, None, 40);
        let before = link.bulk.limit();
        drive(&mut link, 17e6, Some(1e5), 2);
        let limit = link.bulk.limit();
        assert!(limit * 4 >= before * 3, "{limit} after {before}");
        drive(&mut link, 17e6, Some(1e5), 40);
        assert_eq!(link.bulk.limit(), limit);
    }
}
