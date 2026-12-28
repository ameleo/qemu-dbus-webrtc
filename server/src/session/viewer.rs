// SPDX-License-Identifier: MPL-2.0

//! One viewer's session: its WebRTC peer connection, and what goes between it and the guest.

use std::sync::Arc;

use anyhow::Result;
use tokio::sync::{OwnedSemaphorePermit, mpsc, oneshot, watch};
use tracing::{Instrument, debug, info, warn};

use qdw_protocol::fragment::{self, Reassembler};
use qdw_protocol::v1::camera_message::Message as CameraIn;
use qdw_protocol::v1::{
    BandwidthEstimate, CameraAdded, CameraControlValue, CameraMessage, CameraStart, CameraStop,
    Control, ControlMessage, ControlRequest, DeviceMap, EncodeLatency, Ended, Input, IppMessage,
    Microphone, MonitorLayout, PointerMode, Power, PowerAction, PowerDone, SessionDescription,
    VideoPause, Waiting, client_message, control_message, ended, server_message,
};
use qdw_protocol::{MAX_CLIPBOARD, Message};

use super::shared::{Request, Shared};
use super::signalling::{Rights, Socket, close, receive, refuse, report_path, send};
use crate::guest::clipboard::{ViewerClipboard, ViewerFollow};
use crate::guest::consent::{Granted, GrantedView, Kind, Refused};
use crate::guest::usb::{CameraCall, UsbFollow, ViewerUsb};
use crate::guest::uvc;
use crate::host::exchanges::Exchanges;
use crate::session::inbox;
use crate::session::input::ViewerInput;
use crate::session::layout::Size;
use crate::session::pointer::{self, Pointer};
use crate::session::transport::{Channel, Session, Signal, Start};
use crate::vms::{Client, power};

/// The addresses of the host's public name or address, for a session's candidates: none when
/// it does not resolve, the session then reachable on the host's own addresses only.
async fn public_addresses(name: &str) -> Vec<std::net::IpAddr> {
    match tokio::net::lookup_host((name, 0)).await {
        Ok(addresses) => {
            let mut ips: Vec<std::net::IpAddr> = addresses.map(|a| a.ip()).collect();
            ips.dedup();
            ips
        }
        Err(e) => {
            warn!(name, error = %e, "public address not resolved: the session announces none");
            Vec::new()
        }
    }
}

/// The STUN server's address, the first its name resolves to, IPv4 first (the host's NAT is
/// on IPv4): none when it does not resolve, the session then without a reflexive address.
async fn stun_server(server: &str) -> Option<std::net::SocketAddr> {
    match tokio::net::lookup_host(server).await {
        Ok(addresses) => {
            let addresses: Vec<std::net::SocketAddr> = addresses.collect();
            addresses
                .iter()
                .find(|a| a.is_ipv4())
                .or(addresses.first())
                .copied()
        }
        Err(e) => {
            warn!(server, error = %e, "STUN server not resolved");
            None
        }
    }
}

/// How a viewer's session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Departure {
    /// The client said it leaves (`Leave`), or, for a shadow client, the user left.
    Left,
    /// The connection ended without a `Leave`: the client may come back.
    Lost,
    /// Another client took the session over.
    TakenOver,
    /// The server stops.
    ServerStopping,
    /// The VM stopped.
    VmStopped,
    /// To a shadow client: the guest's user stopped being watched, or their consent no longer
    /// holds.
    ConsentStopped,
    /// The sign-in's lifetime is over: the user signs in again.
    Expired,
    /// The user signed out of the portal session it was opened with.
    SignedOut,
    /// The connection broker withdrew the user's access.
    Revoked,
}

