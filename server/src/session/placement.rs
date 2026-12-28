// SPDX-License-Identifier: MPL-2.0

//! Where the absolute position of QEMU's tablet lands on the guest's screens, given over the
//! device's whole range (`SetAbsPositionIn`).
//!
//! A guest spreads an absolute pointing device over its desktop as it lays its screens out,
//! which the host does not see. So the server starts from a likely layout, and corrects it from
//! where the guest then draws its pointer.
//!
//! The layout the user's client asked for comes first: the guest was given it, and Windows
//! keeps the one the user made for these monitors. It only counts for the screens the guest
//! shows, at the sizes asked, that touch each other without overlapping, as a guest has them.
//! Otherwise, the layout guests make on their own: the screens side by side in the order of
//! their heads, tops aligned, at their size in pixels. KWin does so for screens it never saw
//! (`generateConfig`), at scale 1 for the 96 dpi the server gives the screens; Mutter as well
//! (its linear configuration). The guest's position of a device value `v` from 0 to
//! [`ABS_MAX`] is then `v * size / (ABS_MAX + 1)` across the whole desktop, as libinput scales
//! it.
//!
//! The correction: virtio-gpu tells where the guest draws its pointer, on which screen
//! (`MouseSet`). A while after a move, with no other since, where the guest last set it after
//! the move is where the move landed: a sample. A screen's pointer the guest no longer sets
//! keeps showing where it was left, so a report from before the move is none. Each screen's samples give it its own linear map from the device's values to its
//! pixels, both ways: its place in the guest's desktop, whatever the user arranged, and its
//! scale. A screen of which the guest drew no pointer yet keeps the layout of guests, unless a
//! screen known from its samples takes the position there: Windows spreads the device over its
//! primary screen alone, without a filter driver that marks its moves for the whole desktop,
//! and the others are then out of its reach.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The largest value of QEMU's absolute pointing device, each way (`INPUT_EVENT_ABS_MAX` in QEMU's
/// `include/ui/input.h`).
pub const ABS_MAX: u16 = 0x7FFF;

/// The device's values, each way: `ABS_MAX + 1`.
const RANGE: f64 = ABS_MAX as f64 + 1.0;
/// How long after a move, with no other since, the guest drew its pointer where it landed:
/// virtio-gpu reports it a few milliseconds after the move (4 ms median, 10 ms at the 90th
/// percentile, measured with KWin).
const SETTLED: Duration = Duration::from_millis(40);
/// How far from the pixel a move was for it may land, each way, for the maps to hold: whole
/// pixels both ways, and the pointer a pixel short of the edge it was sent to. Farther, or on
/// another screen, the maps are wrong (the user arranged the guest's screens, or the scale is
/// not learned yet): they start over from where it landed.
const LANDED: i64 = 3;
/// How far out of the device's range, in pixels, a screen's edge is still taken for its end.
const EDGE: f64 = 2.0;
/// Samples kept by screen.
const SAMPLES: usize = 16;
/// How far apart the samples' values must be, each way, to give a scale: about 6 % of the
/// range. Closer, the scale stays and only the place is taken from them.
const SPREAD: f64 = 2000.0;
/// How far the samples' scale must be from the one held to replace it. Samples are whole
/// pixels: a scale from two of them some hundred pixels apart is off by about a percent, a few
/// pixels across a screen. A guest at another scale is off by far more: a fifth at 125 %,
/// over a third for Windows on the first of two screens.
const RESCALE: f64 = 0.05;

/// How far a learned map may put its screen out of the device's range, each way, as a share of
/// the screen's size: a scale fitted from whole pixels is about a percent off. Farther, the
/// samples are not of where the guest has the screen: a screen is within the desktop the
/// device spans.
const SLACK: f64 = 0.02;

/// A linear map, one way, from the device's values to a screen's pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Axis {
    /// Pixels by value.
    scale: f64,
    /// The pixel of value 0.
    offset: f64,
}

impl Axis {
    /// The value that lands on `pixel`, its middle: none if out of the device's range. A map
    /// learned from whole pixels can put a screen's edge a little out of it: within
    /// [`EDGE`] pixels, the range's end.
    fn value(&self, pixel: u32) -> Option<u16> {
        let value = ((f64::from(pixel) + 0.5 - self.offset) / self.scale).floor();
        let margin = EDGE / self.scale;
        (-margin..RANGE + margin)
            .contains(&value)
            .then(|| value.clamp(0.0, RANGE - 1.0) as u16)
    }

    /// The map through `samples` (value, pixel), the last the newest: least squares if their
    /// values spread and their scale is not `scale`'s, if that scale is within `bounds`; none
    /// if it is not, the samples being of different layouts. Otherwise `scale` kept, through
    /// the newest sample.
    fn fit(samples: &[(f64, f64)], scale: f64, bounds: (f64, f64)) -> Option<Self> {
        let &(newest_v, newest_p) = samples.last()?;
        let n = samples.len() as f64;
        let (low, high) = samples
            .iter()
            .fold((f64::MAX, f64::MIN), |(l, h), &(v, _)| (l.min(v), h.max(v)));
        if high - low >= SPREAD {
            let mean_v = samples.iter().map(|(v, _)| v).sum::<f64>() / n;
            let mean_p = samples.iter().map(|(_, p)| p).sum::<f64>() / n;
            let covariance: f64 = samples
                .iter()
                .map(|(v, p)| (v - mean_v) * (p - mean_p))
                .sum();
            let variance: f64 = samples.iter().map(|(v, _)| (v - mean_v).powi(2)).sum();
            let fitted = covariance / variance;
            if (fitted / scale - 1.0).abs() > RESCALE {
                if !(bounds.0..=bounds.1).contains(&fitted) {
                    return None;
                }
                return Some(Self {
                    scale: fitted,
                    offset: mean_p - fitted * mean_v,
                });
            }
        }
        Some(Self {
            scale,
            offset: newest_p - scale * newest_v,
        })
    }

