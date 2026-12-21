// SPDX-License-Identifier: MPL-2.0

//! The guest's screens at the size and place of the user's monitors.
//!
//! The user's client says the monitors it shows the guest on (`MonitorLayout`): their sizes, and
//! where they are among each other, the first at 0, 0. Once the layout has settled (a window
//! being resized sends many), the guest is asked for it, one guest screen per monitor in order
//! (`UIInfo.Apply`, with the refresh rate the video is encoded at, or `SetUIInfo` on a QEMU
//! without it), and its other screens are turned off: the guest arranges its desktop as the
//! client's, and the pointer goes from one screen to the next as on the client. A request can
//! be lost: sent while the guest is still booting, before its display driver can apply a mode,
//! it is ignored, and the driver then restores the mode Windows remembered. So the layout stays
//! the goal: when a guest screen is still at another size a while after a request, the request
//! goes again, a few times at most in case the guest refuses the mode.

use std::time::Duration;

use qdw_protocol::v1::Monitor;
use qdw_qemu::display::{ConsoleProxy, UiInfoDict, UiInfoProxy};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{info, warn};

/// How long a layout must stay the same before the guest is asked for it.
const SETTLE: Duration = Duration::from_millis(300);
/// How long the guest has to apply a layout before it counts as missed.
const APPLY_TIME: Duration = Duration::from_secs(3);
/// Requests sent again for one layout, when the guest misses it.
const RETRIES: u8 = 3;
/// The sizes a guest screen may have (those of RDP's display control, MS-RDPEDISP 2.2.2.2.1:
/// 200 to 8192 pixels, the width even; the height is made even too, for the video's 4:2:0).
const MIN_SIZE: u32 = 200;
const MAX_SIZE: u32 = 8192;
/// The density the guest's screens are given, in dots per inch: Windows' 100 % scale, whatever
/// the user's monitor. A guest screen at the monitor's real density would have Windows offer to
/// scale it up on a dense monitor, on top of the client's own scaling.
const DPI: u32 = 96;

/// A guest screen: its console, and the console's UI info if QEMU has it.
pub struct Screen {
    pub console: ConsoleProxy<'static>,
    pub ui_info: Option<UiInfoProxy<'static>>,
}

/// A guest screen's size and place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub width_mm: u16,
    pub height_mm: u16,
}

impl Size {
    /// The size of `monitor` that a guest takes: even (for the video's chroma) and within
    /// bounds. `None` for a monitor without a size.
    pub fn of(monitor: &Monitor) -> Option<Self> {
        if monitor.width == 0 || monitor.height == 0 {
            return None;
        }
        let bounded = |v: u32| v.clamp(MIN_SIZE, MAX_SIZE) & !1;
        let (width, height) = (bounded(monitor.width), bounded(monitor.height));
        Some(Self {
            x: monitor.x,
            y: monitor.y,
            width,
            height,
            width_mm: millimetres(width),
            height_mm: millimetres(height),
        })
    }
}

/// The physical size, in millimetres, of `pixels` at `DPI` (25.4 mm an inch). QEMU puts it in
/// the screen's EDID, and its own density from it is `DPI` again (`qemu_edid_dpi_from_mm`).
/// The monitor's own physical size, which its client may send, is not used.
fn millimetres(pixels: u32) -> u16 {
    // At most 8192 pixels: 2167 mm.
    u16::try_from(pixels * 254 / (DPI * 10)).unwrap_or(0)
}

/// The layout wanted of the guest's screens, and the sizes they show at.
pub struct Layout {
    wanted: watch::Sender<Option<Vec<Size>>>,
    shown: watch::Sender<Vec<(u32, u32)>>,
}

impl Layout {
    /// Follow the wanted layout of `screens` (in screen order) until the program ends, each
    /// asked for a refresh rate of `refresh` millihertz.
    pub fn start(screens: Vec<Screen>, refresh: u32) -> std::sync::Arc<Self> {
        let (wanted, wanted_rx) = watch::channel(None);
        let (shown, shown_rx) = watch::channel(vec![(0, 0); screens.len()]);
        tokio::spawn(run(screens, refresh, wanted_rx, shown_rx));
        std::sync::Arc::new(Self { wanted, shown })
    }

