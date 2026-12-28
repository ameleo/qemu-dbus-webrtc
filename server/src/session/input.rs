// SPDX-License-Identifier: MPL-2.0

//! A viewer's keyboard and pointer, applied to the guest.
//!
//! The pointer goes through QEMU's tablet: on every screen it reaches when QEMU takes a position
//! over its whole range ([`crate::session::placement`]), otherwise on the first screen. The
//! wheel goes in whole notches, QEMU's own unit.
//!
//! What is pressed is tracked, so that a viewer that goes away leaves no key or button stuck.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use futures_util::StreamExt;
use qdw_protocol::v1::{Button, Input, InputEvent, Key, LockKeys, input_event::Event};
use qdw_qemu::input::{self as qemu, CAPS_LOCK, NUM_LOCK, SCROLL_LOCK};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::session::layout::Size;
use crate::session::placement::{ABS_MAX, Placement, Seen};
use crate::session::pointer::Pointer;

/// A wheel notch, in the units of `Wheel` messages.
const NOTCH: i32 = 120;
/// The most the wheel turns in one message on each axis, both ways together, in those units: 20
/// notches.
const MAX_WHEEL: i32 = 20 * NOTCH;
/// The events of one message, at most: a client sends what happened since its last one, a few
/// milliseconds ago.
const MAX_EVENTS: usize = 1024;

/// The scancodes of the lock keys.
const CAPS_LOCK_KEY: u32 = 0x3A;
const NUM_LOCK_KEY: u32 = 0x45;
const SCROLL_LOCK_KEY: u32 = 0x46;
/// The scancode of the left Shift key: what wakes a guest whose screens are off.
const SHIFT_KEY: u32 = 0x2A;

/// QEMU's number for Pause, which PC keyboards send as E1 1D 45.
const PAUSE: u32 = 0xC6;

/// The largest relative move taken from a message, in guest pixels each way: the widest screen.
const MAX_MOTION: i32 = 8192;

/// Follow how the guest takes the pointer, into `relative`, until the VM's connection ends:
/// relative when QEMU's pointing device is not a tablet, only a mouse moving by steps.
pub async fn follow_mode(mouse: qemu::MouseProxy<'static>, relative: watch::Sender<bool>) {
    let mut changes = mouse.receive_is_absolute_changed().await;
    loop {
        // Cached, and kept up to date by QEMU's signals: an absolute pointer when unknown.
        let now = !mouse.is_absolute().await.unwrap_or(true);
        if relative.send_if_modified(|r| std::mem::replace(r, now) != now) {
            info!(relative = now, "pointer mode");
        }
        if changes.next().await.is_none() {
            return;
        }
    }
}

/// The input of one viewer.
pub struct ViewerInput {
    qemu: qemu::Input,
    /// The guest's head of each screen, in screen order.
    heads: Vec<u32>,
    keys: HashSet<u32>,
    /// The buttons down.
    buttons: HashSet<qemu::Button>,
    /// Wheel rotation not yet sent, less than a notch.
    wheel: (i32, i32),
    /// The last move was for a pixel out of the tablet's reach: the pointer is elsewhere, so
    /// presses and the wheel are not sent.
    out_of_reach: bool,
    /// Where the guest draws its pointer, by screen; the size of each screen.
    pointers: watch::Receiver<Vec<Pointer>>,
    sizes: watch::Receiver<Vec<(u32, u32)>>,
    /// The layout the user's client wants.
    wanted: watch::Receiver<Option<Vec<Size>>>,
    placement: Arc<Mutex<Placement>>,
}

impl ViewerInput {
    pub fn new(
        qemu: qemu::Input,
        heads: Vec<u32>,
        pointers: watch::Receiver<Vec<Pointer>>,
        sizes: watch::Receiver<Vec<(u32, u32)>>,
        wanted: watch::Receiver<Option<Vec<Size>>>,
        placement: Arc<Mutex<Placement>>,
    ) -> Self {
        Self {
            qemu,
            heads,
            keys: HashSet::new(),
            buttons: HashSet::new(),
            wheel: (0, 0),
            out_of_reach: false,
            pointers,
            sizes,
            wanted,
            placement,
        }
    }