/// The session of a client of the VM: `codecs` it decodes, from its hello, whether it only
/// watches, and what else it may do (`rights`). Returns how it ended, and the id of its user
/// (`None` for a shadow client, or a session that did not start). A session signed in with an
/// account ends at `expires`, or when `signed_out` turns true.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn viewer(
    mut socket: Socket,
    client: &Client,
    codecs: Vec<String>,
    shadow: bool,
    rights: Rights,
    audited: crate::host::audit::Client,
    server_stopping: watch::Receiver<bool>,
    expires: Option<tokio::time::Instant>,
    signed_out: watch::Receiver<bool>,
) -> (Result<Departure>, Option<u64>) {
    let stopping = server_stopping.clone();
    let shared = client.shared().clone();
    let exchanges = exchanges_of(&rights, shadow);

    // A shadow client watches only once the user signed in to the guest agreed, before anything
    // of the guest reaches it.
    let watching = if shadow {
        let answered = tokio::select! {
            biased;
            () = turned(signed_out.clone()) => None,
            answered = consented(&mut socket, &shared, &rights.who) => Some(answered),
        };
        let Some(answered) = answered else {
            info!("the user signed out of the portal before the guest's user answered");
            end_early(&mut socket, ended::Reason::Expired).await;
            return (Ok(Departure::SignedOut), None);
        };
        match answered {
            Ok(granted) => Some(granted),
            Err(NotWatching { revoked: true, .. }) => {
                info!("the broker withdrew the user's access before the guest's user answered");
                end_early(&mut socket, ended::Reason::Revoked).await;
                return (Ok(Departure::Revoked), None);
            }
            Err(NotWatching {
                message, refused, ..
            }) => {
                // Refused on the guest's side, not a client that left meanwhile.
                if refused {
                    audited.refused("consent");
                }
                refuse(&mut socket, &message).await;
                return (Err(anyhow::anyhow!(message)), None);
            }
        }
    } else {
        None
    };
    // The video in 10 bits if this viewer and all the others decode it.
    let deep = codecs.iter().any(|c| shared.codec.deep_by(c));
    let (depth_id, ten_bits) = shared.depths.join(deep);
    let _ = shared.requests.send(Request::TenBits(ten_bits));
    let (signals_tx, mut signals) = inbox::channel(SIGNALS_WAITING);
    let requests = shared.requests.clone();
    let consoles: Vec<u32> = shared.screens.iter().map(|s| s.console).collect();
    let public = match &shared.network.public_address {
        Some(name) => public_addresses(name).await,
        None => Vec::new(),
    };
    let stun = match &shared.network.stun {
        Some(server) => stun_server(server).await,
        None => None,
    };
    let started = Session::start(
        Start {
            codec: shared.codec,
            full_chroma: shared.full_chroma,
            // The depth the encoders take now. A known limit: when it changes later (another
            // viewer comes or goes), the stream's HEVC profile changes and the offer, made once,
            // does not say it: the session does not renegotiate.
            ten_bits,
            viewers: shared.screens.iter().map(|s| s.viewers.clone()).collect(),
            audio_viewers: shared.audio_viewers.clone(),
            mic: (!shadow && exchanges.microphone).then(|| shared.mic.clone()),
            bitrates: shared.bitrates,
            udp_ports: shared.network.udp_ports,
            mux: shared.network.udp_port.map(crate::network::mux::shared),
            public,
            stun,
        },
        signals_tx,
        move |screen| {
            if let Some(&console) = consoles.get(screen) {
                let _ = requests.send(Request::Keyframe { console });
            }
        },
    );
    // A session that does not start leaves like one that ends: its depth no longer counts (or
    // the VM would encode in 8 bits for all those after it), and the client is told a failure.
    let session = match started {
        Ok(session) => session,
        Err(e) => {
            let _ = shared
                .requests
                .send(Request::TenBits(shared.depths.leave(depth_id)));
            close(&mut socket, axum::extract::ws::close_code::ERROR).await;
            return (Err(e), None);
        }
    };
    // A user who signed out meanwhile takes the VM from nobody.
    let taken = tokio::select! {
        biased;
        () = turned(signed_out.clone()) => None,
        user = async {
            match shadow {
                true => None,
                false => Some(shared.user.take_over().await),
            }
        } => Some(user),
    };
    let Some(user) = taken else {
        info!("the user signed out of the portal before the session started");
        drop(session);
        let _ = shared
            .requests
            .send(Request::TenBits(shared.depths.leave(depth_id)));
        end_early(&mut socket, ended::Reason::Expired).await;
        return (Ok(Departure::SignedOut), None);
    };
    info!(shadow, "viewer session");
    let _counted = crate::metrics::session(shadow);
    // What this client receives, in `qdw_session_video`, while the session lasts.
    let _video = crate::metrics::session_video(&shared.uuid, shadow);
    // In the audit trail once the session started (for a shadow client, once the guest's user
    // agreed), and out when this is dropped, however it ends.
    let account = audited.account().to_owned();
    let session_audit = audited.session(shadow);
    // The user's USB devices, as many at once as the VM has slots: the VM's definition decides
    // (its usb-redir slots, and their filter), what the session may exchange, and the guest's own
    // policies.
    let usb_slots = if exchanges.takes_slots() {
        shared.usb.slots().await
    } else {
        0
    };
    let (usb, usb_follow) = shared
        .usb
        .viewer(account, session_audit.devices(), exchanges);
    let (clipboard, clip) = shared.clipboard.viewer(exchanges);
    let mut state = ViewerState {
        input: ViewerInput::new(
            shared.input.clone(),
            shared.screens.iter().map(|s| s.head).collect(),
            shared.pointer.clone(),
            shared.layout.shown_sizes(),
            shared.layout.wanted(),
            shared.placement.clone(),
        ),
        clipboard,
        usb,
    };
    // The user finds the guest's screens on, as at a physical PC; a shadow client leaves the
    // guest as it is.
    if !shadow {
        state.input.wake().await;
    }
    let (user_id, taken_over) = user.unzip();
    // The session waits on the client and on calls to the VM, seconds at times. What ends it is
    // watched beside it, and drops it whatever it waits on: a user whose right to watch or to use
    // the VM is over must not keep it by holding the session up. When the VM stops, a call may
    // only fail when its bus goes, seconds later: the display loop sees it stop before.
    let mut watching = watching;
    let consent = watching.as_ref().map(Granted::view);
    let mut vm_stopped = shared.vm_stopped.clone();
    let over = Over {
        taken_over,
        watching: watching.as_mut(),
        server_stopping,
        vm_stopped: vm_stopped.clone(),
        expires,
        signed_out,
        cut: socket.cut(),
        overflowed: signals.overflowed(),
    };
    let ended = until_over(
        over,
        run(
            &mut socket,
            &session,
            &mut signals,
            &mut state,
            Follow {
                pointer: shared.pointer.clone(),
                pointer_mode: shared.pointer_mode.clone(),
                encode_latency: shared.encode_latency.clone(),
                clip,
                usb: usb_follow,
                usb_slots,
                exchanges,
                user: !shadow,
                power_actions: power_actions(&rights, shadow, shared.power.as_deref()),
                consent,
                who: rights.who,
            },
            &shared,
        ),
    )
    .await;
    // The peer connection goes first: nothing more of the guest reaches the client from here,
    // while why it ended is looked for and the client is told, however slowly it reads.
    drop(session);
    // The guest's user is no longer watched.
    drop(watching);
    // Its USB devices leave the guest, their slots free for the next user (one who took the
    // session over may be waiting for them): closing the slots' streams asks nothing of the VM.
    state.usb.release();
    // A VM that stops (shut down, powered off) may break the session before the display loop
    // sees it stop: a failure then is the VM stopping, a normal end the client does not retry.
    let ended = match ended {
        Err(e) if crate::host::broker::revoked(&e) => {
            info!("the broker withdrew the user's access: the session ends");
            Ok(Departure::Revoked)
        }
        Err(e) => {
            let stopped =
                tokio::time::timeout(STOP_SEEN_TIME, vm_stopped.wait_for(|stopped| *stopped))
                    .await
                    .is_ok_and(|seen| seen.is_ok());
            if stopped {
                debug!(error = %format!("{e:#}"), "the session failed as the VM stopped");
                info!("the VM stopped: the session ends");
                Ok(Departure::VmStopped)
            } else {
                Err(e)
            }
        }
        ended => ended,
    };
    let told_why = match ended {
        Ok(Departure::ConsentStopped) => Some(ended::Reason::ConsentStopped),
        Ok(Departure::Revoked) => Some(ended::Reason::Revoked),
        Ok(Departure::TakenOver) => Some(ended::Reason::TakenOver),
        Ok(Departure::ServerStopping) => Some(ended::Reason::ServerStopping),
        // Either way, its user is to sign in again.
        Ok(Departure::Expired | Departure::SignedOut) => Some(ended::Reason::Expired),
        Ok(Departure::Left | Departure::Lost | Departure::VmStopped) | Err(_) => None,
    };
    // Whatever ended the session, the WebSocket closes with a close frame, whose status tells
    // the client how: a normal end, the server going away (it may come back), or a failure.
    let code = match &ended {
        Ok(_) if *stopping.borrow() => axum::extract::ws::close_code::AWAY,
        Ok(_) => axum::extract::ws::close_code::NORMAL,
        Err(_) => axum::extract::ws::close_code::ERROR,
    };
    let told = async {
        if let Some(reason) = told_why {
            let reason = reason.into();
            let told = send(
                &mut socket,
                server_message::Message::Ended(Ended { reason }),
            );
            let _ = tokio::time::timeout(TELL_TIME, told).await;
        }
        close(&mut socket, code).await;
    };
    // Leave no key or button pressed in the guest, and the clipboard to the guest, without
    // waiting for the client; of a VM that stopped, there is nothing left to release, and calls to
    // it would wait in vain.
    let released = async {
        if *shared.vm_stopped.borrow() {
            return;
        }
        // Told apart: a guest that does not answer holds up nothing here.
        state.clipboard.release();
        let release = async {
            if let Err(e) = state.input.release_all().await {
                debug!(error = %format!("{e:#}"), "keys not released");
            }
        };
        if tokio::time::timeout(RELEASE_TIME, release).await.is_err() {
            debug!("the guest did not answer: the session's keys and devices not all released");
        }
    };
    tokio::join!(told, released);
    if let Some(id) = user_id {
        shared.user.leave(id);
    }
    let _ = shared
        .requests
        .send(Request::TenBits(shared.depths.leave(depth_id)));
    // A server that stops ends the session from either side: whatever ended it, the server
    // stops, even when telling the client failed.
    let ended = if *stopping.borrow() {
        if let Err(e) = &ended {
            debug!(error = %format!("{e:#}"), "the session ended as the server stops");
        }
        Ok(Departure::ServerStopping)
    } else {
        ended
    };
    (ended, user_id)
}

