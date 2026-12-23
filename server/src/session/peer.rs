// SPDX-License-Identifier: MPL-2.0

//! One viewer: a WebRTC peer connection by str0m, without a media framework.
//!
//! str0m does no I/O of its own: a task of the session owns its state, the UDP sockets of its
//! host candidates, and turns what comes (datagrams, the encoders' frames, the client's
//! signalling, messages for the data channels, timeouts) into its inputs, one at a time, each
//! followed by all the outputs it gives (datagrams to send, events), as str0m requires.
//!
//! The server makes the offer, with its candidates in it; the client's answer and candidates
//! come back through `apply_answer` and `add_ice_candidate`. str0m packetizes the frames (RFC
//! 7798 for HEVC, the AV1 RTP specification, the VP9 payload format), paces them to its
//! bandwidth estimate (Google congestion control from the client's transport-wide feedback,
//! with probes), retransmits what the client misses (NACK, RTX), and carries the data channels
//! (SCTP over DTLS).

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::channel::ChannelId;
use str0m::format::{Codec as RtpCodec, FormatParams};
use str0m::media::{
    Direction, Frequency, KeyframeRequestKind, MediaData, MediaKind, MediaTime, Mid,
};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, CandidateKind, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tracing::{debug, info, warn};

use qdw_protocol::MAX_CAMERA_STREAMS;
use qdw_screen::encode::{Codec, HevcFmtp};

use crate::network::mux::{Datagram, Registration};
use crate::network::stun;
use crate::session::audio::Mic;
use crate::session::inbox;
use crate::session::priority;
use crate::session::transport::{
    Bitrates, Channel, MAX_SCREENS, Path, Signal, SoundViewers, Start, VideoViewers, Viewer, leave,
};
use qdw_audio::OpusFrame;
use qdw_screen::encode::EncodedFrame;

/// The payload types: the screens' video (all its tracks in the same codec), its
/// retransmissions, the clients' cameras in H.264 and theirs, the sound. str0m tells the tracks
/// of a bundle apart by their mid, not by their payload type.
const VIDEO_PT: u8 = 96;
const VIDEO_RTX_PT: u8 = 97;
const CAMERA_PT: u8 = 104;
const CAMERA_RTX_PT: u8 = 105;
const AUDIO_PT: u8 = 111;

/// The playout delay of the screens' frames, minimum and maximum, in RTP's playout-delay
/// extension (http://www.webrtc.org/experiments/rtp-hdrext/playout-delay): 0 and 0, shown as
/// soon as decoded. A browser otherwise holds video in its jitter buffer to smooth it out,
/// some 70 ms in Chrome over the Internet whatever jitterBufferTarget asks (a minimum), where
/// the native client shows at once: a lag a console feels at every click.
const PLAYOUT_DELAY: (u64, u64) = (0, 0);

/// A connection whose ICE checks fail this long is over: a short loss of the network lets it
/// come back.
const DISCONNECTED_GRACE: Duration = Duration::from_secs(10);

/// The messages that wait for their data channel holding nothing of a budget (`Command::Send`),
/// at most, and their bytes: small ones, answers and notices, whose number the client or the
/// guest decides. A client that lets more wait does not take what it is sent: its session ends.
const MAX_UNHELD: usize = 65_536;
const MAX_UNHELD_BYTES: usize = 64 * 1024 * 1024;

/// What the data channels may hold for sending, all together, until the client acknowledges
/// it: an IPP request's window (`IPP_WINDOW`, 1 MiB) must fit, with the other channels'.
const MAX_BUFFERED: usize = 2 * 1024 * 1024;

/// str0m's deadlines already reached that the session handles in a row before it waits: a
/// burst of a large keyframe is a few hundred packets.
const IMMEDIATE: u32 = 1024;

/// The datagrams of a session wait at most this many for its task.
const INCOMING: usize = 1024;

/// Camera frames are dropped while more than this waits for the session, in bytes, whatever it
/// is: about a second of a camera at a high bitrate.
const CAMERA_WAITING: usize = 1024 * 1024;

/// How often a client's camera is asked again for a keyframe that does not come.
const KEYFRAME_RETRY: Duration = Duration::from_secs(1);

/// What the session's task is asked to do.
enum Command {
    /// A screen's encoded frame, as it came out of its encoder at `at`.
    Video {
        screen: usize,
        at: Instant,
        data: Arc<[u8]>,
    },
    /// An Opus frame of the guest's sound, stamped by the encoder.
    Audio {
        at: Instant,
        pts: Duration,
        data: Arc<[u8]>,
    },
    /// A data channel message, with what it holds until the channel takes it.
    Send(Channel, Vec<u8>, Option<OwnedSemaphorePermit>),
    /// A small message of a bulk channel that goes ahead of its payload (`priority`).
    SendAhead(Channel, Vec<u8>),
    Answer(String),
    Candidate(String),
    CameraKeyframe(String),
}

pub struct Peer {
    commands: mpsc::UnboundedSender<Command>,
    task: tokio::task::JoinHandle<()>,
    /// The viewers of each screen's encoder and of the sound, where the session is the viewer
    /// `id`.
    viewers: Vec<VideoViewers>,
    audio_viewers: SoundViewers,
    id: u64,
    /// The client paused the video: it is out of the viewers.
    paused: Arc<AtomicBool>,
    camera_mids: Vec<String>,
}