    /// The user's client wants these screens, in order; the other screens off.
    pub fn want(&self, screens: Vec<Size>) {
        self.wanted.send_replace(Some(screens));
    }

    /// The screens the user's client wants, as they change: none until it says.
    pub fn wanted(&self) -> watch::Receiver<Option<Vec<Size>>> {
        self.wanted.subscribe()
    }

    /// The size each guest screen shows at, by screen, as it changes: 0 by 0 for a screen off.
    pub fn shown_sizes(&self) -> watch::Receiver<Vec<(u32, u32)>> {
        self.shown.subscribe()
    }

    /// Guest screen `screen` shows at this size now. The watchers hear of a change only: with
    /// virgl, QEMU sends a scanout with every frame, at the same size.
    pub fn shown(&self, screen: usize, width: u32, height: u32) {
        self.shown
            .send_if_modified(|shown| match shown.get_mut(screen) {
                Some(s) if *s != (width, height) => {
                    *s = (width, height);
                    true
                }
                _ => false,
            });
    }
}

/// Ask the guest for `sizes` at `refresh` millihertz, and turn its other screens off, in one
/// go.
async fn apply(screens: &[Screen], sizes: &[Size], refresh: u32) {
    for (i, screen) in screens.iter().enumerate() {
        let s = sizes.get(i).copied().unwrap_or(Size {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            width_mm: 0,
            height_mm: 0,
        });
        let result = match &screen.ui_info {
            Some(ui_info) => ui_info.apply(properties(&s, refresh)).await,
            None => {
                screen
                    .console
                    .set_ui_info(s.width_mm, s.height_mm, s.x, s.y, s.width, s.height)
                    .await
            }
        };
        if let Err(e) = result {
            warn!(screen = i, error = %e, "guest screen size not requested");
        }
    }
}

/// What `UIInfo.Apply` takes for a screen of size `s` at `refresh` millihertz.
fn properties(s: &Size, refresh: u32) -> UiInfoDict {
    UiInfoDict {
        width_mm: s.width_mm,
        height_mm: s.height_mm,
        xoff: s.x,
        yoff: s.y,
        width: s.width,
        height: s.height,
        refresh_rate: refresh,
    }
}

