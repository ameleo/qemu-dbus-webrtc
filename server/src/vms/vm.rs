// SPDX-License-Identifier: MPL-2.0

//! A VM the server is attached to: its screens, each encoded on the GPU for the viewers that
//! watch it, its sound, its guest agent, and what its viewers share.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::sync::{mpsc, oneshot};
use tracing::{Instrument, debug, info, info_span, warn};

use qdw_qemu::display::{self, Attach, DisplayEvent, VmProxy};
use qdw_screen::encode::{EncodedFrame, Encoder, Settings};

use crate::config::VmConfig;
use crate::guest::agent;
use crate::guest::clipboard;
use crate::session::audio;
use crate::session::input;
use crate::session::layout;
use crate::session::pointer;
use crate::session::transport::{self, SoundViewers, VideoViewers};
use crate::session::{self, Request};
use crate::vms::{copied, off};

/// On a still screen, a console with viewers still gets a frame this often. Each one is nearly
/// empty since nothing changed, but it shows the stream is alive: a WebRTC receiver that gets
/// no frame for a few seconds takes the stream for frozen and asks for a keyframe (libwebrtc
/// does, about every 3 seconds). Congestion control will feed on these frames too.
const STILL_FRAME_INTERVAL: Duration = Duration::from_millis(250);

/// At most one keyframe per console in this interval, whatever the viewers ask. A keyframe is
/// large: on a congested connection, it brings more losses, and more requests for keyframes;
/// lost packets are asked again (NACK) and sent again (RTX) in the meantime.
const KEYFRAME_INTERVAL: Duration = Duration::from_secs(1);

/// The video bitrate follows the user's estimate when it changes by this share at least...
const BITRATE_STEP: f64 = 0.05;
/// ...and at most this often, unless it falls by `BITRATE_DROP` or more (the connection is
/// congested): a bitrate change resets the rate control of the encoder, which needs a few
/// frames to settle.
const BITRATE_INTERVAL: Duration = Duration::from_millis(500);
const BITRATE_DROP: f64 = 0.15;

/// A screen the guest has not drawn on for this long is idle: it keeps `IDLE_BITRATE`, and
/// the screens in use share the rest.
const IDLE_AFTER: Duration = Duration::from_secs(2);
/// An idle screen's bitrate, in kbit/s: its still frames are nearly empty. At its first
/// update, it is in use again and gets its share at once.
const IDLE_BITRATE: u32 = 500;

/// How often the VM is asked whether it still runs: QEMU's listeners do not say when it goes.
const ALIVE_INTERVAL: Duration = Duration::from_secs(1);

/// How often the clients are told the latency of each screen's frames on the server.
const LATENCY_INTERVAL: Duration = Duration::from_secs(1);

/// How often the rates of each console are reported.
const RATE_INTERVAL: Duration = Duration::from_secs(5);

/// Where an encoder's output goes: to the console's viewers, if it has any.
fn stream_sink(
    console: u32,
    viewers: Option<VideoViewers>,
) -> impl FnMut(&EncodedFrame) + Send + 'static {
    move |frame: &EncodedFrame| {
        // What a keyframe weighs: a large one takes the pacer a while to send, during which
        // no other frame of the screen goes.
        if frame.keyframe {
            info!(console, bytes = frame.data.len(), "keyframe");
        }
        if let Some(viewers) = &viewers {
            transport::fan_out(viewers, frame);
        }
    }
}

/// Log a console's new scanout: at info level when it differs from the previous one (size,
/// format, layout), at debug level otherwise.
fn log_scanout(described: &mut HashMap<u32, String>, console: u32, description: String) {
    if described.get(&console) == Some(&description) {
        debug!(console, scanout = %description, "scanout");
    } else {
        info!(console, scanout = %description, "scanout");
        described.insert(console, description);
    }
}

/// A fourcc as its four characters.
fn fourcc(code: u32) -> String {
    code.to_le_bytes()
        .iter()
        .map(|&b| if b.is_ascii_graphic() { b as char } else { '?' })
        .collect()
}

/// A task aborted when this is dropped: one that follows the VM, whose connection it holds, ends
/// with what started it, an attachment that fails part way included.
struct Aborted(tokio::task::JoinHandle<()>);

impl Drop for Aborted {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A VM the server is attached to. Dropping it detaches from it: its encoders stop, and QEMU
/// forgets its listeners.
pub struct Vm {
    /// What its viewers share.
    pub shared: session::Shared,
    pub name: String,
    /// What is logged of the VM, its viewers' sessions included, is in it.
    pub span: tracing::Span,
    /// Ends the display loop.
    stop: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    display: tokio::task::JoinHandle<()>,
    /// Turns true once the display loop is over, its encoders finished.
    finished: tokio::sync::watch::Receiver<bool>,
    agent: Aborted,
    /// Counted in the metrics while attached.
    _attached: crate::metrics::Held,
}

impl Vm {
    /// The VM is gone (QEMU stopped), or its display loop ended.
    pub fn ended(&self) -> bool {
        *self.shared.vm_stopped.borrow() || self.display.is_finished()
    }

    /// End the display loop.
    fn stop(&self) {
        if let Some(stop) = self.stop.lock().unwrap().take() {
            let _ = stop.send(());
        }
        self.agent.0.abort();
    }