impl Peer {
    /// Start a session for the streams of the guest's screens, one video track each in the
    /// order of `viewers`, and the guest's sound; its offer goes to `signals` at once.
    /// `keyframe` is called with a screen's index when the client needs a keyframe of it (a
    /// lost frame, or the start).
    pub fn start(
        start: Start,
        signals: inbox::Sender<Signal>,
        keyframe: impl Fn(usize) + Send + Sync + 'static,
    ) -> Result<Self> {
        let Start {
            codec,
            full_chroma,
            ten_bits,
            viewers,
            audio_viewers,
            mic,
            bitrates,
            udp_ports,
            mux,
            public,
            stun,
        } = start;
        let screens = viewers.len().min(MAX_SCREENS);
        let ten_bits = ten_bits && codec.has_ten_bits();

        let mut config = Rtc::builder()
            .set_crypto_provider(Arc::new(str0m_rust_crypto::default_provider()))
            .clear_codecs()
            .enable_bwe(Some(Bitrate::kbps(u64::from(bitrates.start))))
            .set_sctp_max_buffered_amount(MAX_BUFFERED)
            // The playout delay the screens' frames carry (see `PLAYOUT_DELAY`), an id the
            // standard mappings leave free.
            .set_extension(5, str0m::rtp::Extension::PlayoutDelay)
            .set_stats_interval(Some(Duration::from_secs(5)));
        let codecs = config.codec_config();
        // The cameras' H.264 first: a client sends its cameras in the first codec of the
        // offer it takes, and the guest takes H.264 only. The screens' codec comes in each
        // video track too; what goes on them is the server's choice. Any level: the client
        // sends what its camera gives.
        codecs.add_h264(CAMERA_PT.into(), Some(CAMERA_RTX_PT.into()), true, 0x42e01f);
        match codec {
            Codec::Hevc => {
                let fmtp = Codec::hevc_fmtp(full_chroma, ten_bits);
                codecs.add_h265(
                    VIDEO_PT.into(),
                    Some(VIDEO_RTX_PT.into()),
                    fmtp.profile_id,
                    0,
                    fmtp.level_id,
                );
            }
            Codec::Av1 => codecs.add_config(
                VIDEO_PT.into(),
                Some(VIDEO_RTX_PT.into()),
                RtpCodec::Av1,
                Frequency::NINETY_KHZ,
                None,
                FormatParams {
                    // 4:4:4 is the High profile (AV1 RTP specification 7.2.1).
                    profile: Some(u8::from(full_chroma)),
                    // Level 6.3, the highest the encoder reaches, with which every lower
                    // level complies: the stream's own follows the screen's size.
                    level_idx: Some(19),
                    tier: Some(0),
                    ..FormatParams::default()
                },
            ),
            Codec::Vp9 => codecs.add_config(
                VIDEO_PT.into(),
                Some(VIDEO_RTX_PT.into()),
                RtpCodec::Vp9,
                Frequency::NINETY_KHZ,
                None,
                FormatParams {
                    // 4:4:4 in 8 bits is profile 1.
                    profile_id: Some(u32::from(full_chroma)),
                    ..FormatParams::default()
                },
            ),
        }
        codecs.add_config(
            AUDIO_PT.into(),
            None,
            RtpCodec::Opus,
            Frequency::FORTY_EIGHT_KHZ,
            Some(2),
            FormatParams {
                // 10 ms frames, in stereo both ways (RFC 7587 7.1).
                min_p_time: Some(10),
                stereo: Some(true),
                sprop_stereo: Some(true),
                use_inband_fec: Some(true),
                ..FormatParams::default()
            },
        );
        // With one port for every session, the datagrams come through the port's reader, by
        // the session's ICE username fragment: registered before the offer gives it.
        let (incoming_tx, incoming) = mpsc::channel(INCOMING);
        let registration = mux.as_ref().map(|mux| mux.register(incoming_tx.clone()));
        if let Some(registration) = &registration {
            config = config.set_local_ice_credentials(registration.creds.clone());
        }
        let mut rtc = config.build(Instant::now());
        // The capacity the estimation probes for: up to the most the video may take. No
        // minimum: a still desktop sends little, and padding it up would only load the link.
        rtc.bwe()
            .set_bitrate(Bitrate::ZERO, Bitrate::kbps(u64::from(bitrates.max)));
        // Nor an estimate under the floor: the encoder never goes below it, and the pacer, at
        // 1.1 times the estimate, would only hold its frames back. This sends nothing more.
        rtc.bwe()
            .set_min_estimate(Bitrate::kbps(u64::from(bitrates.min)));

        // A host candidate on each address of the host, in a socket of its own (or the
        // address's socket on the shared port): the answer's checks say which one reaches the
        // client.
        let mut sockets = HashMap::new();
        let mut readers = Vec::new();
        if let Some(mux) = &mux {
            for (local, socket) in mux.sockets(&host_addresses()?) {
                let candidate =
                    Candidate::host(local, "udp").map_err(|e| anyhow!("candidate {local}: {e}"))?;
                rtc.add_local_candidate(candidate);
                if let Some(server) = stun.filter(|s| s.is_ipv4() == local.is_ipv4()) {
                    let reflexive =
                        tokio::task::block_in_place(|| mux.reflexive(local, &socket, server));
                    add_reflexive(&mut rtc, reflexive, local, server)?;
                }
                sockets.insert(local, socket);
            }
        }
        for address in host_addresses()?.into_iter().filter(|_| mux.is_none()) {
            let socket = match bind(address, udp_ports) {
                Ok(socket) => socket,
                Err(e) => {
                    debug!(%address, error = %e, "no socket");
                    continue;
                }
            };
            let local = socket.local_addr()?;
            let candidate =
                Candidate::host(local, "udp").map_err(|e| anyhow!("candidate {local}: {e}"))?;
            rtc.add_local_candidate(candidate);
            // The address a NAT maps the socket to, as the STUN server sees it: asked now, the
            // socket still blocking and read by no one else. A few hundred milliseconds at
            // most, off the async threads.
            if let Some(server) = stun.filter(|s| s.is_ipv4() == local.is_ipv4()) {
                let reflexive = tokio::task::block_in_place(|| stun::reflexive(&socket, server));
                add_reflexive(&mut rtc, reflexive, local, server)?;
            }
            socket.set_nonblocking(true)?;
            let socket = Arc::new(UdpSocket::from_std(socket)?);
            readers.push(AbortOnDrop(tokio::spawn(read(
                local,
                socket.clone(),
                incoming_tx.clone(),
            ))));
            sockets.insert(local, socket);
        }
        drop(incoming_tx);
        if sockets.is_empty() {
            bail!("no address to receive the client on");
        }
        // The host's public addresses, behind a NAT that forwards the UDP ports keeping their
        // numbers: each on the port of the socket the host reaches it from (RFC 8445 5.1.1.2,
        // a server-reflexive candidate whose base is that socket). An address of the host's
        // own already has its host candidate.
        for &ip in &public {
            if sockets.keys().any(|local| local.ip() == ip) {
                continue;
            }
            let base = route_source(ip)
                .and_then(|source| sockets.keys().find(|local| local.ip() == source).copied());
            let Some(base) = base else {
                warn!(%ip, "no socket on the address the host reaches its public address from");
                continue;
            };
            let public = SocketAddr::new(ip, base.port());
            let candidate = Candidate::server_reflexive(public, base, "udp")
                .map_err(|e| anyhow!("candidate {public}: {e}"))?;
            debug!(%public, %base, "public candidate");
            rtc.add_local_candidate(candidate);
        }

        let mut change = rtc.sdp_api();
        let stream = Some("qdw".to_owned());
        let screen_mids: Vec<Mid> = (0..screens)
            .map(|i| {
                change.add_media(
                    MediaKind::Video,
                    Direction::SendOnly,
                    stream.clone(),
                    Some(format!("screen{i}")),
                    None,
                )
            })
            .collect();
        // The sound both ways: the client's microphone comes back on its track. In the screens'
        // stream (msid), so that the client keeps it in step with the video, as a video call
        // in the guest needs: the client holds the sound back as long as the video is late,
        // which the sending keeps short (frames go out in bursts, not paced packet by packet).
        let audio_mid = change.add_media(
            MediaKind::Audio,
            Direction::SendRecv,
            stream.clone(),
            Some("sound".to_owned()),
            None,
        );
        let camera_mids: Vec<Mid> = (0..MAX_CAMERA_STREAMS)
            .map(|_| change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None))
            .collect();
        let channels: HashMap<ChannelId, Channel> = Channel::ALL
            .iter()
            .map(|&channel| (change.add_channel(channel.label().to_owned()), channel))
            .collect();
        let (offer, pending) = change.apply().context("no offer")?;
        let offer = offer.to_sdp_string();
        let offer = match codec {
            Codec::Hevc => with_hevc_fmtp(offer, Codec::hevc_fmtp(full_chroma, ten_bits)),
            _ => offer,
        };
        let _ = signals.send(Signal::Offer(offer), 0);

        let (commands_tx, commands) = mpsc::unbounded_channel();
        let paused = Arc::new(AtomicBool::new(false));
        let mic = mic.map(|mic| {
            let speaker = mic.viewer();
            (mic, speaker)
        });
        let state = State {
            rtc,
            sockets,
            _readers: readers,
            registration,
            pending: Some(pending),
            screen_mids,
            audio_mid,
            camera_mids: camera_mids.clone(),
            channels,
            open: HashMap::new(),
            outgoing: HashMap::new(),
            ahead: HashMap::new(),
            unheld: Unheld::default(),
            next_bulk: 0,
            bulk: priority::Bulk::new(Instant::now()),
            signals: signals.clone(),
            keyframe: Box::new(keyframe),
            paused: paused.clone(),
            bitrates,
            max: bitrates.max,
            subnets: host_subnets(),
            estimate: None,
            start: Instant::now(),
            mic,
            decoder: None,
            cameras: HashMap::new(),
            disconnected: None,
            send_errors: 0,
            remote_kinds: HashMap::new(),
            path: None,
            path_counted: None,
            sent: 0,
            received: 0,
            feedback: HashMap::new(),
        };
        let task = tokio::spawn(async move {
            let ended = run(state, commands, incoming).await;
            if let Err(e) = ended {
                warn!(error = %format!("{e:#}"), "peer connection");
            }
            let _ = signals.send(Signal::Closed, 0);
        });

        let id = crate::session::transport::viewer_id();
        for (screen, viewers) in viewers.iter().enumerate().take(screens) {
            viewers
                .lock()
                .unwrap()
                .push(video_viewer(id, screen, commands_tx.clone()));
        }
        audio_viewers
            .lock()
            .unwrap()
            .push(audio_viewer(id, commands_tx.clone()));
        Ok(Self {
            commands: commands_tx,
            task,
            viewers: viewers.into_iter().take(screens).collect(),
            audio_viewers,
            id,
            paused,
            camera_mids: camera_mids.iter().map(|m| m.to_string()).collect(),
        })
    }

    /// Pause or resume the video. Paused, the client leaves the viewers its encoders feed: no
    /// frame goes to it, and a console nobody watches is not encoded. True when the video
    /// resumes: the client then needs a keyframe.
    pub fn pause_video(&self, paused: bool) -> bool {
        if self.paused.swap(paused, Ordering::Relaxed) == paused {
            return false;
        }
        for (screen, viewers) in self.viewers.iter().enumerate() {
            if paused {
                leave(viewers, self.id);
            } else {
                viewers
                    .lock()
                    .unwrap()
                    .push(video_viewer(self.id, screen, self.commands.clone()));
            }
        }
        debug!(paused, "client video");
        !paused
    }

    /// The mids of the camera tracks.
    pub fn camera_mids(&self) -> Vec<String> {
        self.camera_mids.clone()
    }

    /// Ask the client for a keyframe on the camera track of `mid` (RTCP PLI).
    pub fn camera_keyframe(&self, mid: &str) {
        let _ = self.commands.send(Command::CameraKeyframe(mid.to_owned()));
    }

    /// Send a message on a data channel: it waits for the channel to open, and for room.
    pub fn send(&self, channel: Channel, message: Vec<u8>) {
        let _ = self.commands.send(Command::Send(channel, message, None));
    }

    /// Send a small message on a bulk channel ahead of the payload queued on it: a request
    /// whose answer is awaited, a notice (`priority`). The messages sent ahead keep their order
    /// among themselves.
    pub fn send_ahead(&self, channel: Channel, message: Vec<u8>) {
        let _ = self.commands.send(Command::SendAhead(channel, message));
    }

    /// Send a message on a data channel, holding `held` until the channel takes it: until it is
    /// in str0m's send buffer, whose size is bounded, or the session ends. A sender that waits
    /// for its permits keeps no more than its budget of bytes waiting here.
    pub fn send_held(&self, channel: Channel, message: Vec<u8>, held: OwnedSemaphorePermit) {
        let _ = self
            .commands
            .send(Command::Send(channel, message, Some(held)));
    }

    /// The client's answer to the last offer. The peer's task applies it: an answer it cannot
    /// parse or accept ends the session there.
    pub fn apply_answer(&self, sdp: &str) {
        let _ = self.commands.send(Command::Answer(sdp.to_owned()));
    }

    /// A candidate of the client: str0m takes it for the whole bundle, so its m-line does not
    /// matter.
    pub fn add_ice_candidate(&self, candidate: &str) {
        let _ = self.commands.send(Command::Candidate(candidate.to_owned()));
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        for viewers in &self.viewers {
            leave(viewers, self.id);
        }
        leave(&self.audio_viewers, self.id);
        self.task.abort();
    }
}