/// Tell a client whose session has not started why it will not, then close.
async fn end_early(socket: &mut Socket, reason: ended::Reason) {
    let reason = reason.into();
    let told = send(socket, server_message::Message::Ended(Ended { reason }));
    let _ = tokio::time::timeout(TELL_TIME, told).await;
    close(socket, axum::extract::ws::close_code::NORMAL).await;
}

/// Waits for a flag that may never turn true, its sender gone.
async fn turned(mut flag: watch::Receiver<bool>) {
    if flag.wait_for(|set| *set).await.is_err() {
        std::future::pending().await
    }
}

/// What ends a session from outside of it.
struct Over<'a, F> {
    /// For the user: another client took the session over. `None` for a shadow client.
    taken_over: Option<oneshot::Receiver<()>>,
    /// For a shadow client: the consent it watches by.
    watching: Option<&'a mut Granted>,
    /// Turns true when the server stops.
    server_stopping: watch::Receiver<bool>,
    /// Turns true when the VM stops.
    vm_stopped: watch::Receiver<bool>,
    /// When the sign-in's lifetime is over, if the session has one.
    expires: Option<tokio::time::Instant>,
    /// Turns true when the user signs out of the portal session it was opened with.
    signed_out: watch::Receiver<bool>,
    /// The broker's side of the session's signalling (`Socket::cut`).
    cut: futures_util::future::BoxFuture<'static, anyhow::Error>,
    /// The client sent more than the session keeps waiting.
    overflowed: F,
}

/// Run `session` until it ends, or until what ends it from outside: then it is dropped, wherever
/// it was.
async fn until_over(
    over: Over<'_, impl Future<Output = ()>>,
    session: impl Future<Output = Result<Departure>>,
) -> Result<Departure> {
    let Over {
        taken_over,
        watching,
        server_stopping,
        vm_stopped,
        expires,
        signed_out,
        cut,
        overflowed,
    } = over;
    let taken_over = async {
        match taken_over {
            Some(taken_over) => {
                let _ = taken_over.await;
            }
            None => std::future::pending().await,
        }
    };
    let consent_stopped = async {
        match watching {
            Some(granted) => granted.stopped().await,
            None => std::future::pending().await,
        }
    };
    let expired = async {
        match expires {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        // Once one of these is ready, the session goes no further.
        biased;
        () = taken_over => {
            info!("another client took the session over");
            Ok(Departure::TakenOver)
        }
        () = consent_stopped => {
            info!("the guest's user stopped being watched: the shadow session ends");
            Ok(Departure::ConsentStopped)
        }
        e = cut => Err(e),
        () = turned(server_stopping) => Ok(Departure::ServerStopping),
        () = expired => {
            info!("the sign-in's lifetime is over: the session ends");
            Ok(Departure::Expired)
        }
        () = turned(signed_out) => {
            info!("the user signed out of the portal: the session ends");
            Ok(Departure::SignedOut)
        }
        () = turned(vm_stopped) => {
            info!("the VM stopped: the session ends");
            Ok(Departure::VmStopped)
        }
        () = overflowed => Err(anyhow::anyhow!("the client sends more than its session takes")),
        ended = session => ended,
    }
}

/// A task aborted when dropped: a request for control the client no longer waits for.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Why a shadow client does not watch: what it is told, and whether the guest's side refused it
/// (rather than the client leaving, or failing to be told it waits), or the broker withdrew the
/// user's access meanwhile.
struct NotWatching {
    message: String,
    refused: bool,
    revoked: bool,
}

/// Ask the user signed in to the guest whether `who` may watch, the client told it waits
/// (`Waiting`). Gives up when the client goes meanwhile.
async fn consented(
    socket: &mut Socket,
    shared: &Shared,
    who: &str,
) -> Result<Granted, NotWatching> {
    let gone = |message: String| NotWatching {
        message,
        refused: false,
        revoked: false,
    };
    let refused = |message: &str| NotWatching {
        message: message.into(),
        refused: true,
        revoked: false,
    };
    send(socket, server_message::Message::Waiting(Waiting {}))
        .await
        .map_err(|e| gone(format!("{e:#}")))?;
    let asked = shared.consents.ask(Kind::View, who);
    // Only a close is expected meanwhile; anything else waits for the offer. Whether the broker
    // withdrew the user's access, rather than the client leaving.
    let gone_away = async {
        loop {
            match receive(socket).await {
                Ok(Some(_)) => {}
                Ok(None) => return false,
                Err(e) => return crate::host::broker::revoked(&e),
            }
        }
    };
    tokio::select! {
        answer = asked => match answer {
            Ok(granted) => {
                info!(who, "shadow session: the guest's user agreed");
                Ok(granted)
            }
            Err(Refused::NoAgent) => {
                info!(who, "shadow client refused: no guest agent asks its user");
                Err(refused("the guest has no agent to ask its user: nobody may watch"))
            }
            Err(Refused::No) => {
                info!(who, "shadow client refused by the guest's user");
                Err(refused("the user of the guest did not agree"))
            }
        },
        revoked = gone_away => Err(NotWatching {
            revoked,
            ..gone("the client left before the guest's user answered".into())
        }),
    }
}

/// How a session whose peer connection closed ended: a client that leaves sends its `Leave`
/// on the signalling, then closes its peer connection, whose end may well arrive first; so the
/// `Leave` is waited for a moment.
async fn leave_after_closed(socket: &mut Socket) -> Departure {
    let leave = async {
        loop {
            match receive(socket).await {
                Ok(Some(client_message::Message::Leave(_))) => return Departure::Left,
                Ok(Some(_)) => {}
                Ok(None) => return Departure::Lost,
                Err(e) => return departure_on(&e),
            }
        }
    };
    tokio::time::timeout(LEAVE_TIME, leave)
        .await
        .unwrap_or(Departure::Lost)
}

/// How a session whose signalling failed with `e` ended: the broker withdrew the user's access,
/// or the connection was lost.
fn departure_on(e: &anyhow::Error) -> Departure {
    if crate::host::broker::revoked(e) {
        Departure::Revoked
    } else {
        Departure::Lost
    }
}

/// What a client may have waiting for its session, in bytes, while the session waits on the VM:
/// its answers to the guest's pastes, up to two whole clipboards at once
/// (`ViewerClipboard::message`), and the rest.
const SIGNALS_WAITING: usize = 3 * MAX_CLIPBOARD;

/// How long a client has to take what ends its session, before the close.
const TELL_TIME: std::time::Duration = std::time::Duration::from_secs(2);

/// How long after a session failed the display loop may see the VM stop, when that is why: it
/// looks every second.
const STOP_SEEN_TIME: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a `Leave` may come after the peer connection closed.
const LEAVE_TIME: std::time::Duration = std::time::Duration::from_secs(1);

/// How long the guest has to release the keys a session that ends held.
const RELEASE_TIME: std::time::Duration = std::time::Duration::from_secs(2);

/// The client hears of the bandwidth estimate at most this often.
const ESTIMATE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// The sound's share of a connection, in kbit/s: Opus at 128 kbit/s, with its packet headers.
const AUDIO_BITRATE: u32 = 150;

/// The share of what the sound leaves that the video encoders aim at: the rest is room for
/// what they send beyond their target and for the retransmissions. Measured on a 10 Mbit/s
/// link, HEVC 4:4:4 at 3440x1440 sent 10 to 25 % more than its target, and the client asked
/// thousands of packets again: aimed at the whole estimate, the link's queue filled.
const VIDEO_SHARE: f64 = 0.85;

/// The video bitrate for a bandwidth estimate, in kbit/s.
fn video_bitrate(estimate: u32) -> u32 {
    ((f64::from(estimate.saturating_sub(AUDIO_BITRATE)) * VIDEO_SHARE) as u32).max(1)
}

/// What a session exchanges with the VM, by its client's `rights`: nothing for a shadow client.
fn exchanges_of(rights: &Rights, shadow: bool) -> Exchanges {
    if shadow {
        Exchanges::default()
    } else {
        rights.exchanges
    }
}

/// The power actions a client may ask, of those `control` takes: its user's, if they may ask
/// them; none for a shadow client.
fn power_actions(
    rights: &Rights,
    shadow: bool,
    control: Option<&power::Control>,
) -> Vec<PowerAction> {
    match control {
        Some(control) if rights.power && !shadow => control.actions().to_vec(),
        _ => Vec::new(),
    }
}

/// What to ask `action` of: nothing unless it is among those `offered` to the client.
fn asked_of<'a>(
    control: Option<&'a Arc<power::Control>>,
    offered: &[PowerAction],
    action: PowerAction,
) -> Option<&'a Arc<power::Control>> {
    control.filter(|_| offered.contains(&action))
}