    /// Detach from the VM now, and wait until its encoders are finished: when the server
    /// stops, so that nothing is left playing.
    pub async fn shut_down(&self) {
        self.stop();
        let mut finished = self.finished.clone();
        let _ = finished.wait_for(|finished| *finished).await;
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Attach to the VM behind `attach`, which must be `uuid`, and encode it as `config` says.
/// What it logs, its tasks included, names the VM.
/// `stopped` is notified when the VM stops.
pub async fn start(
    attach: &Attach,
    uuid: &str,
    config: &VmConfig,
    power: Option<crate::vms::power::Control>,
    stopped: Arc<tokio::sync::Notify>,
) -> Result<Vm> {
    let span = info_span!("vm", name = tracing::field::Empty);
    let uuid = uuid.to_ascii_lowercase();
    // The VM's series are this attachment's, until it ends.
    let attachment = crate::metrics::claim_vm(&uuid);
    let started = start_in(
        attach,
        &uuid,
        attachment,
        config,
        power,
        stopped,
        span.clone(),
    )
    .instrument(span)
    .await;
    // Attached only in part: what it started is stopped, and the series it may have made (its
    // guest agent's) go with it, as at the end of the display loop it never reached. No screen
    // has been counted yet: the display loop counts them.
    if started.is_err() {
        crate::metrics::forget_vm(&uuid, attachment, &[]);
    }
    started
}

async fn start_in(
    attach: &Attach,
    uuid: &str,
    attachment: u64,
    config: &VmConfig,
    power: Option<crate::vms::power::Control>,
    stopped: Arc<tokio::sync::Notify>,
    span: tracing::Span,
) -> Result<Vm> {
    let vm_connection = display::attach(attach).await?;
    let vm = VmProxy::new(&vm_connection).await?;
    // The provider found it by its UUID: make sure this is the VM asked for.
    let vm_uuid = vm.uuid().await?.to_ascii_lowercase();
    if !vm_uuid.eq_ignore_ascii_case(uuid) {
        bail!("the VM found for {uuid} is {vm_uuid}");
    }
    let name = vm.name().await?;
    span.record("name", name.as_str());
    let ids = vm.console_ids().await?;
    info!(uuid = %vm_uuid, consoles = ?ids, "attached");

    let (events_tx, mut events) = mpsc::unbounded_channel();
    let mut listeners = Vec::new();
    // The graphic consoles: the guest's screens, by head.
    let mut graphic = Vec::new();
    for &id in &ids {
        let console = display::ConsoleProxy::builder(&vm_connection)
            .path(format!("/org/qemu/Display1/Console_{id}"))
            .build()
            .await?;
        let kind = console.kind().await?;
        // Read before logging: the log's arguments are not held across an await.
        let (label, head) = (console.label().await?, console.head().await?);
        let size = format!("{}x{}", console.width().await?, console.height().await?);
        info!(console = id, %label, head, %kind, %size, "console");
        if kind == "Graphic" {
            graphic.push((head, id, console));
        }
    }
    // The guest's screens, in the order of their heads: one video track each for the viewers,
    // as many as a session carries. The others are not listened to: no viewer could see them,
    // and each would take an encoder.
    graphic.sort_by_key(|(head, id, _)| (*head, *id));
    if graphic.len() > transport::MAX_SCREENS {
        warn!(
            screens = graphic.len(),
            shown = transport::MAX_SCREENS,
            "more guest screens than a session carries: the last ones are not shown"
        );
        graphic.truncate(transport::MAX_SCREENS);
    }
    if graphic.is_empty() {
        bail!("the VM has no graphic console");
    }
    for &(_, id, _) in &graphic {
        listeners.push(display::listen(&vm_connection, id, events_tx.clone()).await?);
        info!(console = id, "listening");
    }
    drop(events_tx);
    let screens: Vec<session::Screen> = graphic
        .iter()
        .map(|&(head, console, _)| session::Screen {
            console,
            head,
            viewers: VideoViewers::default(),
        })
        .collect();
    info!(screens = ?screens.iter().map(|s| s.console).collect::<Vec<_>>(), "guest screens");
    let viewers: HashMap<u32, VideoViewers> = screens
        .iter()
        .map(|s| (s.console, s.viewers.clone()))
        .collect();
    // The screen of each console.
    let screen_of: HashMap<u32, usize> = screens
        .iter()
        .enumerate()
        .map(|(i, s)| (s.console, i))
        .collect();
    let first = screens[0].console;
    let (requests_tx, mut requests) = mpsc::unbounded_channel();
    // The guest's sound, encoded once for every viewer.
    let audio_viewers = SoundViewers::default();
    let audio = audio::start(&vm_connection, audio_viewers.clone()).await?;
    let (pointer_tx, pointer_rx) =
        tokio::sync::watch::channel(vec![pointer::Pointer::default(); screens.len()]);
    // The clipboard, through the guest agent, if the VM has one.
    let clipboard = clipboard::Clipboard::new();
    let usb = crate::guest::usb::Usb::new(vm_connection.clone());
    let consents = crate::guest::consent::Consents::new();
    // The guest's screens at the size and place of the user's monitors.
    let mut layout_screens = Vec::new();
    for (_, id, console) in graphic {
        let ui_info =
            display::ui_info(&vm_connection, &format!("/org/qemu/Display1/Console_{id}")).await;
        layout_screens.push(layout::Screen { console, ui_info });
    }
    // The guest's screens refreshed as often as the video is encoded.
    let refresh = config.settings.framerate.saturating_mul(1000);
    let layout = layout::Layout::start(layout_screens, refresh);
    // The connection to the guest agent, while there is one: what tells the guest its user left.
    let (agent_link, agent) = tokio::sync::watch::channel(None);
    let agent_task = Aborted(tokio::spawn(
        agent::run(
            vm_connection.clone(),
            agent::Users {
                link: agent_link,
                clipboard: clipboard.clone(),
                consents: consents.clone(),
            },
            vm_uuid.clone(),
        )
        .instrument(span.clone()),
    ));
    // How the guest takes the pointer: relative without a tablet.
    let input = qdw_qemu::input::Input::new(&vm_connection, first).await?;
    // Whether the pointer reaches every screen through QEMU's tablet, or the first one only.
    info!(places_anywhere = input.places_anywhere, "pointer");
    let (mode_tx, pointer_mode) = tokio::sync::watch::channel(false);
    // Each screen's latency on the server over the last second, for the clients.
    let (latency_tx, encode_latency) = tokio::sync::watch::channel(vec![None; screens.len()]);
    let mode = Aborted(tokio::spawn(
        input::follow_mode(input.mouse.clone(), mode_tx).instrument(span.clone()),
    ));
    // Turns true when the display loop ends: the VM stopped, unless the server detached.
    let (stopped_tx, stopped_rx) = tokio::sync::watch::channel(false);
    let shared = session::Shared {
        name: name.clone(),
        uuid: vm_uuid.clone(),
        vm_stopped: stopped_rx,
        codec: config.settings.codec,
        full_chroma: config.settings.full_chroma,
        screens: screens.clone(),
        audio_viewers: audio_viewers.clone(),
        mic: audio.mic.clone(),
        requests: requests_tx,
        input,
        pointer: pointer_rx,
        pointer_mode: pointer_mode.clone(),
        encode_latency,
        clipboard: clipboard.clone(),
        usb,
        placement: Arc::default(),
        layout: layout.clone(),
        user: Default::default(),
        agent,
        consents,
        power: power.map(Arc::new),
        bitrates: config.bitrates,
        network: config.network.clone(),
        depths: Default::default(),
    };
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let (finished_tx, finished_rx) = tokio::sync::watch::channel(false);
    // Whether the VM still answers: its listeners do not say when QEMU goes.
    let peer = zbus::fdo::PeerProxy::builder(&vm_connection)
        .destination("org.qemu")
        .path("/org/qemu/Display1/VM")
        .build()
        .await?;
    let gone = Aborted(tokio::spawn(gone(peer).instrument(span.clone())));
    // The VM in the screens' metrics, forgotten with them once detached.
    let metrics_uuid = vm_uuid.clone();
    let metrics_consoles = ids.clone();
    let mut settings = config.settings.clone();
    let display_task = tokio::spawn(
        async move {
            let mut stop = stop_rx;
    let mut last_keyframe: HashMap<u32, Instant> = HashMap::new();
    crate::metrics::bit_depth(&metrics_uuid, settings.ten_bits);
    // The video bitrate, and when it last changed: new encoders start at it.
    let mut bitrate_changed = Instant::now();
    // The video bitrate the user's last estimate allows, for the reports.
    let mut estimated: Option<u32> = None;
    // The last scanout of each console, as logged: virgl sends a new DMA-BUF scanout with every
    // frame, logged at info level only when its description changes.
    let mut described: HashMap<u32, String> = HashMap::new();
    // When the guest last drew on each console, and the consoles in use at the last share.
    let mut last_drawn: HashMap<u32, Instant> = HashMap::new();
    let mut in_use: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
    // How many screens the user's client shows (its monitor layout), once it said: the guest
    // may keep a screen on that the client asked off (viogpu ignores it), and a screen nobody
    // sees is not encoded.
    // `usize::MAX` until the client says. An atomic, though one task uses it: `in_layout` holds
    // it across awaits, and the task must stay `Send`, which a `Cell` held there would break.
    let shown_screens = std::sync::atomic::AtomicUsize::new(usize::MAX);
    let mut layout_wanted = layout.wanted();
    let in_layout = |console: u32| {
        screen_of
            .get(&console)
            .is_none_or(|&screen| screen < shown_screens.load(std::sync::atomic::Ordering::Relaxed))
    };
    // A console is encoded when someone watches it (a paused viewer does not): otherwise its
    // updates cost nothing. A viewer that comes or resumes asks for a keyframe, which encodes
    // the screen as it is.
    let watched = |console: u32| {
        in_layout(console)
            && viewers
                .get(&console)
                .is_some_and(|v| !v.lock().unwrap().is_empty())
    };

    let mut encoders: HashMap<u32, Encoder> = HashMap::new();
    // The size of each console's screen while it is on: the screens share the bitrate by it.
    let mut sizes: HashMap<u32, (u32, u32)> = HashMap::new();
    // The framebuffers QEMU copies in its calls rather than share, by console.
    let mut copies: HashMap<u32, copied::Copied> = HashMap::new();
    // An update that comes before the encoder's next frame slot is not dropped:
    // the console waits in `due`, and its latest framebuffer is encoded at that slot,
    // so the last picture always goes out.
    let mut due: std::collections::HashSet<u32> = std::collections::HashSet::new();
    // Consoles with a new framebuffer not encoded yet. A scanout comes with its full content,
    // so it is encoded on its own, but only once no other event is waiting: when a listener
    // registers, QEMU sends the console's 2D surface, possibly stale, right before the real
    // scanout.
    let mut fresh: std::collections::HashSet<u32> = std::collections::HashSet::new();
    // The screens the guest turned off, until they are shown black.
    let mut off = off::Off::default();
    // Guest updates per console since the last report.
    let mut updates: HashMap<u32, u32> = HashMap::new();
    let mut since = Instant::now();
    let mut report = tokio::time::interval(RATE_INTERVAL);
    let mut gone = gone;
    let mut still = tokio::time::interval(STILL_FRAME_INTERVAL);
    let mut latency_tick = tokio::time::interval(LATENCY_INTERVAL);
    latency_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    still.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        // When the first console waiting for its frame rate may be encoded.
        let next_due = due
            .iter()
            .map(|console| {
                encoders
                    .get(console)
                    .map_or(Duration::ZERO, Encoder::until_next_frame)
            })
            .min();
        let next_black = off.wait(Instant::now());
        let event = tokio::select! {
            event = events.recv() => event,
            Ok(()) = layout_wanted.changed() => {
                let count = layout_wanted.borrow_and_update().as_ref().map(Vec::len);
                let before: Vec<u32> = encoders.keys().copied().filter(|&c| in_layout(c)).collect();
                shown_screens.store(count.unwrap_or(usize::MAX), std::sync::atomic::Ordering::Relaxed);
                debug!(?count, "screens the client shows");
                // A screen shown again needs a keyframe; the bitrate goes to the screens shown.
                for (&console, encoder) in &encoders {
                    if !before.contains(&console) && watched(console) {
                        last_keyframe.insert(console, Instant::now());
                        if let Err(e) = encoder.keyframe() {
                            warn!(console, error = %e, "keyframe not encoded");
                        }
                    }
                }
                share(&encoders, &sizes, &in_use, &in_layout, settings.bitrate);
                continue;
            }
            () = tokio::time::sleep(next_due.unwrap_or_default()), if next_due.is_some() => {
                for console in std::mem::take(&mut due) {
                    if watched(console)
                        && let Some(encoder) = encoders.get(&console)
                        && let Err(e) = encoder.frame()
                    {
                        warn!(console, error = %e, "frame not encoded");
                    }
                }
                continue;
            }
            () = tokio::time::sleep(next_black.unwrap_or_default()), if next_black.is_some() => {
                for (console, (width, height)) in off.take_due(Instant::now()) {
                    info!(console, "off: shown black");
                    // Kept as any framebuffer: a viewer that comes or resumes gets it too. The
                    // encoder is gone if the last scanout could not be encoded.
                    let shown = encoder_of(&mut encoders, console, &settings, viewers.get(&console).cloned())
                        .and_then(|encoder| {
                            encoder.set_black(width, height)?;
                            if watched(console) { encoder.frame() } else { Ok(()) }
                        });
                    if let Err(e) = shown {
                        warn!(console, error = %format!("{e:#}"), "not shown black");
                    }
                }
                continue;
            }
            _ = still.tick() => {
                // An estimate that came too soon after the last change is taken now: the
                // estimate comes only when it changes, and a steady one would never be taken.
                if let Some(bitrate) = estimated.and_then(|e| bitrate_due(e, settings.bitrate, bitrate_changed.elapsed())) {
                    debug!(from = settings.bitrate, to = bitrate, "video bitrate");
                    settings.bitrate = bitrate;
                    bitrate_changed = Instant::now();
                    share(&encoders, &sizes, &in_use, &in_layout, bitrate);
                }
                // A screen that turned idle gives its share back.
                let now_in_use = busy(&last_drawn);
                if now_in_use != in_use {
                    in_use = now_in_use;
                    share(&encoders, &sizes, &in_use, &in_layout, settings.bitrate);
                }
                // A frame pushed just after a tick is a bit less than one interval old at the
                // next one: hence the margin, or every other tick would be skipped. No more
                // often than the frame rate either, below 4 frames a second.
                for (console, encoder) in &encoders {
                    let still_after = STILL_FRAME_INTERVAL.mul_f32(0.8).max(encoder.frame_interval());
                    if watched(*console) && encoder.since_last_frame() >= still_after
                        && let Err(e) = encoder.frame()
                    {
                        warn!(console, error = %e, "still frame not encoded");
                    }
                }
                continue;
            }
            _ = latency_tick.tick() => {
                let mut latencies = vec![None; screen_of.len()];
                for (console, encoder) in &encoders {
                    if let Some(&screen) = screen_of.get(console) {
                        latencies[screen] = encoder.take_latency();
                    }
                }
                if latencies.iter().any(Option::is_some) {
                    latency_tx.send_replace(latencies);
                }
                continue;
            }
            _ = report.tick() => {
                // The user's bandwidth estimate, as the video bitrate it allows, and the video
                // bitrate the screens share: they differ by a step not taken yet.
                if let Some(estimated) = estimated {
                    info!(estimated_kbit_per_second = estimated, video_kbit_per_second = settings.bitrate, "bitrate");
                }
                report_rates(&metrics_uuid, &encoders, &mut updates, since.elapsed());
                since = Instant::now();
                continue;
            }
            Some(request) = requests.recv() => {
                match request {
                    Request::Bitrate { bitrate } => {
                        estimated = Some(bitrate);
                        if let Some(bitrate) = bitrate_due(bitrate, settings.bitrate, bitrate_changed.elapsed()) {
                            debug!(from = settings.bitrate, to = bitrate, "video bitrate");
                            settings.bitrate = bitrate;
                            bitrate_changed = Instant::now();
                            share(&encoders, &sizes, &in_use, &in_layout, bitrate);
                        }
                    }
                    Request::TenBits(ten_bits) => {
                        if settings.codec.has_ten_bits() && settings.ten_bits != ten_bits {
                            info!(ten_bits, "video depth");
                            settings.ten_bits = ten_bits;
                            crate::metrics::bit_depth(&metrics_uuid, ten_bits);
                            for (console, encoder) in encoders.iter_mut() {
                                if let Err(e) = encoder.restart(&settings) {
                                    warn!(console, error = %format!("{e:#}"), "encoder not restarted");
                                }
                            }
                            // The new encoders start at the whole bitrate: each screen gets its
                            // share again.
                            share(&encoders, &sizes, &in_use, &in_layout, settings.bitrate);
                        }
                    }
                    Request::Keyframe { console } => {
                        let due = last_keyframe.get(&console).is_none_or(|t| t.elapsed() >= KEYFRAME_INTERVAL);
                        if !due {
                            debug!(console, "keyframe request within the interval: dropped");
                        }
                        // A screen the client does not show is not encoded: its track gets no
                        // frame, for which a receiver asks a keyframe every few seconds.
                        if due && watched(console) && let Some(encoder) = encoders.get(&console) {
                            info!(console, "keyframe requested");
                            last_keyframe.insert(console, Instant::now());
                            if let Err(e) = encoder.keyframe() {
                                warn!(console, error = %e, "keyframe not encoded");
                            }
                        }
                    }
                }
                continue;
            }
            _ = &mut stop => break,
            _ = &mut gone.0 => break,
        };
        let Some(event) = event else {
            warn!("the display listeners are gone");
            break;
        };
        // The console the guest drew on, if it did.
        let mut drawn = None;
        // The screens on changed: they share the bitrate anew.
        let mut rebalance = false;
        match event {
            DisplayEvent::Scanout {
                console,
                width,
                height,
                stride,
                pixman_format,
                data,
            } => {
                log_scanout(
                    &mut described,
                    console,
                    format!("copied, {width}x{height}, stride {stride}, pixman {pixman_format:#x}"),
                );
                fresh.insert(console);
                off.turned_on(console);
                if let Some(&screen) = screen_of.get(&console) {
                    layout.shown(screen, width, height);
                }
                sizes.insert(console, (width, height));
                rebalance = true;
                let result = copied::Copied::new(width, height, stride, &data).and_then(|copy| {
                    let fd = copy.fd()?;
                    scanout(
                        viewers.get(&console).cloned(),
                        &settings,
                        &mut encoders,
                        console,
                        width,
                        height,
                        Source::Shared {
                            fd: &fd,
                            offset: 0,
                            stride: copy.stride(),
                            pixman_format,
                        },
                    )?;
                    copies.insert(console, copy);
                    Ok(())
                });
                if let Err(e) = result {
                    warn!(console, error = %format!("{e:#}"), "not encoded");
                    copies.remove(&console);
                    if let Some(encoder) = encoders.remove(&console) {
                        tokio::task::spawn_blocking(move || encoder.finish());
                    }
                }
            }
            DisplayEvent::ScanoutMap {
                console,
                fd,
                offset,
                width,
                height,
                stride,
                pixman_format,
            } => {
                log_scanout(
                    &mut described,
                    console,
                    format!("shared memory, {width}x{height}, stride {stride}, pixman {pixman_format:#x}"),
                );
                fresh.insert(console);
                off.turned_on(console);
                copies.remove(&console);
                if let Some(&screen) = screen_of.get(&console) {
                    layout.shown(screen, width, height);
                }
                sizes.insert(console, (width, height));
                rebalance = true;
                if let Err(e) = scanout(
                    viewers.get(&console).cloned(),
                    &settings,
                    &mut encoders,
                    console,
                    width,
                    height,
                    Source::Shared {
                        fd: &fd,
                        offset,
                        stride,
                        pixman_format,
                    },
                ) {
                    warn!(console, error = %format!("{e:#}"), "not encoded");
                    if let Some(encoder) = encoders.remove(&console) {
                        tokio::task::spawn_blocking(move || encoder.finish());
                    }
                }
            }
            DisplayEvent::ScanoutDmabuf {
                console,
                planes,
                width,
                height,
                fourcc: code,
                modifier,
                y0_top,
            } => {
                log_scanout(
                    &mut described,
                    console,
                    format!(
                        "DMA-BUF, {width}x{height}, {}, modifier {modifier:#x}, offsets {:?}, strides {:?}, y0_top {y0_top}",
                        fourcc(code),
                        planes.iter().map(|p| p.offset).collect::<Vec<_>>(),
                        planes.iter().map(|p| p.stride).collect::<Vec<_>>(),
                    ),
                );
                fresh.insert(console);
                off.turned_on(console);
                copies.remove(&console);
                if let Some(&screen) = screen_of.get(&console) {
                    layout.shown(screen, width, height);
                }
                sizes.insert(console, (width, height));
                rebalance = true;
                if let Err(e) = scanout(
                    viewers.get(&console).cloned(),
                    &settings,
                    &mut encoders,
                    console,
                    width,
                    height,
                    Source::Dmabuf {
                        planes: &planes,
                        fourcc: code,
                        modifier,
                        y0_top,
                    },
                ) {
                    warn!(console, error = %format!("{e:#}"), "not encoded");
                    if let Some(encoder) = encoders.remove(&console) {
                        tokio::task::spawn_blocking(move || encoder.finish());
                    }
                }
            }
            DisplayEvent::Update {
                console,
                x,
                y,
                width,
                height,
                stride,
                data,
                ..
            } => {
                debug!(console, x, y, size = %format!("{width}x{height}"), "update (copied)");
                match copies.get(&console) {
                    Some(copy) => match copy.update(x, y, width, height, stride, &data) {
                        Ok(()) => drawn = Some(console),
                        Err(e) => warn!(console, error = %format!("{e:#}"), "update not applied"),
                    },
                    None => debug!(console, "update without a copied framebuffer"),
                }
            }
            DisplayEvent::UpdateDmabuf {
                console,
                x,
                y,
                width,
                height,
            }
            | DisplayEvent::UpdateMap {
                console,
                x,
                y,
                width,
                height,
            } => {
                debug!(console, x, y, size = %format!("{width}x{height}"), "update");
                drawn = Some(console);
            }
            DisplayEvent::Disable { console } => {
                info!(console, "disabled");
                // A mode change disables the head for a moment: keep the encoder for when it
                // comes back. One that stays off is shown black (see `off`).
                if let Some(encoder) = encoders.get_mut(&console) {
                    encoder.clear_framebuffer();
                }
                if let Some(size) = sizes.remove(&console) {
                    off.turned_off(console, size, Instant::now());
                }
                // The head shows nothing now: a layout that wants it on is not met.
                if let Some(&screen) = screen_of.get(&console) {
                    layout.shown(screen, 0, 0);
                }
                rebalance = true;
            }
            DisplayEvent::MouseSet {
                console,
                x,
                y,
                visible,
            } => {
                debug!(console, x, y, visible, "pointer");
                if let Some(&screen) = screen_of.get(&console) {
                    // Its moves wake the viewers only when they draw it: while it is relative.
                    let relative = *pointer_mode.borrow();
                    let position = Some((x, y));
                    pointer_tx.send_if_modified(|pointers| {
                        let pointer = &mut pointers[screen];
                        pointer.set_at = Some(Instant::now());
                        let shown = std::mem::replace(&mut pointer.visible, visible) != visible;
                        let moved = std::mem::replace(&mut pointer.position, position) != position;
                        shown || (relative && moved)
                    });
                }
            }
            DisplayEvent::CursorDefine {
                console,
                width,
                height,
                hot_x,
                hot_y,
                data,
            } => {
                debug!(console, size = %format!("{width}x{height}"), hot_x, hot_y, "pointer shape");
                if let Some(&screen) = screen_of.get(&console) {
                    match pointer::shape(width, height, hot_x, hot_y, &data) {
                        Some(shape) => pointer_tx.send_modify(|pointers| {
                            pointers[screen].shape = Some(std::sync::Arc::new(shape))
                        }),
                        None => warn!(
                            console,
                            bytes = data.len(),
                            "pointer shape of an unexpected size"
                        ),
                    }
                }
            }
        }
        if let Some(console) = drawn {
            last_drawn.insert(console, Instant::now());
            // A screen in use again gets its share before its frame.
            if !in_use.contains(&console) {
                in_use = busy(&last_drawn);
                rebalance = true;
            }
        }
        if rebalance {
            share(&encoders, &sizes, &in_use, &in_layout, settings.bitrate);
        }
        if let Some(console) = drawn {
            *updates.entry(console).or_default() += 1;
            fresh.remove(&console);
            if watched(console)
                && let Some(encoder) = encoders.get(&console)
            {
                if !encoder.until_next_frame().is_zero() {
                    due.insert(console);
                } else if let Err(e) = encoder.frame() {
                    warn!(console, error = %e, "frame not encoded");
                }
            }
        }
        if events.is_empty() {
            for console in fresh.drain() {
                if watched(console)
                    && let Some(encoder) = encoders.get(&console)
                    && let Err(e) = encoder.frame()
                {
                    warn!(console, error = %e, "frame not encoded");
                }
            }
        }
    }
    // The watches on the VM go with the loop: they hold the VM's connection.
    drop(gone);
    drop(mode);
    stopped_tx.send_replace(true);
    stopped.notify_one();
    // What hangs on the VM goes first: its listeners, its sound, and the layout task, which
    // would ask a VM gone for its screen sizes for as long as it is held.
    drop(listeners);
    drop(audio);
    drop(layout);
    // Finishing an encoder waits for its stream's end, up to seconds: off the async threads,
    // where it would hold the sessions just told the VM stopped; all at once.
    let finished: Vec<_> = encoders
        .drain()
        .map(|(_, encoder)| tokio::task::spawn_blocking(move || encoder.finish()))
        .collect();
    for finished in finished {
        let _ = finished.await;
    }
    crate::metrics::forget_vm(&metrics_uuid, attachment, &metrics_consoles);
    finished_tx.send_replace(true);

        }
        .instrument(span.clone()),
    );
    Ok(Vm {
        shared,
        name,
        span,
        stop: std::sync::Mutex::new(Some(stop_tx)),
        finished: finished_rx,
        display: display_task,
        agent: agent_task,
        _attached: crate::metrics::vm_attached(),
    })
}

/// Wait until the VM is gone: asked every `ALIVE_INTERVAL` whether it runs, it answers with an
/// error (no `org.qemu` on its bus, the bus or the peer-to-peer connection gone). Apart from
/// the display loop, which a slow answer does not hold; and a slow answer, QEMU's main loop
/// busy, is not a VM gone.
async fn gone(peer: zbus::fdo::PeerProxy<'static>) {
    loop {
        tokio::time::sleep(ALIVE_INTERVAL).await;
        if let Err(e) = peer.ping().await {
            warn!(error = %e, "the VM stopped");
            return;
        }
    }
}

/// The video bitrate to take now for the user's `estimate` (both in kbit/s), from `current`,
/// `since` the last change: the estimate as it is (it probes the link, str0m's GCC, so it does
/// not rise without evidence while the screens send little), when it moved by `BITRATE_STEP`
/// at least, and either fell by `BITRATE_DROP` (the link is congested: at once) or
/// `BITRATE_INTERVAL` passed; `None` otherwise.
fn bitrate_due(estimate: u32, current: u32, since: Duration) -> Option<u32> {
    let current = f64::from(current.max(1));
    let change = (f64::from(estimate) - current).abs() / current;
    let congested = f64::from(estimate) <= current * (1.0 - BITRATE_DROP);
    (change >= BITRATE_STEP && (congested || since >= BITRATE_INTERVAL)).then_some(estimate)
}

/// The consoles the guest drew on within `IDLE_AFTER`.
fn busy(last_drawn: &HashMap<u32, Instant>) -> std::collections::BTreeSet<u32> {
    last_drawn
        .iter()
        .filter(|(_, at)| at.elapsed() < IDLE_AFTER)
        .map(|(&console, _)| console)
        .collect()
}

/// Share the video bitrate, `total` kbit/s, among the screens that are on and shown (see
/// `in_layout`): an idle screen
/// keeps `IDLE_BITRATE` (at most an even share), and the screens in use share the rest by
/// their area; with none in use, all share it by area.
fn share(
    encoders: &HashMap<u32, Encoder>,
    sizes: &HashMap<u32, (u32, u32)>,
    in_use: &std::collections::BTreeSet<u32>,
    in_layout: &dyn Fn(u32) -> bool,
    total: u32,
) {
    let on: Vec<(u32, f64)> = encoders
        .keys()
        .filter(|&&c| in_layout(c))
        .filter_map(|c| {
            sizes
                .get(c)
                .map(|&(w, h)| (*c, f64::from(w) * f64::from(h)))
        })
        .collect();
    for (console, bitrate) in shares(&on, in_use, total) {
        debug!(console, bitrate, "screen bitrate");
        if let Some(encoder) = encoders.get(&console) {
            encoder.set_bitrate(bitrate.max(1));
        }
    }
}

/// The bitrate of each screen that is on, given by its console and area: see [`share`].
fn shares(
    on: &[(u32, f64)],
    in_use: &std::collections::BTreeSet<u32>,
    total: u32,
) -> Vec<(u32, u32)> {
    let Ok(count) = u32::try_from(on.len()) else {
        return Vec::new();
    };
    if count == 0 {
        return Vec::new();
    }
    let active = |c: &u32| in_use.is_empty() || in_use.contains(c);
    let idle = on.iter().filter(|(c, _)| !active(c)).count() as u32;
    let idle_bitrate = IDLE_BITRATE.min(total / count);
    let rest = total.saturating_sub(idle_bitrate * idle);
    let area: f64 = on.iter().filter(|(c, _)| active(c)).map(|(_, a)| a).sum();
    on.iter()
        .map(|&(console, a)| {
            let bitrate = if active(&console) {
                (f64::from(rest) * a / area.max(1.)) as u32
            } else {
                idle_bitrate
            };
            (console, bitrate)
        })
        .collect()
}

/// Where a console's new framebuffer is.
enum Source<'a> {
    /// GPU memory: a single linear plane.
    Dmabuf {
        planes: &'a [display::Plane],
        fourcc: u32,
        modifier: u64,
        /// QEMU's flag: the rows go from the bottom (see `Encoder::set_framebuffer`).
        y0_top: bool,
    },
    /// Memory shared with QEMU, or our copy of it.
    Shared {
        fd: &'a std::os::fd::OwnedFd,
        offset: u32,
        stride: u32,
        pixman_format: u32,
    },
}

/// `DRM_FORMAT_MOD_INVALID` (drm_fourcc.h): no modifier given, the buffer's layout implicit.
const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// The layout of a single-plane DMA-BUF of `width` 32-bit pixels, rows of `stride` bytes, that
/// QEMU gave with `modifier`: the DRM format modifier, 0 when linear; none when it is unknown.
/// QEMU names the layout of what it exports from OpenGL, but gives no modifier for a blob
/// scanout's udmabuf (`virtio_gpu_create_dmabuf`, in hw/display/virtio-gpu-udmabuf.c, sets
/// `DRM_FORMAT_MOD_INVALID`): a udmabuf is the guest's memory, which knows no tiling, so it is
/// linear, its rows at least as long as their pixels.
fn buffer_layout(modifier: u64, stride: u32, width: u32) -> Option<u64> {
    match modifier {
        MOD_INVALID => (u64::from(stride) >= u64::from(width) * 4).then_some(0),
        modifier => Some(modifier),
    }
}

/// The encoder of `console`: a new one if it has none.
fn encoder_of<'a>(
    encoders: &'a mut HashMap<u32, Encoder>,
    console: u32,
    settings: &Settings,
    viewers: Option<VideoViewers>,
) -> Result<&'a mut Encoder> {
    Ok(match encoders.entry(console) {
        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(Encoder::new(settings, stream_sink(console, viewers))?)
        }
    })
}