    /// Whether a screen of `size` pixels this way is within the device's range: the desktop's
    /// pixels go from 0 to the scale times the range, the screen's start at `-offset`.
    fn holds(&self, size: u32) -> bool {
        let slack = f64::max(EDGE, SLACK * f64::from(size));
        let start = -self.offset;
        start >= -slack && start + f64::from(size) <= self.scale * RANGE + slack
    }
}

/// A screen's map, both ways.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Map {
    x: Axis,
    y: Axis,
}

/// Where a move landed: the values sent, the pixel where the guest drew its pointer.
#[derive(Debug, Clone, Copy)]
struct Sample {
    value: (f64, f64),
    pixel: (f64, f64),
}

/// Where the guest draws its pointer: the screen, the pixel of its hot spot, and when the guest
/// set it last.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Seen {
    pub screen: usize,
    pub pixel: (i32, i32),
    pub at: Instant,
}

/// The last move sent, until it gives a sample.
#[derive(Debug, Clone, Copy)]
struct Sent {
    at: Instant,
    value: (u16, u16),
    /// The screen and pixel the move was for.
    target: (usize, (u32, u32)),
}

/// A screen as the user's client asked for it: its place and its size, in pixels.
pub type Asked = ((i32, i32), (u32, u32));

/// The tablet's placement on the guest's screens.
#[derive(Debug, Default)]
pub struct Placement {
    /// Each screen's head and size, by screen; a size of 0 for a screen off.
    screens: Vec<(u32, (u32, u32))>,
    /// The layout the user's client asked for, by screen: empty if it did not.
    asked: Vec<Asked>,
    /// Each screen's map as the client asked for it, or as guests lay screens out.
    guessed: Vec<Option<Map>>,
    /// Each screen's map from its samples, once it has some.
    learned: Vec<Option<Map>>,
    samples: Vec<VecDeque<Sample>>,
    sent: Option<Sent>,
    /// The last move landed off: the next one that does too has the maps start over. One
    /// alone may be the guest's own (an application that moved the pointer meanwhile).
    landed_off: bool,
}

impl Placement {
    /// The screens are these now, by screen: each one's head and size. Their maps start over
    /// when they change. The user's client asked for the layout `asked`: another one with the
    /// same screens leaves what the samples gave, until a move lands off.
    pub fn screens(&mut self, screens: Vec<(u32, (u32, u32))>, asked: Vec<Asked>) {
        if screens == self.screens && asked == self.asked {
            return;
        }
        self.guessed = arrange(&screens, &asked).unwrap_or_else(|| guess(&screens));
        self.asked = asked;
        if screens == self.screens {
            return;
        }
        self.learned = vec![None; screens.len()];
        self.samples = vec![VecDeque::new(); screens.len()];
        self.sent = None;
        self.landed_off = false;
        self.screens = screens;
    }

    /// The device's values for pixel `(x, y)` of `screen`: none if the guest has it out of the
    /// device's reach.
    pub fn place(&self, screen: usize, x: u32, y: u32) -> Option<(u16, u16)> {
        let (_, (width, height)) = *self.screens.get(screen)?;
        if x >= width || y >= height {
            return None;
        }
        let map = match self.learned[screen] {
            Some(map) => map,
            None => self.unlearned()[screen]?,
        };
        Some((map.x.value(x)?, map.y.value(y)?))
    }