/// Whether what a client sends on `channel` counts: all of its `user`'s. A shadow client's
/// keyboard and pointer act only while the guest's user lets them (`controls`); its clipboard,
/// printers, cameras and USB devices never do.
fn heard(channel: Channel, user: bool, controls: bool) -> bool {
    match channel {
        Channel::Input => user || controls,
        Channel::Clipboard | Channel::Ipp | Channel::Camera | Channel::Usb => user,
        Channel::Pointer | Channel::Control => true,
    }
}

/// What a viewer has of the guest: its keyboard and pointer, the clipboard, its cameras, USB
/// devices and IPP printers.
struct ViewerState {
    input: ViewerInput,
    clipboard: ViewerClipboard,
    usb: ViewerUsb,
}

/// What a viewer follows besides its connection.
struct Follow {
    pointer: watch::Receiver<Vec<Pointer>>,
    pointer_mode: watch::Receiver<bool>,
    encode_latency: watch::Receiver<Vec<Option<(std::time::Duration, std::time::Duration)>>>,
    clip: ViewerFollow,
    usb: UsbFollow,
    /// How many USB devices the client may attach at once, as its offer says.
    usb_slots: u32,
    /// What the session may exchange, as its offer says.
    exchanges: Exchanges,
    /// The client is the VM's user, not a shadow client.
    user: bool,
    /// The power actions the user may ask; none for a shadow client.
    power_actions: Vec<PowerAction>,
    /// For a shadow client: whether the consent it watches by still holds.
    consent: Option<GrantedView>,
    /// Who the client's user is, for the guest's user when they are asked.
    who: String,
}

/// Ask the client to stream camera `id` in `format` on the track of `mid`.
fn start_camera(session: &Session, id: u32, format: u32, mid: String) {
    info!(id, format, mid, "client camera asked to stream");
    let start = CameraIn::Start(CameraStart { id, format, mid });
    session.send(Channel::Camera, camera_message(start));
}

/// A camera's track may be free: the next camera that waits for one, if any, streams on it. No
/// keyframe is asked for here: the request could reach the client before `CameraStart`, and bring
/// one of the track's last camera. The device asks for its own while it has none.
fn start_waiting_camera(session: &Session, usb: &mut ViewerUsb) {
    if let Some((id, format, mid)) = usb.camera_next(&session.camera_mids()) {
        start_camera(session, id, format, mid);
    }
}

/// A message of the camera channel, for the client.
fn camera_message(message: CameraIn) -> Vec<u8> {
    CameraMessage {
        message: Some(message),
    }
    .encode_to_vec()
}

/// Messages of the "ipp" channel, for the client: in fragments when larger than a data channel
/// message. What a message holds of its printer's budget is held until its last fragment is
/// taken, the others before it.
fn send_ipp(
    session: &Session,
    messages: impl IntoIterator<Item = (IppMessage, Option<OwnedSemaphorePermit>)>,
) {
    for (message, held) in messages {
        let mut parts = fragment::encode(&message);
        let last = parts.pop();
        for part in parts {
            session.send(Channel::Ipp, part);
        }
        match (last, held) {
            (Some(last), Some(held)) => session.send_held(Channel::Ipp, last, held),
            (Some(last), None) => session.send(Channel::Ipp, last),
            (None, _) => {}
        }
    }
}

/// Send the client its device map if it changed since `sent`.
fn send_device_map(
    session: &Session,
    usb: &ViewerUsb,
    usb_slots: u32,
    sent: &mut Option<DeviceMap>,
) {
    let map = usb.device_map(usb_slots);
    if sent.as_ref() == Some(&map) {
        return;
    }
    let message = ControlMessage {
        message: Some(control_message::Message::DeviceMap(map.clone())),
    };
    session.send(Channel::Control, message.encode_to_vec());
    *sent = Some(map);
}

fn send_all(session: &Session, channel: Channel, messages: Vec<Vec<u8>>) {
    for message in messages {
        session.send(channel, message);
    }
}