/// A console has a new framebuffer: encode it from now on, with a new encoder if it has none.
fn scanout(
    viewers: Option<VideoViewers>,
    settings: &Settings,
    encoders: &mut HashMap<u32, Encoder>,
    console: u32,
    width: u32,
    height: u32,
    source: Source,
) -> Result<()> {
    // Check the framebuffer before making an encoder for it.
    match &source {
        Source::Dmabuf {
            planes, modifier, ..
        } => {
            if planes.len() != 1 {
                bail!("{} planes, one expected", planes.len())
            }
            if buffer_layout(*modifier, planes[0].stride, width).is_none() {
                bail!("no modifier, and rows shorter than their pixels");
            }
        }
        Source::Shared { pixman_format, .. } => {
            if qdw_screen::encode::pixman_format(*pixman_format).is_none() {
                bail!("pixman format {pixman_format:#x} not handled");
            }
        }
    }
    let encoder = encoder_of(encoders, console, settings, viewers)?;
    match source {
        Source::Dmabuf {
            planes,
            fourcc,
            modifier,
            y0_top,
        } => {
            let plane = &planes[0];
            let modifier =
                buffer_layout(modifier, plane.stride, width).context("framebuffer layout")?;
            encoder.set_framebuffer(
                &plane.fd,
                width,
                height,
                fourcc,
                modifier,
                plane.offset,
                plane.stride,
                y0_top,
            )
        }
        Source::Shared {
            fd,
            offset,
            stride,
            pixman_format,
        } => {
            let format = qdw_screen::encode::pixman_format(pixman_format)
                .ok_or_else(|| anyhow::anyhow!("pixman format {pixman_format:#x}"))?;
            encoder.set_shared_framebuffer(fd, width, height, format, offset, stride)
        }
    }
}

