// SPDX-License-Identifier: MPL-2.0

//! What the sessions of the viewers ([`crate::session::peer`]) share with the rest of the server:
//! the signals a session gives, its data channels, and the viewers the encoders feed.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use qdw_audio::OpusFrame;
use qdw_protocol::{
    CAMERA_CHANNEL, CLIPBOARD_CHANNEL, CONTROL_CHANNEL, INPUT_CHANNEL, IPP_CHANNEL,
    POINTER_CHANNEL, USB_CHANNEL,
};
use qdw_screen::encode::{Codec, EncodedFrame};

use crate::session::audio::Mic;

/// The guest screens a session carries, at most: one video track each.
pub const MAX_SCREENS: usize = 4;

/// What the session has to send to the browser.
#[derive(Debug)]
pub enum Signal {
    /// The offer, with the server's candidates in it.
    Offer(String),
    /// A data channel is open: messages can go on it.
    Open(Channel),
    /// A message came on a data channel.
    Message(Channel, Vec<u8>),
    /// An H.264 access unit (Annex B) from a client camera, on the track of `mid`.
    CameraFrame { mid: String, data: Vec<u8> },
    /// A new estimate of the bandwidth to the client, in kbit/s.
    Estimate(u32),
    /// The candidate pair the media go on, when it is chosen and whenever it changes.
    Path(Path),
    /// The connection failed or ended; the session is over.
    Closed,
}

/// The candidate pair a session's media go on, by its client's side: the kind of the client's
/// candidate, and its address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Path {
    pub kind: str0m::CandidateKind,
    pub remote: std::net::SocketAddr,
}

/// The data channels of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Channel {
    /// Keyboard and pointer, from the client.
    Input,
    /// The guest pointer, to the client.
    Pointer,
    /// The clipboard, both ways.
    Clipboard,
    /// What the client wants of its session, from the client.
    Control,
    /// The client's cameras, both ways.
    Camera,
    /// The client's USB devices, both ways.
    Usb,
    /// The client's IPP printers, both ways.
    Ipp,
}

impl Channel {
    pub const ALL: [Self; 7] = [
        Self::Input,
        Self::Pointer,
        Self::Clipboard,
        Self::Control,
        Self::Camera,
        Self::Usb,
        Self::Ipp,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Input => INPUT_CHANNEL,
            Self::Pointer => POINTER_CHANNEL,
            Self::Clipboard => CLIPBOARD_CHANNEL,
            Self::Control => CONTROL_CHANNEL,
            Self::Camera => CAMERA_CHANNEL,
            Self::Usb => USB_CHANNEL,
            Self::Ipp => IPP_CHANNEL,
        }
    }
}

/// The bounds of the bandwidth estimation, in kbit/s: the estimate starts at `start` and stays
/// within `min` and `max`, or `lan` on a path within the host's own networks (see
/// `peer::on_lan`).
#[derive(Debug, Clone, Copy)]
pub struct Bitrates {
    pub min: u32,
    pub start: u32,
    pub max: u32,
    /// The most on the host's own networks: the codec's highest level (see
    /// `qdw_screen::encode::Settings::codec_ceiling`). Never under `max`.
    pub lan: u32,
}

/// How clients reach the host's UDP sockets, beyond its own addresses.
#[derive(Debug, Clone, Default)]
pub struct Network {
    /// The address the clients reach the host at from outside, behind a NAT that forwards the
    /// UDP ports to it, keeping their numbers: an IP address or a host name, resolved for each
    /// session (a dynamic DNS name follows the address).
    pub public_address: Option<String>,
    /// The UDP ports the sessions' sockets take, inclusive, those the NAT forwards; any when
    /// `None`.
    pub udp_ports: Option<(u16, u16)>,
    /// One UDP port for every session instead (`crate::network::mux`): the only one to
    /// forward.
    pub udp_port: Option<u16>,
    /// A STUN server, "host:port": each session asks it the address a NAT maps its sockets to,
    /// and gives it to the clients for theirs. Without one, the server and its clients reveal
    /// their addresses to no third party, and a client outside the host's network reaches it
    /// only through forwarded ports.
    pub stun: Option<String>,
    /// The TURN servers the clients may relay their media through, when they cannot reach the
    /// host directly.
    pub turn: Vec<crate::network::turn::Server>,
}

/// Where a stream's encoded frames `F` go for one viewer, called on the encoder's thread.
pub struct Viewer<F> {
    id: u64,
    push: Box<dyn FnMut(&F) + Send>,
}

impl<F> Viewer<F> {
    /// A viewer that takes the frames with `push`, under `id`.
    pub fn new(id: u64, push: impl FnMut(&F) + Send + 'static) -> Self {
        Self {
            id,
            push: Box::new(push),
        }
    }
}

/// A new identity for a viewer: its session takes it out of the viewers by it (see
/// [`leave`]).
pub fn viewer_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The viewers of a stream: a console's video, or the guest's sound.
pub type Viewers<F> = Arc<Mutex<Vec<Viewer<F>>>>;

/// The viewers of a console's video.
pub type VideoViewers = Viewers<EncodedFrame>;

/// The viewers of the guest's sound.
pub type SoundViewers = Viewers<OpusFrame>;

/// Send an encoded frame to every viewer of its stream.
pub fn fan_out<F>(viewers: &Viewers<F>, frame: &F) {
    for viewer in viewers.lock().unwrap().iter_mut() {
        (viewer.push)(frame);
    }
}

/// Take the viewer `id` out of `viewers`.
pub fn leave<F>(viewers: &Viewers<F>, id: u64) {
    viewers.lock().unwrap().retain(|v| v.id != id);
}

/// What a session is made of.
pub struct Start {
    pub codec: Codec,
    pub full_chroma: bool,
    /// In 10 bits, as the offer says.
    pub ten_bits: bool,
    /// The viewers of each screen's encoder, one video track each, in order.
    pub viewers: Vec<VideoViewers>,
    /// The viewers of the guest's sound.
    pub audio_viewers: SoundViewers,
    /// The guest's microphone, for a client that may speak in it.
    pub mic: Option<Arc<Mic>>,
    pub bitrates: Bitrates,
    /// The UDP ports the sockets take (see `Network::udp_ports`).
    pub udp_ports: Option<(u16, u16)>,
    /// The sockets of the one port for every session, when the host has one
    /// (`Network::udp_port`): `udp_ports` then does not count.
    pub mux: Option<Arc<crate::network::mux::Mux>>,
    /// The host's public addresses, `Network::public_address` resolved: announced on the
    /// ports of the sockets that reach them.
    pub public: Vec<std::net::IpAddr>,
    /// The STUN server, `Network::stun` resolved.
    pub stun: Option<std::net::SocketAddr>,
}

pub use crate::session::peer::Peer as Session;