    /// The maps of the screens without samples. With none learned, or those learned where they
    /// were guessed, the layout guessed. Otherwise in the room the learned ones leave in the
    /// guest's desktop, side by side in the order of their heads, tops aligned; failing that,
    /// below or above them, left aligned: a screen it has no room for is out of the device's
    /// reach.
    fn unlearned(&self) -> Vec<Option<Map>> {
        // The desktop's scale, from the learned screen with the most samples.
        let Some(known) = (0..self.screens.len())
            .filter(|&s| self.learned[s].is_some())
            .max_by_key(|&s| self.samples[s].len())
            .and_then(|s| self.learned[s])
        else {
            return self.guessed.clone();
        };
        if self.guess_holds() {
            return self.guessed.clone();
        }
        // The desktop's pixel of value `v` is `scale * v`; a learned screen's pixel is that
        // plus its offset: it starts at `-offset` in the desktop.
        let (width, height) = (known.x.scale * RANGE, known.y.scale * RANGE);
        // The room left one way, as (start, end) spans, of a desktop `length` long.
        let room = |of: fn(&Map) -> Axis, size: fn((u32, u32)) -> u32, length: f64| {
            let mut taken: Vec<(f64, f64)> = (0..self.screens.len())
                .filter_map(|s| {
                    let start = -of(&self.learned[s]?).offset;
                    Some((start, start + f64::from(size(self.screens[s].1))))
                })
                .collect();
            taken.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut room = Vec::new();
            let mut at = 0.0;
            for (start, end) in taken {
                if start > at {
                    room.push((at, start));
                }
                at = f64::max(at, end);
            }
            if at < length {
                room.push((at, length));
            }
            room
        };
        let mut beside = room(|m| m.x, |(w, _)| w, width);
        let mut under = room(|m| m.y, |(_, h)| h, height);
        let mut unlearned: Vec<usize> = (0..self.screens.len())
            .filter(|&s| self.learned[s].is_none() && self.guessed[s].is_some())
            .collect();
        unlearned.sort_by_key(|&s| self.screens[s].0);
        let mut maps = vec![None; self.screens.len()];
        // A pixel short is rounding, not a lack of room.
        let fits = |span: &(f64, f64), size: f64| span.1 - span.0 >= size - 1.0;
        for s in unlearned {
            let (w, h) = self.screens[s].1;
            let (w, h) = (f64::from(w), f64::from(h));
            let (left, top) = if h <= height + 1.0
                && let Some(span) = beside.iter_mut().find(|span| fits(span, w))
            {
                span.0 += w;
                (span.0 - w, 0.0)
            } else if w <= width + 1.0
                && let Some(span) = under.iter_mut().find(|span| fits(span, h))
            {
                span.0 += h;
                (0.0, span.0 - h)
            } else {
                continue;
            };
            maps[s] = Some(Map {
                x: Axis {
                    scale: known.x.scale,
                    offset: -left,
                },
                y: Axis {
                    scale: known.y.scale,
                    offset: -top,
                },
            });
        }
        maps
    }

    /// Whether every learned screen is where it was guessed, at its scale.
    fn guess_holds(&self) -> bool {
        let near = |learned: Axis, guessed: Axis, size: u32| {
            (learned.scale / guessed.scale - 1.0).abs() <= RESCALE
                && (learned.offset - guessed.offset).abs()
                    <= f64::max(EDGE, SLACK * f64::from(size))
        };
        self.screens
            .iter()
            .zip(self.learned.iter().zip(&self.guessed))
            .all(|((_, (width, height)), maps)| match maps {
                (Some(l), Some(g)) => near(l.x, g.x, *width) && near(l.y, g.y, *height),
                (Some(_), None) => false,
                (None, _) => true,
            })
    }

    /// A move of these values, for pixel `pixel` of `screen`, went to the guest at `at`.
    pub fn sent(&mut self, at: Instant, value: (u16, u16), screen: usize, pixel: (u32, u32)) {
        self.sent = Some(Sent {
            at,
            value,
            target: (screen, pixel),
        });
    }

    /// Where the guest draws its pointer at `now`, if it shows one: a sample of the last move
    /// if it settled and the guest set the pointer since.
    pub fn seen(&mut self, now: Instant, pointer: Option<Seen>) {
        let Some(sent) = self.sent else {
            return;
        };
        if now.duration_since(sent.at) < SETTLED {
            return;
        }
        self.sent = None;
        // None set since the move: drawn in software, hidden, or left where it was.
        let Some(Seen {
            screen,
            pixel: (x, y),
            ..
        }) = pointer.filter(|seen| seen.at >= sent.at)
        else {
            return;
        };
        let Some(&(_, (width, height))) = self.screens.get(screen) else {
            return;
        };
        // At an edge, the pointer may be held there short of where the move sent it.
        let within = |v: i32, size: u32| v > 0 && i64::from(v) < i64::from(size) - 1;
        if !within(x, width) || !within(y, height) {
            return;
        }
        let (target, (tx, ty)) = sent.target;
        let off = |at: i32, wanted: u32| (i64::from(at) - i64::from(wanted)).abs() > LANDED;
        let landed_off = screen != target || off(x, tx) || off(y, ty);
        let learned = self.learned.iter().any(Option::is_some);
        if landed_off && learned && !std::mem::replace(&mut self.landed_off, true) {
            // Once may be the guest's own move: the maps stay, unless the next lands off too.
            tracing::debug!(
                target_screen = target,
                screen,
                x,
                y,
                "pointer landed off once"
            );
            return;
        }
        self.landed_off = false;
        if landed_off {
            // The maps are wrong: of a layout the guest no longer has, or at a scale not yet
            // learned. They start over from the last sample of this screen and this one: two
            // samples give a scale, and at most one is of an old layout, which the next move
            // that lands off drops.
            tracing::debug!(
                target_screen = target,
                screen,
                x,
                y,
                tx,
                ty,
                "pointer landed off: placement starts over"
            );
            let last = self.samples[screen].pop_back();
            self.learned = vec![None; self.screens.len()];
            self.samples = vec![VecDeque::new(); self.screens.len()];
            self.samples[screen].extend(last);
        }
        let samples = &mut self.samples[screen];
        if samples.len() == SAMPLES {
            samples.pop_front();
        }
        samples.push_back(Sample {
            value: (f64::from(sent.value.0), f64::from(sent.value.1)),
            // The middle of the pixel: the guest drew it at the value's pixel rounded down.
            pixel: (f64::from(x) + 0.5, f64::from(y) + 0.5),
        });
        let before = self.learned[screen].or(self.guessed[screen]);
        let Some(before) = before else {
            return;
        };
        let bounds = self.bounds();
        let fit = |samples: &VecDeque<Sample>| {
            let axis = |of: fn(&Sample) -> (f64, f64), scale, bounds| {
                Axis::fit(&samples.iter().map(of).collect::<Vec<_>>(), scale, bounds)
            };
            Some(Map {
                x: axis(|s| (s.value.0, s.pixel.0), before.x.scale, bounds.0)?,
                y: axis(|s| (s.value.1, s.pixel.1), before.y.scale, bounds.1)?,
            })
        };
        let map = fit(&self.samples[screen]).or_else(|| {
            // Samples of different layouts: the newest is of the guest's.
            let samples = &mut self.samples[screen];
            samples.drain(..samples.len() - 1);
            fit(samples)
        });
        // A map must leave its screen within the device's range. One that does not is at the
        // scale held, not the guest's yet: the samples stay, for the next ones to give the
        // scale with them (the guest stacked its screens, say).
        let map = map.filter(|map| map.x.holds(width) && map.y.holds(height));
        if map.is_none() {
            tracing::debug!(screen, x, y, "pointer samples give no map yet");
        }
        self.learned[screen] = map;
    }