/// Log the rates of each active console over the last `elapsed`, and count them in the VM
/// `uuid`'s metrics.
fn report_rates(
    uuid: &str,
    encoders: &HashMap<u32, Encoder>,
    updates: &mut HashMap<u32, u32>,
    elapsed: Duration,
) {
    let secs = elapsed.as_secs_f64();
    for (&console, encoder) in encoders {
        let produced = encoder.take_counters();
        let guest = updates.remove(&console).unwrap_or(0);
        if guest == 0 && produced.frames == 0 && produced.dropped == 0 {
            continue;
        }
        let metrics = crate::metrics::metrics();
        let screen = crate::metrics::ScreenLabels {
            vm: uuid.to_owned(),
            console,
        };
        metrics
            .guest_updates
            .get_or_create(&screen)
            .inc_by(u64::from(guest));
        metrics
            .frames
            .get_or_create(&screen)
            .inc_by(produced.frames);
        metrics
            .dropped_frames
            .get_or_create(&screen)
            .inc_by(produced.dropped);
        metrics
            .encoded_bytes
            .get_or_create(&screen)
            .inc_by(produced.bytes);
        // The mean over the frames, times the frames: their sum.
        metrics
            .encode_time
            .get_or_create(&screen)
            .inc_by(produced.latency.as_secs_f64() * produced.frames as f64);
        let ms = |d: Duration| format!("{:.1}", d.as_secs_f64() * 1000.0);
        info!(
            console,
            updates_per_second = format!("{:.1}", f64::from(guest) / secs),
            frames_per_second = format!("{:.1}", produced.frames as f64 / secs),
            dropped_per_second = format!("{:.1}", produced.dropped as f64 / secs),
            kbit_per_second = format!("{:.0}", produced.bytes as f64 * 8.0 / 1000.0 / secs),
            // What it was asked for, its share of the video bitrate.
            target_kbit_per_second = encoder.bitrate(),
            // From the frame asked for to its encoding handed to the transport: a guest that
            // draws faster than the frame rate waits up to a frame interval more, not counted.
            encode_ms = ms(produced.latency),
            encode_max_ms = ms(produced.latency_max),
            "rates"
        );
    }
    updates.clear();
}

