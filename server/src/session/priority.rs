// SPDX-License-Identifier: MPL-2.0

//! What goes first into the session's SCTP association, whose data channels share one send
//! buffer and leave in the order they went in: a pointer update written behind a file copy
//! waits for the copy's bytes, and the copy's traffic, which the bandwidth estimate does not
//! see (it counts RTP only), fills the link the video is sized for.
//!
//! The channels that carry what the user feels at once (the pointer, the control messages,
//! the cameras' control) go as soon as the association takes them. The bulk ones (the
//! clipboard, USB devices, printers and scanners) go only while the association holds little
//! (`BULK_BUFFERED`), and within a budget: what the estimate leaves once the video and the sound
//! took theirs, with a floor so that a transfer always moves.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::transport::Channel;

/// The user's channels, in the order they are given to the association: before any transfer.
pub const USERS: [Channel; 4] = [
    Channel::Pointer,
    Channel::Control,
    Channel::Input,
    Channel::Camera,
];

/// The channels that carry transfers, which give way to the user's channels and the media:
/// taken in turn, so that one long transfer does not hold the others.
pub const BULK: [Channel; 3] = [Channel::Clipboard, Channel::Ipp, Channel::Usb];

/// Whether a channel carries transfers.
pub fn bulk(channel: Channel) -> bool {
    BULK.contains(&channel)
}

/// The most the association holds for a bulk message to go in: what a message of the user's
/// channels may find ahead of it. A bulk message is at most one data channel message (about
/// 64 KiB), so at worst some 128 KiB are ahead, a few milliseconds of a fast link.
pub const BULK_BUFFERED: usize = 64 * 1024;

/// The share of the estimate the media and the transfers take together: the rest is room for
/// what goes beyond the budgets (retransmissions, the encoder over its target).
const SHARE: f64 = 0.9;

/// What the transfers have at least, in bytes per second (1 Mbit/s).
const FLOOR: f64 = 1_000_000.0 / 8.0;

/// The span the media's own rate is measured over.
const WINDOW: Duration = Duration::from_secs(1);

/// The burst the budget allows, as time at its rate: a transfer resuming after a pause does
/// not go at once with all it saved. Short: the association sends what it is given at the
/// link's speed, outside the pacer, and a burst delays the video's packets behind it, which the
/// estimate takes for a queue.
const BURST: Duration = Duration::from_millis(10);

/// The transfers' budget: a token bucket filled at what the estimate leaves of the media's
/// measured rate.
#[derive(Debug)]
pub struct Budget {
    /// Bytes the transfers may send now; below 0, owed by the last message.
    tokens: f64,
    filled: Instant,
    /// The media written over the last `WINDOW`: when, how many bytes.
    media: VecDeque<(Instant, u64)>,
    media_bytes: u64,
}

impl Budget {
    pub fn new(now: Instant) -> Self {
        Self {
            tokens: 0.0,
            filled: now,
            media: VecDeque::new(),
            media_bytes: 0,
        }
    }

    /// The video or the sound wrote `bytes`.
    pub fn media(&mut self, now: Instant, bytes: usize) {
        self.media.push_back((now, bytes as u64));
        self.media_bytes += bytes as u64;
        self.forget(now);
    }

    fn forget(&mut self, now: Instant) {
        while let Some(&(at, bytes)) = self.media.front() {
            if now.duration_since(at) <= WINDOW {
                break;
            }
            self.media.pop_front();
            self.media_bytes -= bytes;
        }
    }

    /// The transfers' rate, in bytes per second, for an estimate of `estimate` kbit/s.
    pub fn rate(&mut self, now: Instant, estimate: u32) -> f64 {
        self.forget(now);
        let total = f64::from(estimate) * 1000.0 / 8.0 * SHARE;
        let media = self.media_bytes as f64 / WINDOW.as_secs_f64();
        (total - media).max(FLOOR)
    }

    /// Fill the bucket up to `now`.
    pub fn fill(&mut self, now: Instant, estimate: u32) {
        let rate = self.rate(now, estimate);
        let elapsed = now.saturating_duration_since(self.filled).as_secs_f64();
        self.filled = now;
        self.tokens = (self.tokens + rate * elapsed).min(rate * BURST.as_secs_f64());
    }

    /// Whether a transfer may send now.
    pub fn open(&self) -> bool {
        self.tokens >= 0.0
    }

    /// A transfer sent `bytes`: owed if more than the bucket held.
    pub fn take(&mut self, bytes: usize) {
        self.tokens -= bytes as f64;
    }

    /// When the bucket opens again, if it is closed.
    pub fn opens_at(&mut self, now: Instant, estimate: u32) -> Option<Instant> {
        if self.open() {
            return None;
        }
        let rate = self.rate(now, estimate);
        Some(self.filled + Duration::from_secs_f64(-self.tokens / rate))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// What the media leave goes to the transfers, at least the floor.
    #[test]
    fn the_transfers_have_what_the_media_leave() {
        let start = Instant::now();
        let mut budget = Budget::new(start);
        // 20 Mbit/s estimated, nothing else: 90 %, 2.25 MB/s.
        assert_eq!(budget.rate(start, 20_000), 2_250_000.0);
        // 16 Mbit/s of video over the last second: 2 Mbit/s left.
        for i in 0..100 {
            budget.media(start + i * 10 * MS, 20_000);
        }
        let now = start + 999 * MS;
        assert_eq!(budget.rate(now, 20_000), 250_000.0);
        // More video than the estimate leaves: the floor.
        assert_eq!(budget.rate(now, 15_000), FLOOR);
        // A second later, the video stopped: all is the transfers' again.
        assert_eq!(budget.rate(now + 1100 * MS, 20_000), 2_250_000.0);
    }

    /// The bucket fills at the rate, up to a burst, and a message may overdraw it.
    #[test]
    fn the_bucket_paces_the_transfers() {
        let start = Instant::now();
        let mut budget = Budget::new(start);
        // 8 Mbit/s estimated: 0.9 MB/s, a burst of 9 kB.
        budget.fill(start + 5 * MS, 8_000);
        assert!((budget.tokens - 4_500.0).abs() < 1.0);
        budget.fill(start + 10_000 * MS, 8_000);
        assert!((budget.tokens - 9_000.0).abs() < 1.0);
        assert!(budget.open());
        budget.take(24_000);
        assert!(!budget.open());
        // 15 kB owed at 0.9 MB/s: open again in about 16.7 ms.
        let at = budget.opens_at(start + 10_000 * MS, 8_000).unwrap();
        let wait = at.duration_since(start + 10_000 * MS);
        assert!(wait > 16 * MS && wait < 17 * MS, "{wait:?}");
        budget.fill(at, 8_000);
        assert!(budget.open());
    }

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