    /// The scales a map may have, each way: a desktop at least as wide as the widest screen
    /// and at most as wide as all side by side (as high likewise), give or take a tenth for a
    /// guest that scales its screens differently.
    fn bounds(&self) -> ((f64, f64), (f64, f64)) {
        let on = self
            .screens
            .iter()
            .map(|(_, size)| *size)
            .filter(|&(w, h)| w > 0 && h > 0);
        let axis = |size: fn((u32, u32)) -> u32| {
            let largest = on.clone().map(size).max().unwrap_or(0);
            let all: u32 = on.clone().map(size).sum();
            (
                0.9 * f64::from(largest) / RANGE,
                1.1 * f64::from(all) / RANGE,
            )
        };
        (axis(|(w, _)| w), axis(|(_, h)| h))
    }
}

/// Each screen's map in the layout `asked` for: none if it is not of the screens on, at their
/// sizes, each touching the others without overlapping.
fn arrange(screens: &[(u32, (u32, u32))], asked: &[Asked]) -> Option<Vec<Option<Map>>> {
    if asked.len() > screens.len() {
        return None;
    }
    // The screens on, as (left, top, right, bottom).
    let mut on = Vec::new();
    for (s, &(_, size)) in screens.iter().enumerate() {
        let wanted = asked.get(s);
        if size.0 == 0 || size.1 == 0 {
            if wanted.is_some() {
                return None;
            }
            continue;
        }
        let &((x, y), _) = wanted.filter(|(_, wanted)| *wanted == size)?;
        let (x, y) = (i64::from(x), i64::from(y));
        on.push((s, (x, y, x + i64::from(size.0), y + i64::from(size.1))));
    }
    type Rect = (i64, i64, i64, i64);
    let overlap = |a: Rect, b: Rect| a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3;
    // A side in common, not a corner alone.
    let touch = |a: Rect, b: Rect| {
        ((a.0 == b.2 || b.0 == a.2) && a.1 < b.3 && b.1 < a.3)
            || ((a.1 == b.3 || b.1 == a.3) && a.0 < b.2 && b.0 < a.2)
    };
    for (i, &(_, a)) in on.iter().enumerate() {
        if on[..i].iter().any(|&(_, b)| overlap(a, b)) {
            return None;
        }
    }
    // Every screen is reached from the first.
    let mut reached = vec![on.first()?.1];
    let mut left: Vec<Rect> = on[1..].iter().map(|&(_, r)| r).collect();
    while !left.is_empty() {
        let i = left
            .iter()
            .position(|&a| reached.iter().any(|&b| touch(a, b)))?;
        reached.push(left.swap_remove(i));
    }
    let x0 = reached.iter().map(|r| r.0).min()?;
    let y0 = reached.iter().map(|r| r.1).min()?;
    let width = reached.iter().map(|r| r.2).max()? - x0;
    let height = reached.iter().map(|r| r.3).max()? - y0;
    let mut maps = vec![None; screens.len()];
    for (s, (x, y, ..)) in on {
        let axis = |length: i64, start: i64| Axis {
            scale: length as f64 / RANGE,
            offset: -(start as f64),
        };
        maps[s] = Some(Map {
            x: axis(width, x - x0),
            y: axis(height, y - y0),
        });
    }
    Some(maps)
}