#[cfg(test)]
mod tests {

    /// Linear buffers: explicit, or a blob's udmabuf without a modifier; a tiled one keeps its
    /// modifier.
    #[test]
    fn framebuffer_layouts() {
        // The Windows guest's blob at 1716x1304: XR24, no modifier, rows of 1716 * 4 bytes.
        assert_eq!(buffer_layout(MOD_INVALID, 6864, 1716), Some(0));
        // QEMU's OpenGL export, linear and aligned.
        assert_eq!(buffer_layout(0, 6912, 1716), Some(0));
        // No modifier, rows shorter than their pixels: not a linear frame of that width.
        assert_eq!(buffer_layout(MOD_INVALID, 6860, 1716), None);
        // I915_FORMAT_MOD_X_TILED (a Linux guest's blob at 3308x1302), and Intel's 4-tiled
        // (I915_FORMAT_MOD_4_TILED).
        for tiled in [0x0100_0000_0000_0001, 0x0100_0000_0000_0009] {
            assert_eq!(buffer_layout(tiled, 13312, 3308), Some(tiled));
        }
    }
    use super::*;

    /// An estimate is taken when it moved enough: at once when it falls far, else once the
    /// interval since the last change passed; one that came too soon is taken later.
    #[test]
    fn estimates_are_taken_when_due() {
        let soon = BITRATE_INTERVAL / 2;
        // Too soon, and not a fall: later.
        assert_eq!(bitrate_due(29_850, 10_000, soon), None);
        assert_eq!(bitrate_due(29_850, 10_000, BITRATE_INTERVAL), Some(29_850));
        // A fall of 10 %: not congested, it waits as well; of 20 %, at once.
        assert_eq!(bitrate_due(9_000, 10_000, soon), None);
        assert_eq!(bitrate_due(9_000, 10_000, BITRATE_INTERVAL), Some(9_000));
        assert_eq!(bitrate_due(8_000, 10_000, soon), Some(8_000));
        // Within the step: never.
        assert_eq!(bitrate_due(10_400, 10_000, BITRATE_INTERVAL * 10), None);
    }

    /// The screens in use share what the idle ones leave, by area; with none in use, all do.
    #[test]
    fn idle_screens_keep_little() {
        let on = [(0, 3440. * 1440.), (1, 1920. * 1200.)];
        let in_use: std::collections::BTreeSet<u32> = [0].into();
        assert_eq!(shares(&on, &in_use, 20_000), [(0, 19_500), (1, 500)]);
        // Both in use, or neither: by area.
        let both: std::collections::BTreeSet<u32> = [0, 1].into();
        let by_area = shares(&on, &both, 20_000);
        assert_eq!(by_area, shares(&on, &Default::default(), 20_000));
        assert_eq!(by_area, [(0, 13_650), (1, 6_349)]);
        // Never more than an even share for an idle screen, nor more than the total.
        assert_eq!(shares(&on, &in_use, 600), [(0, 300), (1, 300)]);
    }
}
