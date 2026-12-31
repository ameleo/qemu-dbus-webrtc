// SPDX-License-Identifier: MPL-2.0

//! The screens the guest turned off. The viewers keep the last picture they got, so one is sent
//! black: a user, or whoever passes by, does not see a desktop that the guest hides.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long a screen is off before it is shown black. A mode change turns it off for a moment
/// too, which must not flash.
const BLACK_AFTER: Duration = Duration::from_millis(500);

/// The screens off that are not shown black yet, by console.
#[derive(Default)]
pub struct Off(HashMap<u32, Pending>);

struct Pending {
    since: Instant,
    size: (u32, u32),
}

impl Off {
    /// The guest turned `console` off at `now`; its screen was of `size`.
    pub fn turned_off(&mut self, console: u32, size: (u32, u32), now: Instant) {
        self.0
            .entry(console)
            .or_insert(Pending { since: now, size });
    }

    /// `console` shows something again.
    pub fn turned_on(&mut self, console: u32) {
        self.0.remove(&console);
    }

    /// How long until the next screen is to be shown black; none if none waits.
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        self.0
            .values()
            .map(|p| (p.since + BLACK_AFTER).saturating_duration_since(now))
            .min()
    }

    /// The screens to show black at `now`, with their sizes: each once.
    pub fn take_due(&mut self, now: Instant) -> Vec<(u32, (u32, u32))> {
        self.0
            .extract_if(|_, p| now.saturating_duration_since(p.since) >= BLACK_AFTER)
            .map(|(console, p)| (console, p.size))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: (u32, u32) = (1920, 1080);

    /// A mode change: off, then on again before the delay. Never black.
    #[test]
    fn a_mode_change_does_not_flash() {
        let start = Instant::now();
        let mut off = Off::default();
        off.turned_off(0, SIZE, start);
        assert!(off.take_due(start + BLACK_AFTER / 2).is_empty());
        off.turned_on(0);
        assert_eq!(off.wait(start), None);
        assert!(off.take_due(start + BLACK_AFTER * 2).is_empty());
    }

    /// A screen that stays off is shown black once, the delay after it went off, however often
    /// QEMU says so (it does twice for each).
    #[test]
    fn a_screen_off_is_black_once() {
        let start = Instant::now();
        let mut off = Off::default();
        off.turned_off(0, SIZE, start);
        off.turned_off(0, SIZE, start + BLACK_AFTER / 2);
        assert_eq!(off.wait(start), Some(BLACK_AFTER));
        assert_eq!(off.wait(start + BLACK_AFTER * 2), Some(Duration::ZERO));
        assert_eq!(off.take_due(start + BLACK_AFTER), [(0, SIZE)]);
        assert!(off.take_due(start + BLACK_AFTER * 2).is_empty());
        assert_eq!(off.wait(start), None);
    }

    /// Each screen has its own delay.
    #[test]
    fn the_screens_wait_apart() {
        let start = Instant::now();
        let later = start + BLACK_AFTER / 2;
        let mut off = Off::default();
        off.turned_off(0, SIZE, start);
        off.turned_off(1, (3440, 1440), later);
        assert_eq!(off.take_due(start + BLACK_AFTER), [(0, SIZE)]);
        assert_eq!(off.wait(start + BLACK_AFTER), Some(BLACK_AFTER / 2));
        assert_eq!(off.take_due(later + BLACK_AFTER), [(1, (3440, 1440))]);
    }
}