/// A viewer of a screen's video, for the session's task.
fn video_viewer(
    id: u64,
    screen: usize,
    commands: mpsc::UnboundedSender<Command>,
) -> Viewer<EncodedFrame> {
    Viewer::new(id, move |frame: &EncodedFrame| {
        let _ = commands.send(Command::Video {
            screen,
            at: Instant::now(),
            data: frame.data.clone(),
        });
    })
}

/// A viewer of the guest's sound, for the session's task.
fn audio_viewer(id: u64, commands: mpsc::UnboundedSender<Command>) -> Viewer<OpusFrame> {
    Viewer::new(id, move |frame: &OpusFrame| {
        let _ = commands.send(Command::Audio {
            at: Instant::now(),
            pts: frame.pts,
            data: frame.data.clone(),
        });
    })
}

/// Add the server-reflexive candidate `reflexive` of the socket `local`, as `server` saw it,
/// when it differs from the socket's own address.
fn add_reflexive(
    rtc: &mut Rtc,
    reflexive: Option<SocketAddr>,
    local: SocketAddr,
    server: SocketAddr,
) -> Result<()> {
    match reflexive {
        Some(mapped) if mapped != local => {
            let candidate = Candidate::server_reflexive(mapped, local, "udp")
                .map_err(|e| anyhow!("candidate {mapped}: {e}"))?;
            debug!(%mapped, %local, "reflexive candidate");
            rtc.add_local_candidate(candidate);
        }
        Some(_) => {}
        None => debug!(%local, %server, "no answer from the STUN server"),
    }
    Ok(())
}

/// A UDP socket on `address`: on a port of `ports` (inclusive) when given, the first free one
/// from a port picked by the time, any port otherwise.
fn bind(address: IpAddr, ports: Option<(u16, u16)>) -> std::io::Result<std::net::UdpSocket> {
    let Some((first, last)) = ports else {
        return std::net::UdpSocket::bind((address, 0));
    };
    let count = u32::from(last - first) + 1;
    // Not always the first port: a session ending and another starting do not race for it.
    let start = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos())
        % count;
    for i in 0..count {
        let port = first + ((start + i) % count) as u16;
        if let Ok(socket) = std::net::UdpSocket::bind((address, port)) {
            return Ok(socket);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        format!("no free UDP port in {first}-{last}"),
    ))
}

/// The host's address that packets to `ip` leave from, as its routes say: a UDP socket
/// connected to it, which sends nothing.
fn route_source(ip: IpAddr) -> Option<IpAddr> {
    let unspecified: IpAddr = match ip {
        IpAddr::V4(_) => std::net::Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => std::net::Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = std::net::UdpSocket::bind((unspecified, 0)).ok()?;
    socket.connect((ip, 9)).ok()?;
    socket.local_addr().ok().map(|local| local.ip())
}

/// The addresses of the host a client may reach: neither loopback nor IPv6 link-local (which
/// would need its interface in the candidate).
pub(crate) fn host_addresses() -> Result<Vec<IpAddr>> {
    Ok(if_addrs::get_if_addrs()
        .context("listing the host's addresses")?
        .into_iter()
        .map(|interface| interface.ip())
        .filter(|ip| match ip {
            IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_unspecified(),
            IpAddr::V6(v6) => {
                !v6.is_loopback() && !v6.is_unspecified() && !v6.is_unicast_link_local()
            }
        })
        .collect())
}

/// The host's networks: each address of its interfaces, loopback aside, with its prefix
/// length. None if they cannot be listed: every path is then the WAN's.
fn host_subnets() -> Vec<(IpAddr, u8)> {
    match if_addrs::get_if_addrs() {
        Ok(interfaces) => interfaces
            .into_iter()
            .filter(|interface| !interface.is_loopback())
            .map(|interface| match interface.addr {
                if_addrs::IfAddr::V4(v4) => (IpAddr::V4(v4.ip), v4.prefixlen),
                if_addrs::IfAddr::V6(v6) => (IpAddr::V6(v6.ip), v6.prefixlen),
            })
            .collect(),
        Err(e) => {
            warn!(error = %e, "the host's networks not listed: every path bounded as the WAN's");
            Vec::new()
        }
    }
}

/// Whether the media take a path within the host's own networks: not through a relay, to a
/// client address in the network of one of the host's interfaces (the same IPv4 subnet, the
/// same IPv6 prefix). A client on another site, even at a private address, is not: nothing
/// tells the link's capacity there.
fn on_lan(path: Path, subnets: &[(IpAddr, u8)]) -> bool {
    path.kind != CandidateKind::Relayed
        && subnets
            .iter()
            .any(|&(network, prefix)| same_network(path.remote.ip(), network, prefix))
}

/// Whether `a` and `b` share their first `prefix` bits (an IPv4-mapped IPv6 address as its
/// IPv4 address).
fn same_network(a: IpAddr, b: IpAddr, prefix: u8) -> bool {
    match (a.to_canonical(), b.to_canonical()) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let mask = u32::MAX
                .checked_shl(32 - u32::from(prefix.min(32)))
                .unwrap_or(0);
            u32::from(a) & mask == u32::from(b) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let mask = u128::MAX
                .checked_shl(128 - u32::from(prefix.min(128)))
                .unwrap_or(0);
            u128::from(a) & mask == u128::from(b) & mask
        }
        _ => false,
    }
}

/// The video's fmtp line of the offer, for HEVC: with the parameters str0m does not write
/// (profile-compatibility-indicator, interop-constraints: see `Codec::hevc_fmtp`).
fn with_hevc_fmtp(sdp: String, fmtp: HevcFmtp) -> String {
    let prefix = format!("a=fmtp:{VIDEO_PT} ");
    sdp.split_inclusive("\r\n")
        .map(|line| {
            if line.starts_with(&prefix) {
                format!("{prefix}{fmtp}\r\n")
            } else {
                line.to_owned()
            }
        })
        .collect()
}

/// Aborts a task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Read the datagrams of a socket for the session.
async fn read(local: SocketAddr, socket: Arc<UdpSocket>, incoming: mpsc::Sender<Datagram>) {
    let mut buffer = vec![0; 2048];
    loop {
        match socket.recv_from(&mut buffer).await {
            Ok((length, source)) => {
                let datagram = Datagram {
                    local,
                    source,
                    data: buffer[..length].to_vec(),
                };
                if incoming.send(datagram).await.is_err() {
                    return;
                }
            }
            // An ICMP error of an earlier datagram, on Linux: the socket goes on.
            Err(e) => debug!(%local, error = %e, "receiving"),
        }
    }
}

/// What a client camera's track needs to relay its frames.
#[derive(Default)]
struct Camera {
    /// The last parameter sets, put before an IDR that lacks them: the guest's decoder wants
    /// them before each.
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    /// Frames were lost: the next ones are dropped until a keyframe.
    broken: bool,
    /// When that keyframe was last asked.
    asked: Option<Instant>,
}

/// What becomes of a camera's frame.
#[derive(Debug, PartialEq, Eq)]
enum Relay {
    Goes,
    Dropped,
    /// Dropped, and a keyframe is to be asked.
    KeyframeNeeded,
}