/// Each screen's map as guests lay screens out: side by side in the order of their heads,
/// tops aligned.
fn guess(screens: &[(u32, (u32, u32))]) -> Vec<Option<Map>> {
    let mut on: Vec<usize> = (0..screens.len())
        .filter(|&s| screens[s].1.0 > 0 && screens[s].1.1 > 0)
        .collect();
    on.sort_by_key(|&s| screens[s].0);
    let width: u32 = on.iter().map(|&s| screens[s].1.0).sum();
    let height = on.iter().map(|&s| screens[s].1.1).max().unwrap_or(0);
    let mut maps = vec![None; screens.len()];
    let mut left = 0;
    for s in on {
        maps[s] = Some(Map {
            x: Axis {
                scale: f64::from(width) / RANGE,
                offset: -f64::from(left),
            },
            y: Axis {
                scale: f64::from(height) / RANGE,
                offset: 0.0,
            },
        });
        left += screens[s].1.0;
    }
    maps
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guest's pixel of device value `v` over a desktop of `size` pixels, as libinput
    /// scales it.
    fn libinput(v: u16, size: u32) -> i32 {
        (u64::from(v) * u64::from(size) / (u64::from(ABS_MAX) + 1)) as i32
    }

    const SCREENS: [(u32, (u32, u32)); 2] = [(0, (3440, 1440)), (1, (1920, 1200))];

    /// With the layout guests make, each pixel lands on itself.
    #[test]
    fn the_guessed_layout_lands_on_each_pixel() {
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), Vec::new());
        for (screen, x, y) in [
            (0, 0, 0),
            (0, 3439, 1439),
            (0, 1720, 700),
            (1, 0, 0),
            (1, 1919, 1199),
        ] {
            let (vx, vy) = placement.place(screen, x, y).unwrap();
            let left = if screen == 1 { 3440 } else { 0 };
            assert_eq!(libinput(vx, 5360) - left, x as i32, "screen {screen} x {x}");
            assert_eq!(libinput(vy, 1440), y as i32, "screen {screen} y {y}");
        }
        assert!(placement.place(1, 1920, 0).is_none());
    }

    /// Feed the placement what a guest with its own layout draws: `desktop(screen, x, y)` gives
    /// the desktop pixel of a screen's pixel, `screen_of` the screen and pixel of a desktop's.
    fn settle(
        placement: &mut Placement,
        at: &mut Instant,
        screen: usize,
        (x, y): (u32, u32),
        guest: impl Fn(u16, u16) -> Option<(usize, (i32, i32))>,
    ) -> Option<(usize, (i32, i32))> {
        let (vx, vy) = placement.place(screen, x, y)?;
        placement.sent(*at, (vx, vy), screen, (x, y));
        let set_at = *at + SETTLED / 4;
        *at += SETTLED;
        let seen = guest(vx, vy);
        placement.seen(
            *at,
            seen.map(|(screen, pixel)| Seen {
                screen,
                pixel,
                at: set_at,
            }),
        );
        seen
    }

    /// The user put the second screen at the left: a sample on each screen and the pointer
    /// lands where it is sent.
    #[test]
    fn samples_find_the_users_layout() {
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), Vec::new());
        // Screen 1 at 0, screen 0 at 1920: a desktop of 5360 x 1440.
        let guest = |vx: u16, vy: u16| {
            let (x, y) = (libinput(vx, 5360), libinput(vy, 1440));
            Some(if x >= 1920 {
                (0, (x - 1920, y))
            } else {
                (1, (x, y))
            })
        };
        let mut at = Instant::now();
        settle(&mut placement, &mut at, 0, (1000, 700), guest);
        settle(&mut placement, &mut at, 1, (300, 600), guest);
        for (screen, x, y) in [(0, 10, 10), (0, 3000, 1400), (1, 1900, 20), (1, 5, 1100)] {
            let seen = settle(&mut placement, &mut at, screen, (x, y), guest).unwrap();
            assert_eq!(seen.0, screen);
            let (dx, dy) = ((seen.1.0 - x as i32).abs(), (seen.1.1 - y as i32).abs());
            assert!(
                dx <= 1 && dy <= 1,
                "screen {screen} ({x}, {y}) landed at {seen:?}"
            );
        }
    }

    /// The user's second monitor is at the left of the first, as the client asked for it: each
    /// pixel is right from the first move.
    #[test]
    fn the_layout_asked_for_lands_on_each_pixel() {
        let asked = vec![((0, 0), (3440, 1440)), ((-1920, 100), (1920, 1200))];
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), asked);
        for (screen, x, y) in [
            (0, 0, 0),
            (0, 3439, 1439),
            (0, 1720, 700),
            (1, 0, 0),
            (1, 1919, 1199),
        ] {
            let (vx, vy) = placement.place(screen, x, y).unwrap();
            let (left, top) = if screen == 0 { (1920, 0) } else { (0, 100) };
            assert_eq!(libinput(vx, 5360) - left, x as i32, "screen {screen} x {x}");
            assert_eq!(libinput(vy, 1440) - top, y as i32, "screen {screen} y {y}");
        }
    }

    /// A screen learned where it was asked leaves the others where they were asked: here one
    /// below the first, that the room beside it would have taken.
    #[test]
    fn a_learned_screen_keeps_the_others_asked_for() {
        let screens = vec![(0, (3440, 1440)), (1, (1920, 1200)), (2, (1920, 1200))];
        let asked = vec![
            ((0, 0), (3440, 1440)),
            ((0, 1440), (1920, 1200)),
            ((3440, 0), (1920, 1200)),
        ];
        let mut placement = Placement::default();
        placement.screens(screens, asked);
        let first = |vx: u16, vy: u16| Some((0, (libinput(vx, 5360), libinput(vy, 2640))));
        let mut at = Instant::now();
        settle(&mut placement, &mut at, 0, (1000, 700), first);
        assert!(placement.learned[0].is_some());
        let (vx, vy) = placement.place(1, 500, 300).unwrap();
        assert_eq!((libinput(vx, 5360), libinput(vy, 2640)), (500, 1740));
        let (vx, vy) = placement.place(2, 500, 300).unwrap();
        assert_eq!((libinput(vx, 5360), libinput(vy, 2640)), (3940, 300));
    }

    /// The guest does not follow the layout asked for: the samples find its own.
    #[test]
    fn a_guest_that_does_not_follow_is_learned() {
        let asked = vec![((0, 0), (3440, 1440)), ((-1920, 0), (1920, 1200))];
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), asked);
        let side_by_side = |vx: u16, vy: u16| {
            let (x, y) = (libinput(vx, 5360), libinput(vy, 1440));
            Some(if x >= 3440 {
                (1, (x - 3440, y))
            } else {
                (0, (x, y))
            })
        };
        let mut at = Instant::now();
        settle(&mut placement, &mut at, 0, (1000, 700), side_by_side);
        settle(&mut placement, &mut at, 1, (300, 600), side_by_side);
        for (screen, x, y) in [(0, 10, 10), (0, 3000, 1400), (1, 1900, 20), (1, 5, 1100)] {
            let seen = settle(&mut placement, &mut at, screen, (x, y), side_by_side).unwrap();
            assert_eq!(seen.0, screen);
            let (dx, dy) = ((seen.1.0 - x as i32).abs(), (seen.1.1 - y as i32).abs());
            assert!(dx <= 1 && dy <= 1, "screen {screen} ({x}, {y}) at {seen:?}");
        }
    }

    /// A layout asked for that no guest has, or that is not of the screens shown, is left aside.
    #[test]
    fn a_layout_that_is_not_the_guests_is_left_aside() {
        let guests = guess(&SCREENS);
        for asked in [
            // None, or fewer or more screens than are on.
            vec![],
            vec![((0, 0), (3440, 1440))],
            vec![
                ((0, 0), (3440, 1440)),
                ((-1920, 0), (1920, 1200)),
                ((3440, 0), (1920, 1200)),
            ],
            // Another size, a gap, an overlap, a corner in common.
            vec![((0, 0), (3440, 1440)), ((-1920, 0), (1920, 1080))],
            vec![((0, 0), (3440, 1440)), ((-1930, 0), (1920, 1200))],
            vec![((0, 0), (3440, 1440)), ((-1900, 0), (1920, 1200))],
            vec![((0, 0), (3440, 1440)), ((-1920, 1440), (1920, 1200))],
        ] {
            let mut placement = Placement::default();
            placement.screens(SCREENS.to_vec(), asked.clone());
            assert_eq!(placement.guessed, guests, "{asked:?}");
        }
        // Screens off are none of the layout.
        let one = [(0, (3440, 1440)), (1, (0, 0))];
        assert!(arrange(&one, &[((0, 0), (3440, 1440))]).is_some());
        assert!(arrange(&one, &[((0, 0), (3440, 1440)), ((-1920, 0), (1920, 1200))]).is_none());
    }

    /// The user moves the second monitor before the pointer went there: the new place counts,
    /// and what was learned of the first screen stays.
    #[test]
    fn a_layout_asked_for_again_is_taken() {
        let right = vec![((0, 0), (3440, 1440)), ((3440, 0), (1920, 1200))];
        let left = vec![((0, 0), (3440, 1440)), ((-1920, 0), (1920, 1200))];
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), right);
        let x = |placement: &Placement| libinput(placement.place(1, 0, 0).unwrap().0, 5360);
        assert_eq!(x(&placement), 3440);
        placement.screens(SCREENS.to_vec(), left);
        assert_eq!(x(&placement), 0);
    }

    /// The user moves the second screen to the left after the pointer learned the layout of
    /// guests: the pointer follows within a few moves.
    #[test]
    fn a_changed_layout_is_learned_again() {
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), Vec::new());
        let side_by_side = |vx: u16, vy: u16| {
            let (x, y) = (libinput(vx, 5360), libinput(vy, 1440));
            Some(if x >= 3440 {
                (1, (x - 3440, y))
            } else {
                (0, (x, y))
            })
        };
        let left = |vx: u16, vy: u16| {
            let (x, y) = (libinput(vx, 5360), libinput(vy, 1440));
            Some(if x >= 1920 {
                (0, (x - 1920, y))
            } else {
                (1, (x, y))
            })
        };
        let mut at = Instant::now();
        let points = [
            (0, 100, 100),
            (0, 3000, 1300),
            (1, 200, 900),
            (1, 1700, 100),
            (0, 1700, 700),
        ];
        for _ in 0..4 {
            for (screen, x, y) in points {
                settle(&mut placement, &mut at, screen, (x, y), side_by_side);
            }
        }
        // The layout changes: a few moves to find it, then each lands.
        for (screen, x, y) in points {
            settle(&mut placement, &mut at, screen, (x, y), left);
        }
        for (screen, x, y) in [(0, 10, 10), (0, 3000, 1400), (1, 1900, 20), (1, 5, 1100)] {
            let seen = settle(&mut placement, &mut at, screen, (x, y), left).unwrap();
            assert_eq!(
                seen.0, screen,
                "screen {screen} ({x}, {y}) landed at {seen:?}"
            );
            let (dx, dy) = ((seen.1.0 - x as i32).abs(), (seen.1.1 - y as i32).abs());
            assert!(
                dx <= 1 && dy <= 1,
                "screen {screen} ({x}, {y}) landed at {seen:?}"
            );
        }
    }

    /// The first move after the user put the second screen at the left lands on it: the first
    /// screen goes in the room left, still in reach.
    #[test]
    fn the_first_landing_leaves_the_other_screen_in_reach() {
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), Vec::new());
        let left = |vx: u16, vy: u16| {
            let (x, y) = (libinput(vx, 5360), libinput(vy, 1440));
            Some(if x >= 1920 {
                (0, (x - 1920, y))
            } else {
                (1, (x, y))
            })
        };
        let mut at = Instant::now();
        let seen = settle(&mut placement, &mut at, 0, (537, 800), left).unwrap();
        assert_eq!(seen.0, 1);
        let seen = settle(&mut placement, &mut at, 0, (752, 807), left).unwrap();
        assert_eq!(seen, (0, (752, 807)));
    }

    /// A sample of the old layout, kept when the user moves the second screen to the left,
    /// gives no scale that leaves the first screen out of reach.
    #[test]
    fn an_old_sample_does_not_lock_a_screen_out() {
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), Vec::new());
        let side_by_side = |vx: u16, vy: u16| {
            let (x, y) = (libinput(vx, 5360), libinput(vy, 1440));
            Some(if x >= 3440 {
                (1, (x - 3440, y))
            } else {
                (0, (x, y))
            })
        };
        let left = |vx: u16, vy: u16| {
            let (x, y) = (libinput(vx, 5360), libinput(vy, 1440));
            Some(if x >= 1920 {
                (0, (x - 1920, y))
            } else {
                (1, (x, y))
            })
        };
        let mut at = Instant::now();
        settle(&mut placement, &mut at, 1, (1133, 948), side_by_side);
        // The layout changes; a move for the first screen lands on the second.
        let seen = settle(&mut placement, &mut at, 0, (974, 861), left).unwrap();
        assert_eq!(seen.0, 1);
        for (screen, x, y) in [(0, 973, 861), (0, 2000, 100), (1, 1500, 600), (0, 10, 1400)] {
            let seen = settle(&mut placement, &mut at, screen, (x, y), left);
            assert!(seen.is_some(), "screen {screen} ({x}, {y}) out of reach");
        }
        for (screen, x, y) in [(0, 973, 861), (1, 1500, 600)] {
            let seen = settle(&mut placement, &mut at, screen, (x, y), left).unwrap();
            assert_eq!(seen, (screen, (x as i32, y as i32)));
        }
    }

    /// A map learned a fraction of a pixel off still reaches the screen's edges.
    #[test]
    fn edges_stay_in_reach() {
        let axis = Axis {
            scale: 1440.0 / RANGE,
            offset: 0.56,
        };
        assert_eq!(axis.value(0), Some(0));
        let axis = Axis {
            scale: 1440.0 / RANGE,
            offset: -0.56,
        };
        assert_eq!(axis.value(1439), Some(ABS_MAX));
        // Farther out is out of reach.
        let axis = Axis {
            scale: 1440.0 / RANGE,
            offset: 10.0,
        };
        assert_eq!(axis.value(0), None);
    }

    /// Windows spreads the device over its primary screen: once samples give that screen its
    /// scale, the other screen is out of reach, and the primary lands right.
    #[test]
    fn a_device_on_one_screen_leaves_the_others_out() {
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), Vec::new());
        let guest = |vx: u16, vy: u16| Some((0, (libinput(vx, 3440), libinput(vy, 1440))));
        let mut at = Instant::now();
        for (x, y) in [(100, 100), (3000, 1300), (1500, 300)] {
            settle(&mut placement, &mut at, 0, (x, y), guest);
        }
        assert!(placement.place(1, 500, 500).is_none());
        let seen = settle(&mut placement, &mut at, 0, (2000, 900), guest).unwrap();
        assert!(
            (seen.1.0 - 2000).abs() <= 1 && (seen.1.1 - 900).abs() <= 1,
            "{seen:?}"
        );
    }

    /// No sample from a move followed too soon by another, from a pointer the guest does not
    /// show, or one it did not set since the move.
    #[test]
    fn unsettled_or_stale_pointers_give_no_sample() {
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), Vec::new());
        let at = Instant::now();
        let seen = |at| Seen {
            screen: 0,
            pixel: (500, 500),
            at,
        };
        let value = placement.place(0, 500, 500).unwrap();
        placement.sent(at, value, 0, (500, 500));
        placement.seen(at + SETTLED / 2, Some(seen(at)));
        assert!(placement.learned[0].is_none());
        placement.seen(at + SETTLED, None);
        assert!(placement.learned[0].is_none());
        // Set before the move.
        let later = at + SETTLED;
        placement.sent(later, value, 0, (500, 500));
        placement.seen(later + SETTLED, Some(seen(at)));
        assert!(placement.learned[0].is_none());
        placement.sent(later, value, 0, (500, 500));
        placement.seen(later + SETTLED, Some(seen(later)));
        assert!(placement.learned[0].is_some());
    }

    /// The guest leaves the second screen's pointer showing where it was while the user
    /// rearranges the screens (Windows, 2026-12-10): the moves land, the first screen keeps its
    /// map, the second stays in reach.
    #[test]
    fn a_pointer_left_on_another_screen_is_no_sample() {
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), Vec::new());
        let side_by_side = |vx: u16, vy: u16| {
            let (x, y) = (libinput(vx, 5360), libinput(vy, 1440));
            Some(if x >= 3440 {
                (1, (x - 3440, y))
            } else {
                (0, (x, y))
            })
        };
        let mut at = Instant::now();
        for (screen, x, y) in [(0, 100, 100), (0, 3000, 1300), (1, 200, 900)] {
            settle(&mut placement, &mut at, screen, (x, y), side_by_side);
        }
        let learned = placement.learned.clone();
        // The pointer of screen 1, set long ago, is the one shown.
        let stale = Seen {
            screen: 1,
            pixel: (205, 137),
            at: at - SETTLED,
        };
        for (x, y) in [(1715, 436), (1730, 421)] {
            let value = placement.place(0, x, y).unwrap();
            placement.sent(at, value, 0, (x, y));
            at += SETTLED;
            placement.seen(at, Some(stale));
        }
        assert_eq!(placement.learned, learned);
        assert!(placement.place(1, 1407, 448).is_some());
    }

    /// A sample that would put its screen out of the device's range gives no map: the screen
    /// stays in reach, in the room the others leave.
    #[test]
    fn a_sample_putting_its_screen_out_of_reach_gives_no_map() {
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), Vec::new());
        let at = Instant::now();
        // The values of pixel (1407, 448) of screen 1 side by side, seen at (205, 137).
        let value = placement.place(1, 1407, 448).unwrap();
        placement.sent(at, value, 1, (1407, 448));
        placement.seen(
            at + SETTLED,
            Some(Seen {
                screen: 1,
                pixel: (205, 137),
                at: at + SETTLED / 4,
            }),
        );
        assert!(placement.learned[1].is_none());
        assert!(placement.place(1, 1407, 448).is_some());
        assert!(placement.place(1, 1919, 1199).is_some());
    }

    /// The guest stacked its screens, the second below the first: the moves learn it, and
    /// both screens land.
    #[test]
    fn stacked_screens_are_learned() {
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), Vec::new());
        // Screen 0 at the top, screen 1 below: a desktop of 3440 x 2640.
        let stacked = |vx: u16, vy: u16| {
            let (x, y) = (libinput(vx, 3440), libinput(vy, 2640));
            if y < 1440 {
                Some((0, (x, y)))
            } else if x < 1920 {
                Some((1, (x, y - 1440)))
            } else {
                None
            }
        };
        let mut at = Instant::now();
        for _ in 0..3 {
            for (screen, x, y) in [
                (0, 100, 100),
                (0, 2000, 700),
                (0, 3000, 1300),
                (1, 300, 900),
                (1, 1700, 100),
            ] {
                settle(&mut placement, &mut at, screen, (x, y), stacked);
            }
        }
        for (screen, x, y) in [(0, 10, 10), (0, 3000, 1400), (1, 1900, 20), (1, 5, 1100)] {
            let seen = settle(&mut placement, &mut at, screen, (x, y), stacked)
                .unwrap_or_else(|| panic!("screen {screen} ({x}, {y}) out of reach"));
            assert_eq!(
                seen.0, screen,
                "screen {screen} ({x}, {y}) landed at {seen:?}"
            );
            let (dx, dy) = ((seen.1.0 - x as i32).abs(), (seen.1.1 - y as i32).abs());
            assert!(
                dx <= 1 && dy <= 1,
                "screen {screen} ({x}, {y}) landed at {seen:?}"
            );
        }
    }

    /// The guest moves the pointer itself once (an application that puts it on a button):
    /// the maps stay; a layout change, landing off twice, has them start over.
    #[test]
    fn one_move_of_the_guests_own_keeps_the_maps() {
        let mut placement = Placement::default();
        placement.screens(SCREENS.to_vec(), Vec::new());
        let side_by_side = |vx: u16, vy: u16| {
            let (x, y) = (libinput(vx, 5360), libinput(vy, 1440));
            Some(if x >= 3440 {
                (1, (x - 3440, y))
            } else {
                (0, (x, y))
            })
        };
        let mut at = Instant::now();
        for (screen, x, y) in [
            (0, 100, 100),
            (0, 3000, 1300),
            (1, 200, 900),
            (1, 1700, 100),
        ] {
            settle(&mut placement, &mut at, screen, (x, y), side_by_side);
        }
        let learned = placement.learned.clone();
        // The guest put the pointer elsewhere before it drew the move.
        settle(&mut placement, &mut at, 0, (500, 500), |_, _| {
            Some((0, (1720, 720)))
        });
        assert_eq!(placement.learned, learned);
        let seen = settle(&mut placement, &mut at, 0, (600, 600), side_by_side);
        assert_eq!(seen, Some((0, (600, 600))));
    }
}