fn describe(screens: &[Size]) -> String {
    screens
        .iter()
        .map(|s| format!("{}x{}+{}+{}", s.width, s.height, s.x, s.y))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether the guest shows `screens` at their sizes. A screen the guest does not have counts as
/// not shown: the layout asked never names more screens than the guest has today, and this stays
/// right if one ever does.
fn matches(screens: &[Size], shown: &[(u32, u32)]) -> bool {
    screens.len() <= shown.len()
        && screens
            .iter()
            .zip(shown)
            .all(|(s, &shown)| shown == (s.width, s.height))
}

/// When to look whether the guest missed `goal`: only while it shows other sizes and requests
/// are left. Once it shows the goal, no timer: a time already past would fire at once, again and
/// again; a later change of the guest's sizes wakes the loop anyway.
fn check_at(goal: Option<&(Vec<Size>, Instant, u8)>, shown: &[(u32, u32)]) -> Option<Instant> {
    goal.filter(|(screens, _, left)| *left > 0 && !matches(screens, shown))
        .map(|(_, sent, _)| *sent + APPLY_TIME)
}

async fn run(
    consoles: Vec<Screen>,
    refresh: u32,
    mut wanted: watch::Receiver<Option<Vec<Size>>>,
    mut shown: watch::Receiver<Vec<(u32, u32)>>,
) {
    // The layout last asked of the guest, when, and the requests left for it.
    let mut goal: Option<(Vec<Size>, Instant, u8)> = None;
    loop {
        let check = check_at(goal.as_ref(), &shown.borrow());
        tokio::select! {
            changed = wanted.changed() => {
                if changed.is_err() {
                    return;
                }
                // Wait for the layout to settle.
                while let Ok(Ok(())) = tokio::time::timeout(SETTLE, wanted.changed()).await {}
                let Some(screens) = wanted.borrow_and_update().clone() else { continue };
                if goal.as_ref().is_some_and(|(g, _, _)| *g == screens) && matches(&screens, &shown.borrow()) {
                    continue;
                }
                info!(screens = %describe(&screens), "guest screens requested");
                apply(&consoles, &screens, refresh).await;
                goal = Some((screens, Instant::now(), RETRIES));
            }
            changed = shown.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = async { tokio::time::sleep_until(check.unwrap()).await }, if check.is_some() => {}
        }
        // A miss: a guest screen shows at another size, past the time it has to apply the goal.
        if let Some((screens, sent, left)) = &mut goal
            && *left > 0
            && sent.elapsed() >= APPLY_TIME
            && !matches(screens, &shown.borrow_and_update())
        {
            *left -= 1;
            info!(
                screens = %describe(screens),
                shown = ?*shown.borrow(),
                left = *left,
                "the guest screens are not at the requested sizes: requested again"
            );
            apply(&consoles, screens, refresh).await;
            *sent = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever the monitor's physical size, the guest's screens are at 96 dpi, as QEMU computes
    /// it from the size given.
    #[test]
    fn screens_are_at_96_dpi() {
        let monitor = |width, height, width_mm, height_mm| Monitor {
            width,
            height,
            width_mm,
            height_mm,
            ..Default::default()
        };
        // A 27-inch 4K monitor (163 dpi), one without a size, a large ultrawide one.
        for m in [
            monitor(3840, 2160, 597, 336),
            monitor(1920, 1080, 0, 0),
            monitor(3440, 1440, 800, 340),
            monitor(8192, 8192, 0, 0),
        ] {
            let size = Size::of(&m).unwrap();
            // QEMU's qemu_edid_dpi_from_mm.
            let dpi = |res: u32, mm: u16| res * 254 / 10 / u32::from(mm);
            assert_eq!(dpi(size.width, size.width_mm), 96);
            assert_eq!(dpi(size.height, size.height_mm), 96);
        }
        let size = Size::of(&monitor(1920, 1080, 600, 340)).unwrap();
        assert_eq!((size.width_mm, size.height_mm), (508, 285));
    }

    #[test]
    fn sizes_the_guest_takes() {
        let monitor = |width, height| Monitor {
            width,
            height,
            width_mm: 800,
            height_mm: 340,
            x: 1920,
            ..Default::default()
        };
        let size = Size::of(&monitor(3441, 1439)).unwrap();
        assert_eq!((size.x, size.width, size.height), (1920, 3440, 1438));
        let size = Size::of(&monitor(100, 9000)).unwrap();
        assert_eq!((size.width, size.height), (200, 8192));
        assert_eq!(Size::of(&monitor(0, 1080)), None);
    }

    #[test]
    fn a_goal_reached_sets_no_timer() {
        let screens = vec![Size {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            width_mm: 0,
            height_mm: 0,
        }];
        let sent = Instant::now();
        let goal = (screens, sent, RETRIES);
        assert_eq!(check_at(Some(&goal), &[(1920, 1080)]), None);
        assert_eq!(
            check_at(Some(&goal), &[(1024, 768)]),
            Some(sent + APPLY_TIME)
        );
        let spent = (goal.0.clone(), sent, 0);
        assert_eq!(check_at(Some(&spent), &[(1024, 768)]), None);
        assert_eq!(check_at(None, &[(1024, 768)]), None);
    }

    #[test]
    fn a_layout_matches_the_screens_it_names() {
        let size = |width, height| Size {
            x: 0,
            y: 0,
            width,
            height,
            width_mm: 0,
            height_mm: 0,
        };
        assert!(matches(&[size(1920, 1080)], &[(1920, 1080), (0, 0)]));
        assert!(!matches(
            &[size(1920, 1080), size(1280, 720)],
            &[(1920, 1080), (0, 0)]
        ));
        // More screens than the guest has.
        assert!(!matches(
            &[size(1920, 1080), size(1280, 720)],
            &[(1920, 1080)]
        ));
    }
}