impl Camera {
    /// A frame came at `now`: right after the last one or not, a keyframe or not, the session
    /// `behind` or not.
    fn frame(&mut self, contiguous: bool, idr: bool, behind: bool, now: Instant) -> Relay {
        if behind {
            self.broken = true;
            return Relay::Dropped;
        }
        if idr {
            self.broken = false;
            self.asked = None;
            return Relay::Goes;
        }
        self.broken |= !contiguous;
        if !self.broken {
            return Relay::Goes;
        }
        // At each loss, which may be the keyframe's; and again while it does not come, as the
        // request may be lost too.
        let due = |at: Instant| now.saturating_duration_since(at) >= KEYFRAME_RETRY;
        if !contiguous || self.asked.is_none_or(due) {
            self.asked = Some(now);
            return Relay::KeyframeNeeded;
        }
        Relay::Dropped
    }
}

/// The session's task's state.
struct State {
    rtc: Rtc,
    sockets: HashMap<SocketAddr, Arc<UdpSocket>>,
    _readers: Vec<AbortOnDrop>,
    /// The session's routes on the shared port, if it is on it.
    registration: Option<Registration>,
    /// The offer, until its answer.
    pending: Option<SdpPendingOffer>,
    screen_mids: Vec<Mid>,
    audio_mid: Mid,
    camera_mids: Vec<Mid>,
    channels: HashMap<ChannelId, Channel>,
    /// The open data channels.
    open: HashMap<Channel, ChannelId>,
    /// The messages for each channel, in order, until it takes them, with what each holds
    /// until then.
    outgoing: HashMap<Channel, VecDeque<Outgoing>>,
    /// Those of `outgoing` and `ahead` that hold nothing.
    unheld: Unheld,
    /// The bulk channels' messages that go ahead of their payload.
    ahead: HashMap<Channel, VecDeque<Vec<u8>>>,
    /// The bulk channel to try first next, in turn (`priority`).
    next_bulk: usize,
    /// What the association may hold for a bulk message to go in (`priority`).
    bulk: priority::Bulk,
    signals: inbox::Sender<Signal>,
    keyframe: Box<dyn Fn(usize) + Send + Sync>,
    paused: Arc<AtomicBool>,
    bitrates: Bitrates,
    /// The estimate's bound now, in kbit/s: `bitrates.lan` on a path within the host's own
    /// networks, `bitrates.max` otherwise and until the path is known.
    max: u32,
    /// The host's networks, by an address and its prefix length (`on_lan`).
    subnets: Vec<(IpAddr, u8)>,
    /// The last estimate given, in kbit/s.
    estimate: Option<u32>,
    /// The origin of the video's RTP timestamps.
    start: Instant,
    /// The guest's microphone, and the session's id as a speaker.
    mic: Option<(Arc<Mic>, u64)>,
    decoder: Option<qdw_audio::Decoder>,
    cameras: HashMap<Mid, Camera>,
    /// Since when the ICE checks fail.
    disconnected: Option<Instant>,
    send_errors: u64,
    /// The client's candidates, by address: what kind of path the media take.
    remote_kinds: HashMap<SocketAddr, CandidateKind>,
    /// The pair the media go on, as last told (`Signal::Path`).
    path: Option<Path>,
    /// Its kind, counted in the metrics while it lasts.
    path_counted: Option<crate::metrics::Held>,
    /// The bytes sent and received, and each track's NACKs and PLIs, at the last statistics:
    /// what came since goes to the metrics.
    sent: u64,
    received: u64,
    feedback: HashMap<Mid, (u64, u64)>,
}

/// What the association holds for sending, all channels together.
fn buffered(rtc: &mut Rtc, open: &HashMap<Channel, ChannelId>) -> usize {
    open.values()
        .filter_map(|&id| rtc.channel(id).map(|mut handle| handle.buffered_amount()))
        .sum()
}

/// A data channel message waiting for its channel, with what it holds until then.
type Outgoing = (Vec<u8>, Option<OwnedSemaphorePermit>);

/// Whether what a message holds bounds nothing: no permits, or none in them.
fn holds_nothing(held: &Option<OwnedSemaphorePermit>) -> bool {
    held.as_ref().is_none_or(|held| held.num_permits() == 0)
}

/// The messages waiting that hold nothing of a budget, and their bytes.
#[derive(Debug, Default)]
struct Unheld {
    messages: usize,
    bytes: usize,
}

impl Unheld {
    /// One of `bytes` waits: an error if too many do.
    fn waits(&mut self, bytes: usize) -> Result<()> {
        self.messages += 1;
        self.bytes += bytes;
        if self.messages > MAX_UNHELD || self.bytes > MAX_UNHELD_BYTES {
            anyhow::bail!(
                "the client does not take what it is sent: {} messages of {} bytes wait",
                self.messages,
                self.bytes
            );
        }
        Ok(())
    }

    /// One of `bytes` went.
    fn went(&mut self, bytes: usize) {
        self.messages -= 1;
        self.bytes -= bytes;
    }
}

/// Write the front message of `channel`'s `queue` if the channel is open and has room: its
/// length if it went.
fn write_front<T>(
    rtc: &mut Rtc,
    open: &HashMap<Channel, ChannelId>,
    channel: Channel,
    queue: &mut VecDeque<T>,
    bytes: impl Fn(&T) -> &Vec<u8>,
) -> Result<Option<usize>> {
    let (Some(&id), Some(message)) = (open.get(&channel), queue.front()) else {
        return Ok(None);
    };
    let Some(mut handle) = rtc.channel(id) else {
        return Ok(None);
    };
    let message = bytes(message);
    if !handle.write(true, message)? {
        return Ok(None);
    }
    let length = message.len();
    queue.pop_front();
    Ok(Some(length))
}

async fn run(
    mut state: State,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut incoming: mpsc::Receiver<Datagram>,
) -> Result<()> {
    let mut immediate = 0;
    loop {
        // Every input is followed by all its outputs, before the next (see str0m's run loop).
        let mut deadline = state.drain()?;
        while state.write_outgoing()? {
            deadline = state.drain()?;
        }
        if !state.rtc.is_alive() {
            info!("the peer connection closed");
            return Ok(());
        }
        if let Some(since) = state.disconnected {
            if since.elapsed() >= DISCONNECTED_GRACE {
                info!("the client is unreachable: the peer connection ends");
                return Ok(());
            }
            deadline = deadline.min(since + DISCONNECTED_GRACE);
        }
        // A deadline already reached is str0m's pacer sending its next packet at once (a burst
        // of a frame): handled now, the network and the frames waiting go first. A timer would
        // wait for its next tick, a millisecond: one packet a millisecond, measured as frames
        // spread over tens of milliseconds and the sending capped near 10 Mbit/s.
        // At most `IMMEDIATE` in a row, then a wait: a deadline that would stay behind cannot
        // starve the frames and messages waiting.
        let now = Instant::now();
        if deadline <= now && immediate < IMMEDIATE {
            immediate += 1;
            if let Ok(datagram) = incoming.try_recv() {
                state.receive(datagram)?;
            } else {
                state.rtc.handle_input(Input::Timeout(now))?;
            }
            continue;
        }
        immediate = 0;
        tokio::select! {
            biased;
            datagram = incoming.recv() => {
                let Some(datagram) = datagram else { return Ok(()) };
                state.receive(datagram)?;
            }
            command = commands.recv() => match command {
                Some(command) => state.command(command)?,
                None => return Ok(()),
            },
            () = tokio::time::sleep_until(deadline.into()) => {
                state.rtc.handle_input(Input::Timeout(Instant::now()))?;
            }
        }
    }
}