    /// Tell the placement the screens now and where the guest draws its pointer.
    fn observe(&mut self) {
        let screens = self
            .heads
            .iter()
            .copied()
            .zip(self.sizes.borrow().iter().copied())
            .collect();
        let asked = self
            .wanted
            .borrow()
            .iter()
            .flatten()
            .map(|s| ((s.x, s.y), (s.width, s.height)))
            .collect();
        let mut placement = self.placement.lock().unwrap();
        placement.screens(screens, asked);
        // The pointer the guest set last: another screen's may still show, where the guest left
        // it.
        let pointer = self
            .pointers
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, p)| p.visible)
            .filter_map(|(screen, p)| Some((screen, p, p.set_at?)))
            .max_by_key(|&(_, _, set_at)| set_at)
            .and_then(|(screen, p, set_at)| {
                let (x, y) = p.hot_spot()?;
                Some(Seen {
                    screen,
                    pixel: (i32::try_from(x).ok()?, i32::try_from(y).ok()?),
                    at: set_at,
                })
            });
        placement.seen(std::time::Instant::now(), pointer);
    }

    /// Where on the tablet's range pixel `(x, y)` of `screen` is, if the guest has it in reach;
    /// noted as sent.
    fn place(&mut self, screen: usize, x: u32, y: u32) -> Option<(u16, u16)> {
        self.observe();
        let mut placement = self.placement.lock().unwrap();
        let placed = placement.place(screen, x, y);
        self.out_of_reach = placed.is_none();
        match placed {
            Some(value) => placement.sent(std::time::Instant::now(), value, screen, (x, y)),
            None => debug!(screen, x, y, "pointer out of the tablet's reach"),
        }
        placed
    }

    /// Whether a move out of reach holds presses and the wheel back: not while the guest takes
    /// a mouse moving by steps, whose moves are never out of reach.
    async fn reach_applies(&self) -> bool {
        // Cached once read, and kept up to date by QEMU's signals: absolute when unknown.
        self.qemu.mouse.is_absolute().await.unwrap_or(true)
    }

    /// Apply a message, as long as `allowed` holds: checked before each event, so that a right
    /// that ends meanwhile ends the message too. May be dropped anywhere: what it left pressed
    /// is released by `release_all`.
    pub async fn apply(&mut self, input: Input, allowed: impl Fn() -> bool) -> Result<()> {
        if input.events.len() > MAX_EVENTS {
            warn!(
                events = input.events.len(),
                "input message too long: ignored"
            );
            return Ok(());
        }
        // What the wheel may still turn in this message.
        let mut wheel_left = (MAX_WHEEL, MAX_WHEEL);
        for InputEvent { event } in input.events {
            if !allowed() {
                debug!("the right to control ended: the rest of the message is ignored");
                return Ok(());
            }
            match event {
                Some(Event::Key(key)) => self.key(&key).await?,
                // QEMU's tablet over its whole range: every screen.
                Some(Event::PointerMove(m)) if self.qemu.places_anywhere => {
                    if let Some((x, y)) = self.place(m.screen as usize, m.x, m.y) {
                        let range = u32::from(ABS_MAX) + 1;
                        self.qemu.move_in(x.into(), y.into(), range, range).await?;
                    }
                }
                // The first screen only, the others out of its reach.
                Some(Event::PointerMove(m)) => {
                    self.out_of_reach = m.screen != 0;
                    if m.screen == 0 {
                        self.qemu.move_to(m.x, m.y).await?;
                    } else {
                        debug!(screen = m.screen, "pointer out of the tablet's reach");
                    }
                }
                Some(Event::PointerButton(b)) => {
                    let button = match b.button() {
                        Button::Left => qemu::Button::Left,
                        Button::Middle => qemu::Button::Middle,
                        Button::Right => qemu::Button::Right,
                        Button::Back => qemu::Button::Side,
                        Button::Forward => qemu::Button::Extra,
                        Button::Unspecified => continue,
                    };
                    debug!(?button, down = b.down, "button");
                    self.button(button, b.down).await?;
                }
                // Only for the QEMU mouse moving by steps: QEMU refuses it from a tablet.
                Some(Event::PointerMotion(m)) => {
                    let clamp = |d: i32| d.clamp(-MAX_MOTION, MAX_MOTION);
                    self.qemu.move_by(clamp(m.dx), clamp(m.dy)).await?;
                }
                Some(Event::Wheel(w)) => {
                    // A client's value is not trusted to be sane, and a huge one, or many in a
                    // message, would have the guest scroll for ever.
                    let dx = w.dx.clamp(-wheel_left.0, wheel_left.0);
                    let dy = w.dy.clamp(-wheel_left.1, wheel_left.1);
                    wheel_left.0 -= dx.abs();
                    wheel_left.1 -= dy.abs();
                    self.wheel(dx, dy).await?;
                }
                Some(Event::LockKeys(locks)) => self.lock_keys(&locks).await?,
                // An event of a newer client.
                None => {}
            }
        }
        Ok(())
    }

    async fn key(&mut self, key: &Key) -> Result<()> {
        let keycode = match (key.scancode, key.extended, key.extended1) {
            (0x1D, false, true) => PAUSE,
            (code @ 1..=0x7F, extended, false) => code | if extended { 0x80 } else { 0 },
            _ => {
                debug!(?key, "unknown key");
                return Ok(());
            }
        };
        debug!(keycode = %format!("{keycode:#x}"), down = key.down, "key");
        self.press_key(keycode, key.down).await
    }

    /// A key down or up, held from before its press is sent until after its release is: if this
    /// is dropped in between, `release_all` releases it.
    async fn press_key(&mut self, keycode: u32, down: bool) -> Result<()> {
        if down {
            self.keys.insert(keycode);
        }
        self.qemu.key(keycode, down).await?;
        if !down {
            self.keys.remove(&keycode);
        }
        Ok(())
    }

    /// The same for a button.
    async fn press_button(&mut self, button: qemu::Button, down: bool) -> Result<()> {
        if down {
            self.buttons.insert(button);
        }
        self.qemu.button(button, down).await?;
        if !down {
            self.buttons.remove(&button);
        }
        Ok(())
    }

    /// A wheel notch: its button pressed and released.
    async fn notch(&mut self, button: qemu::Button) -> Result<()> {
        self.press_button(button, true).await?;
        self.press_button(button, false).await
    }

    /// A press, unless the pointer is out of reach; a release, of whatever was pressed.
    async fn button(&mut self, button: qemu::Button, down: bool) -> Result<()> {
        if down && self.out_of_reach && self.reach_applies().await {
            debug!(?button, "press out of the tablet's reach");
            return Ok(());
        }
        if self.qemu.places_anywhere {
            // A click comes after the pointer stopped: where the guest drew it is a sample.
            self.observe();
        }
        self.press_button(button, down).await
    }

    /// Whole notches, the rest waiting for more. At most `MAX_WHEEL` a message (`apply`).
    async fn wheel(&mut self, dx: i32, dy: i32) -> Result<()> {
        // The rest of the last steps is less than a notch: no overflow.
        self.wheel.0 += dx;
        self.wheel.1 += dy;
        if self.out_of_reach && self.reach_applies().await {
            self.wheel = (0, 0);
            return Ok(());
        }
        while self.wheel.1 >= NOTCH {
            self.notch(qemu::Button::WheelUp).await?;
            self.wheel.1 -= NOTCH;
        }
        while self.wheel.1 <= -NOTCH {
            self.notch(qemu::Button::WheelDown).await?;
            self.wheel.1 += NOTCH;
        }
        while self.wheel.0 >= NOTCH {
            self.notch(qemu::Button::WheelRight).await?;
            self.wheel.0 -= NOTCH;
        }
        while self.wheel.0 <= -NOTCH {
            self.notch(qemu::Button::WheelLeft).await?;
            self.wheel.0 += NOTCH;
        }
        Ok(())
    }

    /// Toggle the guest's lock keys that differ from the client's.
    async fn lock_keys(&mut self, locks: &LockKeys) -> Result<()> {
        let guest = self.qemu.keyboard.modifiers().await?;
        debug!(?locks, guest, "lock keys");
        for (wanted, bit, key) in [
            (locks.caps_lock, CAPS_LOCK, CAPS_LOCK_KEY),
            (locks.num_lock, NUM_LOCK, NUM_LOCK_KEY),
            (locks.scroll_lock, SCROLL_LOCK, SCROLL_LOCK_KEY),
        ] {
            if wanted != (guest & bit != 0) {
                self.press_key(key, true).await?;
                self.press_key(key, false).await?;
            }
        }
        Ok(())
    }

    /// Wake the guest if it shows nothing, as a user would at a physical PC. A guest turns its
    /// screens off when idle; a client then shows nothing, as no frame comes, and takes no input
    /// until it does. A Shift press and release, which a desktop takes as activity and does
    /// nothing with on its own. Not a pointer move: in a Linux guest, a position the tablet
    /// already had makes no event.
    pub async fn wake(&self) {
        if self.sizes.borrow().iter().any(|&size| size != (0, 0)) {
            return;
        }
        info!("the guest shows no screen: woken");
        let wake = async {
            self.qemu.key(SHIFT_KEY, true).await?;
            self.qemu.key(SHIFT_KEY, false).await
        };
        if let Err(e) = wake.await {
            debug!(error = %format!("{e:#}"), "the guest not woken");
        }
    }

    /// Release whatever the viewer left pressed: everything, a failure on one key not leaving
    /// the next ones pressed; the first failure, if any. The wheel's rest goes too.
    pub async fn release_all(&mut self) -> Result<()> {
        self.wheel = (0, 0);
        // What fails to be released stays held, for the next try (the session's end).
        let mut first = Ok(());
        for keycode in std::mem::take(&mut self.keys) {
            if let Err(e) = self.qemu.key(keycode, false).await {
                self.keys.insert(keycode);
                if first.is_ok() {
                    first = Err(e);
                }
            }
        }
        for button in std::mem::take(&mut self.buttons) {
            if let Err(e) = self.qemu.button(button, false).await {
                self.buttons.insert(button);
                if first.is_ok() {
                    first = Err(e);
                }
            }
        }
        first
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// QEMU's `org.qemu.Display1.Mouse`, as far as the mode goes.
    struct FakeMouse {
        absolute: bool,
    }

    #[zbus::interface(name = "org.qemu.Display1.Mouse")]
    impl FakeMouse {
        #[zbus(property)]
        fn is_absolute(&self) -> bool {
            self.absolute
        }
    }

    const PATH: &str = "/org/qemu/Display1/Console_0";

    /// The pointer is relative when QEMU's device is not a tablet, and follows
    /// their changes.
    #[tokio::test]
    async fn the_mode_follows_the_guest() {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let guid = zbus::Guid::generate();
        let (qemu, connection) = tokio::join!(
            zbus::connection::Builder::unix_stream(theirs)
                .server(guid)
                .p2p()
                .serve_at(PATH, FakeMouse { absolute: true })
                .build(),
            zbus::connection::Builder::unix_stream(ours).p2p().build(),
        );
        let (qemu, connection) = (qemu.unwrap(), connection.unwrap());
        let mouse = qemu::MouseProxy::builder(&connection)
            .path(PATH)
            .build()
            .await
            .unwrap();
        let (tx, mut relative) = watch::channel(false);
        let task = tokio::spawn(follow_mode(mouse, tx));
        let settled = |relative: &mut watch::Receiver<bool>, wanted: bool| {
            let mut relative = relative.clone();
            async move {
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    relative.wait_for(|r| *r == wanted),
                )
                .await
                .expect("the mode did not follow")
                .unwrap();
            }
        };
        settled(&mut relative, false).await;
        // The guest's tablet goes: QEMU's mouse moves by steps.
        let iface = qemu
            .object_server()
            .interface::<_, FakeMouse>(PATH)
            .await
            .unwrap();
        iface.get_mut().await.absolute = false;
        iface
            .get()
            .await
            .is_absolute_changed(iface.signal_emitter())
            .await
            .unwrap();
        settled(&mut relative, true).await;
        task.abort();
    }

    /// QEMU's `org.qemu.Display1.Mouse` of a QEMU without `SetAbsPositionIn`, recording the
    /// calls.
    struct StockMouse {
        absolute: bool,
        calls: Arc<Mutex<Vec<String>>>,
    }

    #[zbus::interface(name = "org.qemu.Display1.Mouse")]
    impl StockMouse {
        fn press(&self, button: u32) {
            self.calls.lock().unwrap().push(format!("press {button}"));
        }
        fn release(&self, button: u32) {
            self.calls.lock().unwrap().push(format!("release {button}"));
        }
        fn set_abs_position(&self, x: u32, y: u32) {
            self.calls.lock().unwrap().push(format!("move {x} {y}"));
        }
        #[zbus(property)]
        fn is_absolute(&self) -> bool {
            self.absolute
        }
    }

    /// A viewer's input to a QEMU without `SetAbsPositionIn`, and the calls it got once there
    /// are `count` of them.
    async fn stock_calls(absolute: bool, events: Vec<Event>, count: usize) -> Vec<String> {
        stock_calls_while(absolute, events, count, || true).await.0
    }

    /// The same, while `allowed` holds; and what the viewer's input holds pressed.
    async fn stock_calls_while(
        absolute: bool,
        events: Vec<Event>,
        count: usize,
        allowed: impl Fn() -> bool,
    ) -> (Vec<String>, ViewerInput) {
        let calls = Arc::<Mutex<Vec<String>>>::default();
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let guid = zbus::Guid::generate();
        let mouse = StockMouse {
            absolute,
            calls: calls.clone(),
        };
        let (qemu, connection) = tokio::join!(
            zbus::connection::Builder::unix_stream(theirs)
                .server(guid)
                .p2p()
                .serve_at(PATH, mouse)
                .build(),
            zbus::connection::Builder::unix_stream(ours).p2p().build(),
        );
        let (_qemu, connection) = (qemu.unwrap(), connection.unwrap());
        let qemu = qemu::Input::new(&connection, 0).await.unwrap();
        assert!(!qemu.places_anywhere);
        let (_, pointers) = watch::channel(Vec::new());
        let (_, sizes) = watch::channel(Vec::new());
        let mut input = ViewerInput::new(
            qemu,
            vec![0, 1],
            pointers,
            sizes,
            watch::channel(None).1,
            Arc::default(),
        );
        input
            .apply(
                Input {
                    events: events
                        .into_iter()
                        .map(|event| InputEvent { event: Some(event) })
                        .collect(),
                },
                allowed,
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while calls.lock().unwrap().len() < count {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the calls did not come");
        let calls = calls.lock().unwrap().clone();
        (calls, input)
    }

    fn pointer_move(screen: u32, x: u32, y: u32) -> Event {
        Event::PointerMove(qdw_protocol::v1::PointerMove { screen, x, y })
    }

    fn left(down: bool) -> Event {
        Event::PointerButton(qdw_protocol::v1::PointerButton {
            button: Button::Left as i32,
            down,
        })
    }

    /// Without `SetAbsPositionIn`, a click on another screen than the first does not land where
    /// the pointer was left on the first: its press is held back, not its release.
    #[tokio::test]
    async fn a_click_out_of_the_first_screen_is_held_back() {
        let calls = stock_calls(
            true,
            vec![
                pointer_move(1, 5, 5),
                left(true),
                left(false),
                pointer_move(0, 10, 20),
                left(true),
            ],
            3,
        )
        .await;
        assert_eq!(calls, ["release 0", "move 10 20", "press 0"]);
    }

    /// While the guest takes a mouse moving by steps, nothing is out of reach.
    #[tokio::test]
    async fn a_relative_mouse_is_never_out_of_reach() {
        let calls = stock_calls(false, vec![pointer_move(1, 5, 5), left(true)], 1).await;
        assert_eq!(calls, ["press 0"]);
    }

    fn wheel(dx: i32, dy: i32) -> Event {
        Event::Wheel(qdw_protocol::v1::Wheel { dx, dy })
    }

    /// A message turns the wheel 20 notches at most on an axis, however many events ask it: the
    /// button pressed after them comes right after those.
    #[tokio::test]
    async fn the_wheel_is_bounded_per_message() {
        let mut events = vec![wheel(0, i32::MAX); 500];
        events.extend(vec![wheel(0, i32::MIN); 500]);
        events.push(left(true));
        let calls = stock_calls(true, events, 41).await;
        assert_eq!(calls.len(), 41, "{calls:?}");
        assert_eq!(calls.last().unwrap(), "press 0");
    }

    /// A message of more events than a client sends is ignored as a whole.
    #[tokio::test]
    async fn too_many_events_are_ignored() {
        let (calls, input) =
            stock_calls_while(true, vec![left(true); MAX_EVENTS + 1], 0, || true).await;
        assert_eq!(calls, Vec::<String>::new());
        assert!(input.buttons.is_empty());
    }

    /// The right to control ends in the middle of a message: the rest is not applied, and what
    /// was pressed is known, to be released.
    #[tokio::test]
    async fn the_end_of_the_right_ends_the_message() {
        let left_to_apply = std::cell::Cell::new(2);
        let allowed = || left_to_apply.replace(left_to_apply.get() - 1) > 0;
        let events = vec![left(true), pointer_move(0, 1, 2), pointer_move(0, 3, 4)];
        let (calls, input) = stock_calls_while(true, events, 2, allowed).await;
        assert_eq!(calls, ["press 0", "move 1 2"]);
        assert_eq!(input.buttons, HashSet::from([qemu::Button::Left]));
    }
}