/// The clipboard's own messages (a copy, a paste request, a lock, an answer to the client): small,
/// ahead of the data queued on the channel, which the transfers' budget paces. A paste request
/// behind a large copy would otherwise wait past its answer's timeout.
fn send_clipboard(session: &Session, messages: Vec<Vec<u8>>) {
    for message in messages {
        session.send_ahead(Channel::Clipboard, message);
    }
}

async fn run(
    socket: &mut Socket,
    session: &Session,
    signals: &mut inbox::Receiver<Signal>,
    state: &mut ViewerState,
    mut follow: Follow,
    shared: &Shared,
) -> Result<Departure> {
    let keyframe = || {
        for screen in &shared.screens {
            let _ = shared.requests.send(Request::Keyframe {
                console: screen.console,
            });
        }
    };
    // The last estimate sent to the client, and when.
    let mut estimate_sent: Option<(std::time::Instant, u32)> = None;
    // A shadow client watches, and has the keyboard and pointer while the guest's user lets it;
    // it gets nothing of the guest's clipboard and brings no device.
    let user = follow.user;
    let microphone = follow.exchanges.microphone;
    let ViewerState {
        input,
        clipboard,
        usb,
    } = state;
    // Pointer updates wait for the pointer channel to open.
    let mut sent: Option<pointer::Sent> = None;
    // Whether the guest records, for the user's client once its control channel is open.
    let mut mic_wanted = shared.mic.wanted();
    let mut control_open = false;
    // The device map the user's client was sent last.
    let mut map_sent: Option<DeviceMap> = None;
    let send_microphone = |wanted: bool| {
        let message = ControlMessage {
            message: Some(control_message::Message::Microphone(Microphone { wanted })),
        };
        session.send(Channel::Control, message.encode_to_vec());
    };
    let send_pointer_mode = |relative: bool| {
        let message = ControlMessage {
            message: Some(control_message::Message::PointerMode(PointerMode {
                relative,
            })),
        };
        session.send(Channel::Control, message.encode_to_vec());
    };
    // The "ipp" channel's messages, put back together from their fragments.
    let mut ipp_in = Reassembler::<IppMessage>::default();
    // The power actions under way answer here.
    let (power_done_tx, mut power_done) = mpsc::unbounded_channel::<(PowerAction, Result<()>)>();
    // A shadow client: whether it may still watch, and the consent it controls by. A request for
    // control is a task, aborted (which withdraws it) when dropped, with its own answer: an
    // answer only ever settles its own request.
    let consent = follow.consent.take();
    let viewing = || consent.as_ref().is_some_and(|view| !view.is_over());
    let mut controlling: Option<Granted> = None;
    let mut control_asked: Option<(AbortOnDrop, oneshot::Receiver<Result<Granted, Refused>>)> =
        None;
    loop {
        tokio::select! {
            // What ends a right first: once it is ready, no input goes through before it. What
            // ends the session is watched outside (`until_over`).
            biased;
            () = async {
                match &mut controlling {
                    Some(granted) => granted.stopped().await,
                    None => std::future::pending().await,
                }
            } => {
                info!("the guest's user took control back");
                controlling = None;
                if let Err(e) = input.release_all().await {
                    debug!(error = %format!("{e:#}"), "keys not released");
                }
                send(socket, server_message::Message::Control(Control { granted: false })).await?;
            }
            answer = async {
                match &mut control_asked {
                    Some((_, answer)) => answer.await,
                    None => std::future::pending().await,
                }
            } => {
                control_asked = None;
                // Granted, and still holding, as the view it comes with.
                match answer {
                    Ok(Ok(granted)) if viewing() && !granted.is_over() => {
                        info!("the guest's user gave control");
                        controlling = Some(granted);
                        send(socket, server_message::Message::Control(Control { granted: true })).await?;
                    }
                    _ => send(socket, server_message::Message::Control(Control { granted: false })).await?,
                }
            }
            // Before the data channels: a client that leaves is seen while they are full.
            message = receive(socket) => match message? {
                Some(client_message::Message::Answer(SessionDescription { sdp, .. })) => session.apply_answer(&sdp),
                // An empty candidate marks the end of the client's candidates.
                Some(client_message::Message::Ice(ice)) if !ice.candidate.is_empty() => {
                    session.add_ice_candidate(&ice.candidate)
                }
                Some(client_message::Message::Ice(_)) => {}
                Some(client_message::Message::Hello(_)) => anyhow::bail!("a second hello"),
                Some(client_message::Message::Leave(_)) => return Ok(Departure::Left),
                // The user's own client has control: only a shadow client asks it, while it may
                // still watch.
                Some(client_message::Message::Control(ControlRequest { wanted: true })) => {
                    if viewing() && controlling.is_none() && control_asked.is_none() {
                        let consents = shared.consents.clone();
                        let who = follow.who.clone();
                        let (answer, answered) = oneshot::channel();
                        let task = tokio::spawn(
                            async move {
                                let _ = answer.send(consents.ask(Kind::Control, &who).await);
                            }
                            .in_current_span(),
                        );
                        control_asked = Some((AbortOnDrop(task), answered));
                    }
                }
                Some(client_message::Message::Control(ControlRequest { wanted: false })) => {
                    let asked = control_asked.take().is_some();
                    let had = controlling.take().is_some();
                    if had && let Err(e) = input.release_all().await {
                        debug!(error = %format!("{e:#}"), "keys not released");
                    }
                    if asked || had {
                        info!("the shadow client gave control back");
                        send(socket, server_message::Message::Control(Control { granted: false })).await?;
                    }
                }
                Some(client_message::Message::Power(Power { action })) => {
                    let action = PowerAction::try_from(action).unwrap_or_default();
                    match asked_of(shared.power.as_ref(), &follow.power_actions, action) {
                        Some(control) => {
                            info!(action = action.as_str_name(), "power action asked");
                            let control = control.clone();
                            let done = power_done_tx.clone();
                            tokio::spawn(
                                async move {
                                    let _ = done.send((action, control.run(action).await));
                                }
                                .in_current_span(),
                            );
                        }
                        None => {
                            warn!(action = action.as_str_name(), "power action refused: not offered");
                            let error = "this power action is not allowed".to_owned();
                            send(socket, server_message::Message::PowerDone(PowerDone { action: action.into(), error })).await?;
                        }
                    }
                }
                None => return Ok(Departure::Lost),
            },
            signal = signals.recv() => match signal {
                Some(Signal::Offer(sdp)) => {
                    send(socket, server_message::Message::Offer(SessionDescription {
                        sdp,
                        vm_name: shared.name.clone(),
                        // The client asks the same STUN server for its own address.
                        ice_servers: shared.network.stun.iter().map(|s| format!("stun:{s}")).collect(),
                        turn_servers: shared.network.turn.iter()
                            .map(|t| t.for_session(std::time::SystemTime::now())).collect(),
                        // A broker in front decides it, in the offer it relays.
                        relay_only: false,
                        power_actions: follow.power_actions.iter().map(|&a| a.into()).collect(),
                        usb_slots: follow.usb_slots,
                        exchanges: Some(follow.exchanges.for_client()),
                    })).await?
                }
                Some(Signal::Message(channel, _))
                    if !heard(channel, user, controlling.as_ref().is_some_and(|control| !control.is_over())) => {}
                // The client's cameras, shown in the guest as UVC devices in usb-redir slots.
                Some(Signal::Message(Channel::Camera, bytes)) => {
                    match CameraMessage::decode(&bytes[..]).map(|m| m.message) {
                        Ok(Some(CameraIn::Announce(a))) => {
                            let sizes = uvc::frame_sizes(a.formats.iter().enumerate().map(|(i, f)| {
                                uvc::FrameSize::new(i as u32, f.width, f.height, f.fps_numerator, f.fps_denominator)
                            }));
                            let controls = uvc::controls(&a.controls);
                            let error = usb.camera(a.id, a.name, sizes, controls).await.err().unwrap_or_default();
                            session.send(Channel::Camera, camera_message(CameraIn::Added(CameraAdded { id: a.id, error })));
                            // One of this id that ended may have held a track.
                            start_waiting_camera(session, usb);
                        }
                        Ok(Some(CameraIn::Remove(r))) => {
                            usb.camera_removed(r.id);
                            start_waiting_camera(session, usb);
                        }
                        Ok(Some(CameraIn::ControlValue(v))) => {
                            if let Some(value) = uvc::control_value(&v) {
                                usb.camera_control(v.id, value);
                            }
                        }
                        // Server to client only, or empty.
                        Ok(_) => {}
                        Err(e) => warn!(error = %e, "undecodable camera message"),
                    }
                }
                Some(Signal::CameraFrame { mid, data }) => {
                    if user {
                        usb.camera_unit(&mid, &data);
                    }
                }
                Some(Signal::Message(Channel::Input, bytes)) => match Input::decode(bytes.as_slice()) {
                    // A shadow client's right may end halfway through.
                    Ok(events) => {
                        let allowed = || user || controlling.as_ref().is_some_and(|control| !control.is_over());
                        input.apply(events, allowed).await?
                    }
                    Err(e) => warn!(error = %e, "undecodable input"),
                },
                Some(Signal::Message(Channel::Clipboard, bytes)) => match clipboard.message(&bytes) {
                    Ok(messages) => send_clipboard(session, messages),
                    Err(e) => warn!(error = %format!("{e:#}"), "clipboard"),
                },
                Some(Signal::Message(Channel::Control, bytes)) => match ControlMessage::decode(bytes.as_slice()) {
                    Ok(ControlMessage { message: Some(control_message::Message::VideoPause(VideoPause { paused })) }) => {
                        if session.pause_video(paused) {
                            keyframe();
                        }
                    }
                    Ok(ControlMessage { message: Some(control_message::Message::MonitorLayout(MonitorLayout { monitors })) }) => {
                        // One guest screen per monitor, as many as the guest has; the
                        // others off.
                        let screens: Vec<Size> = monitors
                            .iter()
                            .filter_map(Size::of)
                            .take(shared.screens.len())
                            .collect();
                        if user && !screens.is_empty() {
                            shared.layout.want(screens);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => warn!(error = %e, "undecodable control message"),
                },
                // The client's IPP printers, shown in the guest as IPP-over-USB printers in
                // usb-redir slots.
                Some(Signal::Message(Channel::Ipp, bytes)) => match ipp_in.push(&bytes) {
                    Ok(Some(message)) => send_ipp(
                        session,
                        usb.ipp_message(message).await.into_iter().map(|m| (m, None)),
                    ),
                    Ok(None) => {}
                    Err(e) => warn!(error = %e, "IPP message dropped"),
                },
                Some(Signal::Message(Channel::Usb, bytes)) => match usb.message(&bytes).await {
                    Ok(messages) => send_all(session, Channel::Usb, messages),
                    Err(e) => warn!(error = %format!("{e:#}"), "usb"),
                },
                Some(Signal::Message(Channel::Pointer, _)) => {}
                Some(Signal::Open(Channel::Pointer)) => {
                    let mut fresh = pointer::Sent::default();
                    let relative = *follow.pointer_mode.borrow();
                    send_all(session, Channel::Pointer, fresh.update(&follow.pointer.borrow_and_update(), relative));
                    sent = Some(fresh);
                }
                Some(Signal::Open(Channel::Clipboard)) if !user => {}
                Some(Signal::Open(Channel::Clipboard)) => {
                    let guest = follow.clip.guest.borrow_and_update().clone();
                    send_clipboard(session, clipboard.opened(guest));
                }
                Some(Signal::Open(Channel::Control)) => {
                    control_open = true;
                    send_pointer_mode(*follow.pointer_mode.borrow_and_update());
                    if user {
                        send_microphone(microphone && *mic_wanted.borrow_and_update());
                        usb.unplug_refused();
                        follow.usb.changes.borrow_and_update();
                        send_device_map(session, usb, follow.usb_slots, &mut map_sent);
                    }
                }
                Some(Signal::Open(Channel::Input | Channel::Camera | Channel::Usb | Channel::Ipp)) => {}
                Some(Signal::Path(path)) => report_path(socket, path).await?,
                Some(Signal::Estimate(estimate)) => {
                    // The user's bandwidth sets the bitrate of the video, which all viewers
                    // share: a shadow client on a slower connection gets what it can.
                    if user {
                        let _ = shared.requests.send(Request::Bitrate {
                            bitrate: video_bitrate(estimate),
                        });
                    }
                    let due = estimate_sent.is_none_or(|(at, sent)| {
                        sent != estimate && at.elapsed() >= ESTIMATE_INTERVAL
                    });
                    if due {
                        estimate_sent = Some((std::time::Instant::now(), estimate));
                        let message = ControlMessage {
                            message: Some(control_message::Message::BandwidthEstimate(
                                BandwidthEstimate { kbps: estimate },
                            )),
                        };
                        session.send(Channel::Control, message.encode_to_vec());
                    }
                }
                Some(Signal::Closed) | None => return Ok(leave_after_closed(socket).await),
            },
            Ok(()) = follow.pointer.changed() => {
                if let Some(sent) = &mut sent {
                    let relative = *follow.pointer_mode.borrow();
                    send_all(session, Channel::Pointer, sent.update(&follow.pointer.borrow_and_update(), relative));
                }
            }
            Ok(()) = follow.encode_latency.changed() => {
                let latencies = follow.encode_latency.borrow_and_update().clone();
                if control_open {
                    for (screen, latency) in latencies.into_iter().enumerate() {
                        let Some((mean, max)) = latency else { continue };
                        let micros = |d: std::time::Duration| u32::try_from(d.as_micros()).unwrap_or(u32::MAX);
                        let message = ControlMessage {
                            message: Some(control_message::Message::EncodeLatency(EncodeLatency {
                                screen: screen as u32,
                                mean_us: micros(mean),
                                max_us: micros(max),
                            })),
                        };
                        session.send(Channel::Control, message.encode_to_vec());
                    }
                }
            }
            Ok(()) = follow.pointer_mode.changed() => {
                let relative = *follow.pointer_mode.borrow_and_update();
                if control_open {
                    send_pointer_mode(relative);
                }
                // The positions go, or stop, with the mode.
                if let Some(sent) = &mut sent {
                    send_all(session, Channel::Pointer, sent.update(&follow.pointer.borrow(), relative));
                }
            }
            Ok(()) = mic_wanted.changed(), if microphone && control_open => {
                send_microphone(*mic_wanted.borrow_and_update());
            }
            Ok(()) = follow.usb.changes.changed(), if user && control_open => {
                // The user's last session may leave its cameras once this one started.
                usb.unplug_refused();
                follow.usb.changes.borrow_and_update();
                send_device_map(session, usb, follow.usb_slots, &mut map_sent);
            }
            Ok(()) = follow.clip.guest.changed(), if user => {
                let guest = follow.clip.guest.borrow_and_update().clone();
                send_clipboard(session, clipboard.guest_changed(guest));
            }
            Some(call) = follow.clip.calls.recv() => {
                send_clipboard(session, clipboard.host_call(call));
            }
            Some((message, held)) = follow.clip.outgoing.recv() => match held {
                Some(held) => session.send_held(Channel::Clipboard, message, held),
                None => session.send(Channel::Clipboard, message),
            },
            // What the guest asks of the client's cameras.
            Some(CameraCall { id, serial, call }) = follow.usb.camera_calls.recv() => match call {
                // Of a camera the client took back or announced again since. The client stops all
                // the same: what the guest asks of the new one comes after.
                call if !usb.camera_current(id, serial) => {
                    if matches!(call, uvc::Call::Stop) {
                        session.send(Channel::Camera, camera_message(CameraIn::Stop(CameraStop { id })));
                    }
                }
                uvc::Call::Start(format) => {
                    // Its track if it streams already (another format), a free one otherwise.
                    match usb.camera_start(id, format, &session.camera_mids()) {
                        Some(mid) => start_camera(session, id, format, mid),
                        None => info!(id, "client camera waits for a free track"),
                    }
                }
                uvc::Call::Stop => {
                    usb.camera_stopped(id);
                    session.send(Channel::Camera, camera_message(CameraIn::Stop(CameraStop { id })));
                    start_waiting_camera(session, usb);
                }
                uvc::Call::Keyframe => {
                    if let Some(mid) = usb.camera_mid(id) {
                        session.camera_keyframe(&mid);
                    }
                }
                uvc::Call::Control(set) => {
                    let value = CameraControlValue {
                        id,
                        set: set.set.into(),
                        property: set.property.into(),
                        mode: set.mode.into(),
                        value: set.value,
                    };
                    session.send(Channel::Camera, camera_message(CameraIn::SetControl(value)));
                }
            },
            Some(event) = follow.usb.ipp_events.recv() => send_ipp(session, usb.ipp_event(event)),
            Some(event) = follow.usb.events.recv() => {
                for (message, held) in usb.event(event) {
                    match held {
                        Some(held) => session.send_held(Channel::Usb, message, held),
                        None => session.send(Channel::Usb, message),
                    }
                }
            }
            Some((action, result)) = power_done.recv() => {
                let error = match result {
                    Ok(()) => {
                        info!(action = action.as_str_name(), "power action taken");
                        String::new()
                    }
                    // The client is not told why: the errors may name the host's paths. The
                    // server's log says.
                    Err(e) => {
                        warn!(action = action.as_str_name(), error = %format!("{e:#}"), "power action failed");
                        "the VM's manager did not do it".to_owned()
                    }
                };
                send(socket, server_message::Message::PowerDone(PowerDone { action: action.into(), error })).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed signalling ends the session as the broker's withdrawal of the user's access when
    /// it is one, even under added context, and as a lost connection otherwise.
    #[test]
    fn departure_on_a_failed_signalling() {
        let revoked = anyhow::Error::new(crate::host::broker::Revoked).context("receiving");
        assert_eq!(departure_on(&revoked), Departure::Revoked);
        assert_eq!(departure_on(&anyhow::anyhow!("reset")), Departure::Lost);
    }

    /// A user exchanges what their rights say, and a shadow client nothing, whatever its own.
    #[test]
    fn a_shadow_client_exchanges_nothing() {
        let camera = Exchanges {
            camera: true,
            ..Default::default()
        };
        for exchanges in [Exchanges::ALL, camera, Exchanges::default()] {
            let rights = Rights {
                exchanges,
                may_shadow: true,
                ..Default::default()
            };
            assert_eq!(exchanges_of(&rights, false), exchanges);
            assert_eq!(exchanges_of(&rights, true), Exchanges::default());
        }
    }

    /// Power actions take the right to, on a VM that has some, and are never a shadow client's.
    #[test]
    fn who_may_ask_power_actions() {
        let control = Arc::new(power::Control::Qmp("/nonexistent".into()));
        let rights = |power| Rights {
            power,
            may_shadow: true,
            exchanges: Exchanges::ALL,
            who: "Alice".into(),
        };
        let offered = power_actions(&rights(true), false, Some(&control));
        assert_eq!(offered, [PowerAction::Reset]);
        assert!(power_actions(&rights(false), false, Some(&control)).is_empty());
        assert!(power_actions(&rights(true), true, Some(&control)).is_empty());
        assert!(power_actions(&rights(true), false, None).is_empty());

        // An action asked all the same is not taken.
        let taken =
            |offered: &[PowerAction], action| asked_of(Some(&control), offered, action).is_some();
        assert!(taken(&offered, PowerAction::Reset));
        assert!(!taken(&offered, PowerAction::Unspecified));
        assert!(!taken(&[], PowerAction::Reset));
    }

    /// A shadow client has the keyboard and pointer while the guest's user lets it, and nothing
    /// else even then. What it says of its own session (its video paused) counts.
    #[test]
    fn what_a_shadow_client_sends() {
        let devices = [
            Channel::Clipboard,
            Channel::Ipp,
            Channel::Camera,
            Channel::Usb,
        ];
        for controls in [false, true] {
            assert_eq!(heard(Channel::Input, false, controls), controls);
            assert!(heard(Channel::Input, true, controls));
            for channel in devices {
                assert!(!heard(channel, false, controls), "{channel:?}");
                assert!(heard(channel, true, controls), "{channel:?}");
            }
            assert!(heard(Channel::Control, false, controls));
        }
    }

    /// A session whose peer connection closed as the link to the broker was lost is a lost
    /// connection; one whose client said it leaves, or whose access was withdrawn, is not.
    #[tokio::test(start_paused = true)]
    async fn why_the_peer_connection_closed() {
        use qdw_protocol::broker::v1::{Close, RelayMessage, close, relay_message};
        let ended = async |last: Vec<Result<relay_message::Message, tonic::Status>>, open: bool| {
            let last: Vec<_> = last
                .into_iter()
                .map(|m| m.map(|m| RelayMessage { message: Some(m) }))
                .collect();
            let (to_broker, _sent) = mpsc::channel(1);
            let (broker, more) = mpsc::channel(1);
            let stream = tokio_stream::StreamExt::chain(
                tokio_stream::iter(last),
                tokio_stream::wrappers::ReceiverStream::new(more),
            );
            let _broker = open.then_some(broker);
            let relayed = crate::host::broker::Relayed::new(to_broker, stream);
            leave_after_closed(&mut Socket::Relayed(relayed)).await
        };
        let leave = qdw_protocol::v1::ClientMessage {
            message: Some(client_message::Message::Leave(Default::default())),
        };
        let leave = relay_message::Message::Data(leave.encode_to_vec());
        let revoke = relay_message::Message::Close(Close {
            code: 0,
            reason: close::Reason::Revoked.into(),
        });
        assert_eq!(ended(vec![Ok(leave)], true).await, Departure::Left);
        assert_eq!(ended(vec![Ok(revoke)], true).await, Departure::Revoked);
        let broken = Err(tonic::Status::unavailable("broken"));
        assert_eq!(ended(vec![broken], true).await, Departure::Lost);
        assert_eq!(ended(vec![], false).await, Departure::Lost);
        // A link that says nothing more.
        assert_eq!(ended(vec![], true).await, Departure::Lost);
    }

    /// What may end a session, and nothing that does: a user's, without a consent to stop.
    struct Outside {
        taken_over: oneshot::Sender<()>,
        server_stopping: watch::Sender<bool>,
        vm_stopped: watch::Sender<bool>,
        sign_out: watch::Sender<bool>,
        revoke: oneshot::Sender<()>,
        signals: inbox::Sender<Signal>,
    }

    fn outside(
        expires: Option<tokio::time::Instant>,
    ) -> (Outside, Over<'static, impl Future<Output = ()>>) {
        let (taken_over, last) = oneshot::channel();
        let (server_stopping, stopping) = watch::channel(false);
        let (vm_stopped, stopped) = watch::channel(false);
        let (sign_out, signed_out) = watch::channel(false);
        let (revoke, revoked) = oneshot::channel();
        let (signals, received) = inbox::channel(1024);
        let over = Over {
            taken_over: Some(last),
            watching: None,
            server_stopping: stopping,
            vm_stopped: stopped,
            expires,
            signed_out,
            cut: Box::pin(async {
                let _ = revoked.await;
                crate::host::broker::Revoked.into()
            }),
            overflowed: received.overflowed(),
        };
        let outside = Outside {
            taken_over,
            server_stopping,
            vm_stopped,
            sign_out,
            revoke,
            signals,
        };
        (outside, over)
    }

    /// Whatever a session waits on (a client that does not read, a guest that does not answer),
    /// what ends it does, and drops it.
    #[tokio::test(start_paused = true)]
    async fn a_stuck_session_ends() {
        let stuck = std::future::pending;
        let (o, over) = outside(None);
        o.taken_over.send(()).unwrap();
        let ended = until_over(over, stuck()).await;
        assert_eq!(ended.unwrap(), Departure::TakenOver);

        let (o, over) = outside(None);
        o.server_stopping.send(true).unwrap();
        let ended = until_over(over, stuck()).await;
        assert_eq!(ended.unwrap(), Departure::ServerStopping);

        let (o, over) = outside(None);
        o.vm_stopped.send(true).unwrap();
        let ended = until_over(over, stuck()).await;
        assert_eq!(ended.unwrap(), Departure::VmStopped);

        let (_o, over) = outside(Some(tokio::time::Instant::now() + ESTIMATE_INTERVAL));
        let ended = until_over(over, stuck()).await;
        assert_eq!(ended.unwrap(), Departure::Expired);

        let (o, over) = outside(None);
        o.sign_out.send(true).unwrap();
        let ended = until_over(over, stuck()).await;
        assert_eq!(ended.unwrap(), Departure::SignedOut);

        let (o, over) = outside(None);
        o.revoke.send(()).unwrap();
        let ended = until_over(over, stuck()).await.unwrap_err();
        assert_eq!(departure_on(&ended), Departure::Revoked);

        let (o, over) = outside(None);
        let message = Signal::Message(Channel::Input, Vec::new());
        assert!(o.signals.send(message, 2048).is_err());
        let ended = until_over(over, stuck()).await.unwrap_err();
        assert_eq!(departure_on(&ended), Departure::Lost);
    }

    /// A shadow session ends when the guest's user stops being watched, whatever it waits on.
    #[tokio::test]
    async fn a_stuck_shadow_session_ends_with_the_consent() {
        let (mut granted, stop) = Granted::test();
        let (_o, over) = outside(None);
        let over = Over {
            taken_over: None,
            watching: Some(&mut granted),
            ..over
        };
        stop.send(()).unwrap();
        let ended = until_over(over, std::future::pending()).await;
        assert_eq!(ended.unwrap(), Departure::ConsentStopped);
    }

    /// A session that nothing ends from outside ends by itself, as it says; one that is over
    /// already does not go on.
    #[tokio::test]
    async fn a_session_ends_by_itself_unless_over() {
        let (_o, over) = outside(None);
        let ended = until_over(over, async { Ok(Departure::Left) }).await;
        assert_eq!(ended.unwrap(), Departure::Left);

        // Nobody can sign out any more (a session with its own password, or relayed by the
        // broker): not a sign-out.
        let (o, over) = outside(None);
        drop(o.sign_out);
        let ended = until_over(over, async {
            tokio::task::yield_now().await;
            Ok(Departure::Left)
        });
        assert_eq!(ended.await.unwrap(), Departure::Left);

        let (o, over) = outside(None);
        o.taken_over.send(()).unwrap();
        let ended = until_over(over, async { panic!("the session went on") }).await;
        assert_eq!(ended.unwrap(), Departure::TakenOver);
    }

    /// The video aims below the estimate, after the sound.
    #[test]
    fn the_video_leaves_room() {
        assert_eq!(video_bitrate(10_150), 8_500);
        assert_eq!(video_bitrate(100), 1);
    }
}