impl State {
    /// Handle str0m's outputs until it waits: the time of its next timeout.
    fn drain(&mut self) -> Result<Instant> {
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(at) => return Ok(at),
                Output::Transmit(transmit) => {
                    if let Some(registration) = &mut self.registration {
                        registration.sent(
                            transmit.source,
                            transmit.destination,
                            &transmit.contents,
                        );
                    }
                    let sent = self
                        .sockets
                        .get(&transmit.source)
                        .map(|socket| socket.try_send_to(&transmit.contents, transmit.destination));
                    // A datagram the socket cannot take now is lost, as on the network.
                    if let Some(Err(e)) = sent {
                        self.send_errors += 1;
                        if self.send_errors.is_power_of_two() {
                            debug!(error = %e, count = self.send_errors, "datagram not sent");
                        }
                    }
                }
                Output::Event(event) => self.event(event)?,
            }
        }
    }

    fn receive(&mut self, datagram: Datagram) -> Result<()> {
        let Ok(contents) = datagram.data.as_slice().try_into() else {
            // Neither STUN, DTLS nor RTP: not for this session.
            return Ok(());
        };
        let input = Input::Receive(
            Instant::now(),
            Receive {
                proto: Protocol::Udp,
                source: datagram.source,
                destination: datagram.local,
                contents,
            },
        );
        if self.rtc.accepts(&input) {
            self.rtc.handle_input(input)?;
        }
        Ok(())
    }

    fn command(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Video { screen, at, data } => {
                let Some(&mid) = self.screen_mids.get(screen) else {
                    return Ok(());
                };
                let elapsed = at.saturating_duration_since(self.start);
                let time = MediaTime::from_90khz((elapsed.as_micros() * 9 / 100) as u64);
                if let Some(writer) = self.rtc.writer(mid)
                    && let Err(e) = writer
                        .playout_delay(
                            MediaTime::from_hundredths(PLAYOUT_DELAY.0),
                            MediaTime::from_hundredths(PLAYOUT_DELAY.1),
                        )
                        .write(VIDEO_PT.into(), at, time, data)
                {
                    debug!(screen, error = %e, "frame not sent");
                }
            }
            Command::Audio { at, pts, data } => {
                let time = MediaTime::new(
                    (pts.as_nanos() * 48_000 / 1_000_000_000) as u64,
                    Frequency::FORTY_EIGHT_KHZ,
                );
                if let Some(writer) = self.rtc.writer(self.audio_mid)
                    && let Err(e) = writer.write(AUDIO_PT.into(), at, time, data)
                {
                    debug!(error = %e, "sound not sent");
                }
            }
            Command::Send(channel, message, held) => {
                if message.len() > MAX_BUFFERED {
                    warn!(
                        ?channel,
                        bytes = message.len(),
                        "data channel message too large"
                    );
                } else {
                    if holds_nothing(&held) {
                        self.unheld.waits(message.len())?;
                    }
                    self.outgoing
                        .entry(channel)
                        .or_default()
                        .push_back((message, held));
                }
            }
            Command::SendAhead(channel, message) => {
                self.unheld.waits(message.len())?;
                self.ahead.entry(channel).or_default().push_back(message);
            }
            Command::Answer(sdp) => {
                // The candidates in it, by address, to name the path the media take.
                for line in sdp.lines().filter(|line| line.starts_with("a=candidate:")) {
                    if let Ok(candidate) = Candidate::from_sdp_string(&line[2..]) {
                        self.remote_kinds.insert(candidate.addr(), candidate.kind());
                    }
                }
                let answer = SdpAnswer::from_sdp_string(&sdp).context("parsing the answer")?;
                let pending = self.pending.take().context("an answer without an offer")?;
                self.rtc
                    .sdp_api()
                    .accept_answer(pending, answer)
                    .context("the client's answer is refused")?;
            }
            Command::Candidate(candidate) => {
                match Candidate::from_sdp_string(candidate.trim_start_matches("a=")) {
                    Ok(candidate) => {
                        self.remote_kinds.insert(candidate.addr(), candidate.kind());
                        self.rtc.add_remote_candidate(candidate);
                    }
                    // An mDNS name (.local) of a browser: the client's checks find it as a
                    // peer reflexive candidate.
                    Err(e) => debug!(candidate, error = %e, "remote candidate not taken"),
                }
            }
            Command::CameraKeyframe(mid) => self.camera_keyframe(&mid),
        }
        Ok(())
    }

    /// Give a data channel one message waiting for it, if one has room: true if one went. The
    /// user's channels first, as the association takes them, then what the bulk ones send
    /// ahead; their payload last, in turn, while the association holds little (`priority`).
    fn write_outgoing(&mut self) -> Result<bool> {
        for channel in priority::USERS {
            let Some(queue) = self.outgoing.get_mut(&channel) else {
                continue;
            };
            let unheld = queue.front().is_some_and(|(_, held)| holds_nothing(held));
            if let Some(length) = write_front(&mut self.rtc, &self.open, channel, queue, |m| &m.0)?
            {
                self.bulk.wrote(length);
                if unheld {
                    self.unheld.went(length);
                }
                return Ok(true);
            }
        }
        for channel in priority::BULK {
            let Some(queue) = self.ahead.get_mut(&channel) else {
                continue;
            };
            if let Some(length) = write_front(&mut self.rtc, &self.open, channel, queue, |m| m)? {
                self.bulk.wrote(length);
                self.unheld.went(length);
                return Ok(true);
            }
        }
        let bulk = priority::BULK;
        let mut room = None;
        for i in 0..bulk.len() {
            let channel = bulk[(self.next_bulk + i) % bulk.len()];
            let Some(queue) = self.outgoing.get_mut(&channel) else {
                continue;
            };
            if queue.is_empty() || !self.open.contains_key(&channel) {
                continue;
            }
            let room = *room.get_or_insert_with(|| {
                let held = buffered(&mut self.rtc, &self.open);
                self.bulk.room(Instant::now(), held)
            });
            if !room {
                break;
            }
            let unheld = queue.front().is_some_and(|(_, held)| holds_nothing(held));
            if let Some(length) = write_front(&mut self.rtc, &self.open, channel, queue, |m| &m.0)?
            {
                self.bulk.wrote(length);
                if unheld {
                    self.unheld.went(length);
                }
                self.next_bulk = (self.next_bulk + i + 1) % bulk.len();
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Bound the estimate by the path the media take: the LAN's bound within the host's own
    /// networks, the WAN's otherwise. The estimation probes up to it, and an estimate above
    /// a lower bound comes down at once.
    fn bound_to(&mut self, path: Path) {
        let lan = on_lan(path, &self.subnets);
        let max = if lan {
            self.bitrates.lan
        } else {
            self.bitrates.max
        };
        if max == self.max {
            return;
        }
        self.max = max;
        info!(lan, max_kbit_per_second = max, "video bitrate bound");
        self.rtc
            .bwe()
            .set_bitrate(Bitrate::ZERO, Bitrate::kbps(u64::from(max)));
        if let Some(estimate) = self.estimate
            && estimate > max
        {
            self.estimate = Some(max);
            let _ = self.signals.send(Signal::Estimate(max), 0);
        }
    }

    fn camera_keyframe(&mut self, mid: &str) {
        let Some(&mid) = self.camera_mids.iter().find(|m| m.to_string() == mid) else {
            return;
        };
        if let Some(mut writer) = self.rtc.writer(mid)
            && let Err(e) = writer.request_keyframe(None, KeyframeRequestKind::Pli)
        {
            debug!(%mid, error = %e, "no keyframe asked of the camera");
        }
    }

    fn event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Connected => {
                info!("peer connection connected");
                // The client needs a keyframe to start, even on a still screen, and only now
                // can it receive one.
                if !self.paused.load(Ordering::Relaxed) {
                    for screen in 0..self.screen_mids.len() {
                        (self.keyframe)(screen);
                    }
                }
            }
            Event::IceConnectionStateChange(state) => {
                info!(?state, "ICE connection");
                self.disconnected = match state {
                    IceConnectionState::Disconnected => {
                        Some(self.disconnected.unwrap_or_else(Instant::now))
                    }
                    _ => None,
                };
            }
            Event::KeyframeRequest(request) => {
                // A paused client gets no video: it may ask for keyframes all the same.
                if let Some(screen) = self.screen_mids.iter().position(|&m| m == request.mid)
                    && !self.paused.load(Ordering::Relaxed)
                {
                    debug!(screen, kind = ?request.kind, "keyframe requested by the client");
                    (self.keyframe)(screen);
                }
            }
            Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => {
                let kbps = (estimate.as_u64() / 1000) as u32;
                let kbps = kbps.clamp(self.bitrates.min, self.max);
                if self.estimate != Some(kbps) {
                    self.estimate = Some(kbps);
                    let _ = self.signals.send(Signal::Estimate(kbps), 0);
                }
            }
            Event::ChannelOpen(id, label) => {
                let Some(&channel) = self.channels.get(&id) else {
                    debug!(label, "unknown data channel");
                    return Ok(());
                };
                debug!(?channel, "data channel open");
                self.open.insert(channel, id);
                let _ = self.signals.send(Signal::Open(channel), 0);
            }
            Event::ChannelData(data) => {
                if let Some(&channel) = self.channels.get(&data.id) {
                    debug!(?channel, bytes = data.data.len(), "data channel message");
                    let bytes = data.data.len();
                    // Over the limit: the session ends (`viewer`).
                    let _ = self
                        .signals
                        .send(Signal::Message(channel, data.data), bytes);
                }
            }
            Event::ChannelClose(id) => {
                if let Some(channel) = self.channels.get(&id) {
                    debug!(?channel, "data channel closed");
                    self.open.remove(channel);
                }
            }
            Event::MediaData(data) => self.media(data),
            // The pair the media go on, which str0m names by its addresses alone. Told again
            // when its address changes, or its kind: the client's candidate at that address may
            // come after the checks found it (trickle ICE, RFC 8838).
            Event::PeerStats(stats) => {
                let metrics = crate::metrics::metrics();
                // Totals since the session started: what came since the last ones.
                metrics
                    .sent_bytes
                    .inc_by(stats.peer_bytes_tx.saturating_sub(self.sent));
                metrics
                    .received_bytes
                    .inc_by(stats.peer_bytes_rx.saturating_sub(self.received));
                (self.sent, self.received) = (stats.peer_bytes_tx, stats.peer_bytes_rx);
                if let Some(rtt) = stats.rtt {
                    metrics.round_trip.observe(rtt.as_secs_f64());
                }
                if let Some(estimate) = stats.bwe_tx {
                    metrics.bandwidth_estimate.observe(estimate.as_f64());
                }
                if let Some(pair) = stats.selected_candidate_pair {
                    let remote = pair.remote.addr;
                    let path = Path {
                        kind: path_kind(&self.remote_kinds, remote),
                        remote,
                    };
                    if self.path != Some(path) {
                        if self.path.map(|p| p.kind) != Some(path.kind) {
                            // The old kind uncounted before the new one is.
                            self.path_counted = None;
                            self.path_counted =
                                Some(crate::metrics::media_path(&path.kind.to_string()));
                        }
                        self.path = Some(path);
                        info!(kind = %path.kind, %remote, "media path");
                        let _ = self.signals.send(Signal::Path(path), 0);
                        self.bound_to(path);
                    }
                }
            }
            Event::MediaEgressStats(stats) => {
                let metrics = crate::metrics::metrics();
                let last = self.feedback.entry(stats.mid).or_default();
                metrics.nacks.inc_by(stats.nacks.saturating_sub(last.0));
                metrics.plis.inc_by(stats.plis.saturating_sub(last.1));
                *last = (stats.nacks, stats.plis);
                debug!(
                    mid = %stats.mid,
                    packets = stats.packets,
                    nacks = stats.nacks,
                    plis = stats.plis,
                    lost = stats.remote.as_ref().map(|r| r.packets_lost),
                    fraction_lost = stats.loss,
                    round_trip = ?stats.rtt,
                    "client reception"
                )
            }
            Event::Closed => {
                info!("the client closed its peer connection");
                self.rtc.disconnect();
            }
            _ => {}
        }
        Ok(())
    }

    /// Media from the client: its microphone, or a camera.
    fn media(&mut self, data: MediaData) {
        if data.mid == self.audio_mid {
            let Some((mic, speaker)) = &self.mic else {
                return;
            };
            let decoder = match &mut self.decoder {
                Some(decoder) => decoder,
                None => match qdw_audio::Decoder::new() {
                    Ok(decoder) => self.decoder.insert(decoder),
                    Err(e) => {
                        warn!(error = %format!("{e:#}"), "no decoder for the client microphone");
                        self.mic = None;
                        return;
                    }
                },
            };
            match decoder.decode(&data.data) {
                // In `qdw_audio::mic::CANONICAL`: 48 kHz stereo, 16 bits, little endian.
                Ok(samples) => {
                    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
                    mic.push(*speaker, &bytes);
                }
                Err(e) => debug!(error = %format!("{e:#}"), "client sound not decoded"),
            }
            return;
        }
        if !self.camera_mids.contains(&data.mid) {
            return;
        }
        let mid = data.mid;
        let camera = self.cameras.entry(mid).or_default();
        let types: Vec<u8> = nal_units(&data.data).map(|n| n[0] & 0x1f).collect();
        for unit in nal_units(&data.data) {
            match unit[0] & 0x1f {
                7 => camera.sps = Some(unit.to_vec()),
                8 => camera.pps = Some(unit.to_vec()),
                _ => {}
            }
        }
        let idr = types.contains(&5);
        // The session is behind, waiting on the VM: video is not worth keeping for later.
        let behind = self.signals.waiting() > CAMERA_WAITING;
        match camera.frame(data.contiguous, idr, behind, Instant::now()) {
            Relay::Goes => {}
            Relay::Dropped => return,
            Relay::KeyframeNeeded => {
                self.camera_keyframe(&mid.to_string());
                return;
            }
        }
        let mut frame = Vec::with_capacity(data.data.len() + 64);
        if idr && !types.contains(&7) {
            for set in [&camera.sps, &camera.pps].into_iter().flatten() {
                frame.extend_from_slice(&[0, 0, 0, 1]);
                frame.extend_from_slice(set);
            }
        }
        frame.extend_from_slice(&data.data);
        let bytes = frame.len();
        let _ = self.signals.send(
            Signal::CameraFrame {
                mid: mid.to_string(),
                data: frame,
            },
            bytes,
        );
    }
}

/// The NAL units of an H.264 access unit in Annex B, without their start codes.
fn nal_units(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= stream.len() {
        if stream[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|&s| {
            // The next start code, with the zero before it of a four-byte one.
            let end = s - 3;
            if end > 0 && stream[end - 1] == 0 {
                end - 1
            } else {
                end
            }
        })
        .chain(std::iter::once(stream.len()))
        .collect();
    starts
        .into_iter()
        .zip(ends)
        .filter(|(start, end)| start < end)
        .map(move |(start, end)| &stream[start..end])
}

/// The kind of the client's candidate at `remote`: one its candidates did not list is one its
/// checks revealed, peer reflexive (RFC 8445 7.3.1.3).
fn path_kind(kinds: &HashMap<SocketAddr, CandidateKind>, remote: SocketAddr) -> CandidateKind {
    kinds
        .get(&remote)
        .copied()
        .unwrap_or(CandidateKind::PeerReflexive)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client that takes nothing ends its session, whether by the number of the messages that
    /// wait or by their bytes; those that went are counted no more.
    #[test]
    fn what_waits_is_bounded() {
        let mut unheld = Unheld::default();
        for _ in 0..3 * MAX_UNHELD {
            unheld.waits(1).unwrap();
            unheld.went(1);
        }
        for _ in 0..MAX_UNHELD {
            unheld.waits(1).unwrap();
        }
        assert!(unheld.waits(1).is_err());
        let mut unheld = Unheld::default();
        unheld.waits(MAX_UNHELD_BYTES).unwrap();
        assert!(unheld.waits(1).is_err());
    }

    /// More than a test's session ever has waiting.
    const SIGNALS: usize = 64 * 1024 * 1024;

    /// A camera's frames after a loss wait for a keyframe, asked at each loss and again every
    /// `KEYFRAME_RETRY`; those of a session that is behind are dropped the same way.
    #[test]
    fn a_camera_waits_for_a_keyframe() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut camera = Camera::default();
        assert_eq!(camera.frame(true, true, false, at(0)), Relay::Goes);
        assert_eq!(camera.frame(true, false, false, at(33)), Relay::Goes);
        // Lost, asked; the keyframe lost in turn, asked again at once.
        let needed = Relay::KeyframeNeeded;
        assert_eq!(camera.frame(false, false, false, at(100)), needed);
        assert_eq!(camera.frame(true, false, false, at(133)), Relay::Dropped);
        assert_eq!(camera.frame(false, false, false, at(200)), needed);
        // The request lost: no loss tells it, only time.
        assert_eq!(camera.frame(true, false, false, at(1199)), Relay::Dropped);
        assert_eq!(camera.frame(true, false, false, at(1200)), needed);
        assert_eq!(camera.frame(true, true, false, at(1300)), Relay::Goes);
        assert_eq!(camera.frame(true, false, false, at(1333)), Relay::Goes);
        // The session behind: dropped, a keyframe too, nothing asked before there is room.
        assert_eq!(camera.frame(true, false, true, at(1400)), Relay::Dropped);
        assert_eq!(camera.frame(true, true, true, at(1433)), Relay::Dropped);
        assert_eq!(camera.frame(true, false, false, at(1466)), needed);
        assert_eq!(camera.frame(true, true, false, at(1500)), Relay::Goes);
    }

    #[test]
    fn nal_units_of_an_access_unit() {
        let stream = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5,
        ];
        let units: Vec<&[u8]> = nal_units(&stream).collect();
        assert_eq!(
            units,
            [&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 5][..]]
        );
    }

    /// The HEVC parameters go on the video's fmtp line, and only there.
    #[test]
    fn hevc_fmtp() {
        let sdp = "v=0\r\na=fmtp:96 profile-id=4;tier-flag=0;level-id=186\r\na=fmtp:104 x=1\r\n";
        assert_eq!(
            with_hevc_fmtp(sdp.to_owned(), Codec::hevc_fmtp(true, false)),
            "v=0\r\na=fmtp:96 profile-id=4;tier-flag=0;level-id=186;\
             profile-compatibility-indicator=08000000;interop-constraints=BE0800000000\r\n\
             a=fmtp:104 x=1\r\n"
        );
    }

    /// The offer says what the stream is: its codec's profile, level and constraints.
    #[tokio::test]
    async fn offers_say_the_stream_format() {
        for (codec, full_chroma, ten_bits, expected) in [
            (
                Codec::Hevc,
                true,
                false,
                "a=fmtp:96 profile-id=4;tier-flag=0;level-id=186;\
                 profile-compatibility-indicator=08000000;interop-constraints=BE0800000000",
            ),
            (
                Codec::Hevc,
                false,
                true,
                "a=fmtp:96 profile-id=2;tier-flag=0;level-id=186;\
                 profile-compatibility-indicator=20000000;interop-constraints=B00000000000",
            ),
            (
                Codec::Av1,
                false,
                true,
                "a=fmtp:96 profile=0;level-idx=19;tier=0",
            ),
            (Codec::Vp9, true, false, "a=fmtp:96 profile-id=1"),
        ] {
            let (signals_tx, mut signals) = inbox::channel(SIGNALS);
            let _peer = Peer::start(
                Start {
                    codec,
                    full_chroma,
                    ten_bits,
                    viewers: vec![VideoViewers::default()],
                    audio_viewers: SoundViewers::default(),
                    mic: None,
                    bitrates: Bitrates {
                        min: 1000,
                        start: 2000,
                        max: 4000,
                        lan: 4000,
                    },
                    udp_ports: None,
                    mux: None,
                    public: Vec::new(),
                    stun: None,
                },
                signals_tx,
                |_| {},
            )
            .unwrap();
            let Some(Signal::Offer(offer)) = signals.recv().await else {
                panic!("no offer");
            };
            let fmtp = offer
                .lines()
                .find(|l| l.starts_with("a=fmtp:96 "))
                .unwrap_or_else(|| panic!("no fmtp in {offer}"));
            assert_eq!(fmtp, expected, "{codec:?}");
            // The sound in the screens' stream: kept in step with their video.
            assert!(offer.contains("a=msid:qdw screen0"), "{offer}");
            assert!(offer.contains("a=msid:qdw sound"), "{offer}");
            // The cameras' H.264 comes first in each video track.
            assert!(
                offer.contains("m=video 9 UDP/TLS/RTP/SAVPF 104 105 96 97"),
                "{offer}"
            );
        }
    }

    /// A client that is another str0m peer, on this host: the offer it takes, the connection,
    /// the data channels both ways (a message sent ahead before the payload queued first), the video and the sound it receives, the keyframe the
    /// session asks for at the start, the bandwidth estimate, the path the media take.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_connects() {
        /// The payload messages queued before the one sent ahead. The peer's task takes the
        /// client's acknowledgements before its commands, so a few may leave before it reads
        /// that one: enough of them that some always wait.
        const PAYLOADS: usize = 20;
        let viewers = VideoViewers::default();
        let audio_viewers = SoundViewers::default();
        let (signals_tx, mut signals) = inbox::channel(SIGNALS);
        let keyframes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let asked = keyframes.clone();
        let peer = Peer::start(
            Start {
                codec: Codec::Vp9,
                full_chroma: false,
                ten_bits: false,
                viewers: vec![viewers.clone()],
                audio_viewers: audio_viewers.clone(),
                mic: None,
                bitrates: Bitrates {
                    min: 1000,
                    start: 2000,
                    max: 4000,
                    lan: 4000,
                },
                udp_ports: None,
                mux: None,
                public: Vec::new(),
                stun: None,
            },
            signals_tx,
            move |_| {
                asked.fetch_add(1, Ordering::Relaxed);
            },
        )
        .unwrap();
        let Some(Signal::Offer(offer)) = signals.recv().await else {
            panic!("no offer");
        };
        assert!(offer.contains("a=fmtp:96 profile-id=0"), "{offer}");
        // The screens' frames carry their playout delay: the extension is offered.
        assert!(
            offer.contains("a=extmap:5 http://www.webrtc.org/experiments/rtp-hdrext/playout-delay"),
            "{offer}"
        );

        // The client, on the first address of the host.
        let address = host_addresses().unwrap()[0];
        let socket = UdpSocket::bind((address, 0)).await.unwrap();
        let local = socket.local_addr().unwrap();
        let mut client = Rtc::builder()
            .set_crypto_provider(Arc::new(str0m_rust_crypto::default_provider()))
            .build(Instant::now());
        let candidate = Candidate::host(local, "udp").unwrap();
        client.add_local_candidate(candidate.clone());
        let answer = client
            .sdp_api()
            .accept_offer(str0m::change::SdpOffer::from_sdp_string(&offer).unwrap())
            .unwrap();
        peer.apply_answer(&answer.to_sdp_string());
        peer.add_ice_candidate(&candidate.to_sdp_string());

        // Frames flow from the start: those before the connection are lost.
        let feeder = std::thread::spawn({
            let (viewers, audio_viewers) = (viewers.clone(), audio_viewers.clone());
            move || {
                for i in 0..300u64 {
                    // A VP9 keyframe's first byte (frame marker, profile 0), then filler.
                    let mut frame = vec![0x82; 3000];
                    frame[1] = i as u8;
                    let frame = EncodedFrame {
                        data: frame.into(),
                        keyframe: true,
                    };
                    crate::session::transport::fan_out(&viewers, &frame);
                    let sound = OpusFrame {
                        data: vec![0xfc, 0xff, 0xfe].into(),
                        pts: Duration::from_millis(10 * i),
                    };
                    crate::session::transport::fan_out(&audio_viewers, &sound);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });

        let mut buffer = vec![0; 2048];
        let mut video = 0;
        let mut sound = 0;
        let mut opened = Vec::new();
        let mut echoed = false;
        let mut sent_to_client = false;
        let mut payloads = 0;
        let mut estimated = false;
        let mut path = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline
            && !(video > 5 && sound > 5 && echoed && sent_to_client && estimated && path.is_some())
        {
            let timeout = loop {
                match client.poll_output().unwrap() {
                    Output::Timeout(t) => break t,
                    Output::Transmit(t) => {
                        let _ = socket.send_to(&t.contents, t.destination).await;
                    }
                    Output::Event(Event::MediaData(data)) => match data.params.spec().codec {
                        RtpCodec::Vp9 => video += 1,
                        RtpCodec::Opus => sound += 1,
                        _ => {}
                    },
                    Output::Event(Event::ChannelOpen(id, label)) => opened.push((id, label)),
                    Output::Event(Event::ChannelData(data)) => {
                        if data.data == b"to the client" {
                            // Ahead of the payload queued before it.
                            assert!(payloads < PAYLOADS, "after {payloads} payload messages");
                            sent_to_client = true;
                        } else {
                            assert_eq!(data.data.len(), 60_000);
                            payloads += 1;
                        }
                    }
                    Output::Event(_) => {}
                }
            };
            // Once the channels are open: a message each way.
            if opened.len() == Channel::ALL.len() && !echoed {
                let (id, _) = opened
                    .iter()
                    .find(|(_, label)| label == Channel::Control.label())
                    .unwrap();
                assert!(
                    client
                        .channel(*id)
                        .unwrap()
                        .write(true, b"from the client")
                        .unwrap()
                );
                for _ in 0..PAYLOADS {
                    peer.send(Channel::Clipboard, vec![1; 60_000]);
                }
                peer.send_ahead(Channel::Clipboard, b"to the client".to_vec());
                echoed = true;
                continue;
            }
            while let Some(signal) = signals.try_recv() {
                match signal {
                    Signal::Message(channel, message) => {
                        assert_eq!(
                            (channel, message.as_slice()),
                            (Channel::Control, &b"from the client"[..])
                        );
                    }
                    Signal::Estimate(kbps) => {
                        assert!((1000..=4000).contains(&kbps), "{kbps}");
                        estimated = true;
                    }
                    Signal::Path(told) => path = Some(told),
                    Signal::Closed => panic!("closed"),
                    _ => {}
                }
            }
            let wait = timeout
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1));
            let input = match tokio::time::timeout(wait, socket.recv_from(&mut buffer)).await {
                Ok(Ok((length, source))) => Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: local,
                        contents: buffer[..length].try_into().unwrap(),
                    },
                ),
                _ => Input::Timeout(Instant::now()),
            };
            client.handle_input(input).unwrap();
        }
        assert_eq!(opened.len(), Channel::ALL.len(), "{opened:?}");
        assert!(
            video > 5 && sound > 5,
            "{video} frames, {sound} sound frames"
        );
        assert!(sent_to_client && estimated);
        // Straight to the client's own address, which its candidate said.
        assert_eq!(
            path,
            Some(Path {
                kind: CandidateKind::Host,
                remote: local
            })
        );
        assert!(keyframes.load(Ordering::Relaxed) >= 1);
        drop(peer);
        assert!(viewers.lock().unwrap().is_empty() && audio_viewers.lock().unwrap().is_empty());
        feeder.join().unwrap();
    }

    /// The LAN: no relay, a client in one of the host's networks, IPv4 or IPv6, whatever the
    /// kind of its candidate.
    #[test]
    fn paths_on_the_lan() {
        let subnets = [
            ("192.168.1.87".parse().unwrap(), 24),
            ("2a01:e0a:9db:60e0:8aae:ddff:fe84:ef8c".parse().unwrap(), 64),
        ];
        let path = |kind, remote: &str| Path {
            kind,
            remote: remote.parse().unwrap(),
        };
        // The bench's own client: a global IPv6 address of the host's /64, a private IPv4
        // address found by the checks.
        assert!(on_lan(
            path(
                CandidateKind::Host,
                "[2a01:e0a:9db:60e0:83f5:a042:2632:32f6]:60538"
            ),
            &subnets
        ));
        assert!(on_lan(
            path(CandidateKind::PeerReflexive, "192.168.1.185:59810"),
            &subnets
        ));
        assert!(on_lan(
            path(CandidateKind::Host, "[::ffff:192.168.1.185]:59810"),
            &subnets
        ));
        // Through a relay, even one on the host's network: the WAN.
        assert!(!on_lan(
            path(CandidateKind::Relayed, "192.168.1.87:3478"),
            &subnets
        ));
        // Another network, private or not: the WAN.
        assert!(!on_lan(
            path(CandidateKind::Host, "192.168.2.10:5000"),
            &subnets
        ));
        assert!(!on_lan(
            path(CandidateKind::Host, "10.0.0.5:5000"),
            &subnets
        ));
        assert!(!on_lan(
            path(
                CandidateKind::ServerReflexive,
                "[2a01:e0a:9db:60e1::1]:5000"
            ),
            &subnets
        ));
        assert!(!on_lan(
            path(CandidateKind::Host, "192.168.1.185:5000"),
            &[]
        ));
    }

    #[test]
    fn networks_by_prefix() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(same_network(ip("10.1.2.3"), ip("10.9.9.9"), 8));
        assert!(!same_network(ip("10.1.2.3"), ip("11.1.2.3"), 8));
        assert!(!same_network(ip("10.1.2.3"), ip("10.1.2.4"), 32));
        assert!(same_network(ip("1.2.3.4"), ip("5.6.7.8"), 0));
        assert!(same_network(ip("fe80::1"), ip("fe80::2"), 64));
        assert!(!same_network(ip("10.1.2.3"), ip("::1"), 0));
    }

    /// A pair's client side the candidates listed takes their kind; another is peer reflexive.
    #[test]
    fn path_kinds() {
        let relay: SocketAddr = "203.0.113.5:3478".parse().unwrap();
        let kinds = HashMap::from([(relay, CandidateKind::Relayed)]);
        assert_eq!(path_kind(&kinds, relay), CandidateKind::Relayed);
        assert_eq!(
            path_kind(&kinds, "198.51.100.7:51000".parse().unwrap()),
            CandidateKind::PeerReflexive
        );
    }

    /// A str0m client of `peer`, on this host, from `offer`: the VP9 frames it receives in
    /// ten seconds, five at most.
    async fn video_received(offer: &str, peer: &Peer) -> usize {
        let address = host_addresses().unwrap()[0];
        let socket = UdpSocket::bind((address, 0)).await.unwrap();
        let local = socket.local_addr().unwrap();
        let mut client = Rtc::builder()
            .set_crypto_provider(Arc::new(str0m_rust_crypto::default_provider()))
            .build(Instant::now());
        let candidate = Candidate::host(local, "udp").unwrap();
        client.add_local_candidate(candidate.clone());
        let answer = client
            .sdp_api()
            .accept_offer(str0m::change::SdpOffer::from_sdp_string(offer).unwrap())
            .unwrap();
        peer.apply_answer(&answer.to_sdp_string());
        peer.add_ice_candidate(&candidate.to_sdp_string());
        let mut buffer = vec![0; 2048];
        let mut video = 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && video < 5 {
            let timeout = loop {
                match client.poll_output().unwrap() {
                    Output::Timeout(t) => break t,
                    Output::Transmit(t) => {
                        let _ = socket.send_to(&t.contents, t.destination).await;
                    }
                    Output::Event(Event::MediaData(data))
                        if data.params.spec().codec == RtpCodec::Vp9 =>
                    {
                        video += 1
                    }
                    Output::Event(_) => {}
                }
            };
            let wait = timeout
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1));
            let input = match tokio::time::timeout(wait, socket.recv_from(&mut buffer)).await {
                Ok(Ok((length, source))) => Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: local,
                        contents: buffer[..length].try_into().unwrap(),
                    },
                ),
                _ => Input::Timeout(Instant::now()),
            };
            client.handle_input(input).unwrap();
        }
        video
    }

    /// Two sessions on one UDP port (`[listen] udp_port`): their offers give the same port,
    /// and each client receives its video through it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_sessions_on_one_port() {
        let mux = Arc::new(crate::network::mux::Mux::new(0));
        let viewers = VideoViewers::default();
        let start = || Start {
            codec: Codec::Vp9,
            full_chroma: false,
            ten_bits: false,
            viewers: vec![viewers.clone()],
            audio_viewers: SoundViewers::default(),
            mic: None,
            bitrates: Bitrates {
                min: 1000,
                start: 2000,
                max: 4000,
                lan: 4000,
            },
            udp_ports: None,
            mux: Some(mux.clone()),
            public: Vec::new(),
            stun: None,
        };
        let (a_tx, mut a_signals) = inbox::channel(SIGNALS);
        let (b_tx, mut b_signals) = inbox::channel(SIGNALS);
        let a = Peer::start(start(), a_tx, |_| {}).unwrap();
        let b = Peer::start(start(), b_tx, |_| {}).unwrap();
        let (Some(Signal::Offer(a_offer)), Some(Signal::Offer(b_offer))) =
            (a_signals.recv().await, b_signals.recv().await)
        else {
            panic!("no offers");
        };
        let ports = |offer: &str| -> Vec<String> {
            offer
                .lines()
                .filter(|l| l.starts_with("a=candidate:"))
                .map(|l| l.split(' ').nth(5).unwrap().to_owned())
                .collect()
        };
        assert!(!ports(&a_offer).is_empty());
        assert_eq!(ports(&a_offer), ports(&b_offer));

        let stop = Arc::new(AtomicBool::new(false));
        let feeder = std::thread::spawn({
            let (viewers, stop) = (viewers.clone(), stop.clone());
            move || {
                while !stop.load(Ordering::Relaxed) {
                    let frame = EncodedFrame {
                        data: vec![0x82; 3000].into(),
                        keyframe: true,
                    };
                    crate::session::transport::fan_out(&viewers, &frame);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        });
        let (a_video, b_video) =
            tokio::join!(video_received(&a_offer, &a), video_received(&b_offer, &b));
        stop.store(true, Ordering::Relaxed);
        feeder.join().unwrap();
        assert!(
            a_video >= 5 && b_video >= 5,
            "{a_video} and {b_video} frames"
        );
    }

    /// With a range of UDP ports and a public address, the offer's candidates are on ports of
    /// the range, and the public address comes as a server-reflexive candidate on the port of
    /// the socket the host reaches it from (203.0.113.7: an address of TEST-NET-3, RFC 5737,
    /// reached through the default route).
    #[tokio::test]
    async fn public_address_and_udp_ports() {
        let (signals_tx, mut signals) = inbox::channel(SIGNALS);
        let public: IpAddr = "203.0.113.7".parse().unwrap();
        let _peer = Peer::start(
            Start {
                codec: Codec::Vp9,
                full_chroma: false,
                ten_bits: false,
                viewers: vec![VideoViewers::default()],
                audio_viewers: SoundViewers::default(),
                mic: None,
                bitrates: Bitrates {
                    min: 1000,
                    start: 2000,
                    max: 4000,
                    lan: 4000,
                },
                udp_ports: Some((47100, 47199)),
                mux: None,
                public: vec![public],
                stun: None,
            },
            signals_tx,
            |_| {},
        )
        .unwrap();
        let Some(Signal::Offer(offer)) = signals.recv().await else {
            panic!("no offer");
        };
        let candidates: Vec<&str> = offer
            .lines()
            .filter(|l| l.starts_with("a=candidate:"))
            .collect();
        // a=candidate:<foundation> <component> <transport> <priority> <address> <port> typ ...
        let port = |line: &str| -> u16 { line.split(' ').nth(5).unwrap().parse().unwrap() };
        assert!(!candidates.is_empty(), "{offer}");
        for line in &candidates {
            assert!((47100..=47199).contains(&port(line)), "{line}");
        }
        if route_source(public).is_some() {
            let srflx: Vec<&&str> = candidates
                .iter()
                .filter(|l| l.contains(" typ srflx"))
                .collect();
            assert_eq!(srflx.len(), 1, "{offer}");
            assert!(srflx[0].contains(" 203.0.113.7 "), "{}", srflx[0]);
        }
    }
}
