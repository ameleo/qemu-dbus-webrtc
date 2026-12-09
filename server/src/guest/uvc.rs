// SPDX-License-Identifier: MPL-2.0

//! A camera of the client, shown in the guest as a USB video class (UVC 1.5) camera, without
//! the guest agent: the server speaks usbredir on one of the VM's usb-redir slots as the
//! usb-host, the side that owns the device, and plays the device itself. The guest takes it
//! with its own UVC driver (usbvideo.sys, uvcvideo).
//!
//! PROTOTYPE: the camera has two formats in the sizes the client announced. The first is
//! H.264, in the UVC 1.5 H.264 payload format: the client's own video, relayed as it comes, without
//! transcoding. The second is uncompressed YUY2 with a test pattern: an application showing the
//! pattern did not take H.264.
//!
//! The usbredir side follows the protocol description, version 0.7 (usbredir's
//! usb-redirection-protocol.md); the device side follows the USB 2.0 specification (chapter 9)
//! and the USB Device Class Definition for Video Devices, revision 1.5, with its uncompressed
//! and H.264 payload formats. One configuration: a VideoControl interface with a camera terminal and a
//! streaming output terminal, and a VideoStreaming interface with one bulk IN endpoint. Each
//! bulk transfer is one payload: a 2-byte header, then part of a frame (an access unit for
//! H.264).

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// pid.codes' vendor id and one of its test product ids: for the prototype only, a product id
/// of our own is needed before this ships.
const VENDOR_ID: u16 = 0x1209;
const PRODUCT_ID: u16 = 0x0001;

/// The largest frame offered: 1920x1080.
const MAX_WIDTH: u32 = 1920;
const MAX_HEIGHT: u32 = 1080;
/// The most frame sizes offered.
const MAX_FRAMES: usize = 8;

/// A frame size the camera offers, and its frame interval in 100 ns units. `format`: its index
/// in the client's announcement, which the client streams in H.264.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameSize {
    pub format: u32,
    pub width: u16,
    pub height: u16,
    pub interval: u32,
}

impl FrameSize {
    /// A size of the client's camera, if the camera can offer it: even, within 1920x1080, at
    /// least 1 frame a second.
    pub fn new(
        format: u32,
        width: u32,
        height: u32,
        fps_numerator: u32,
        fps_denominator: u32,
    ) -> Option<Self> {
        if width == 0
            || height == 0
            || !width.is_multiple_of(2)
            || width > MAX_WIDTH
            || height > MAX_HEIGHT
            || fps_numerator == 0
            || fps_denominator == 0
        {
            return None;
        }
        let interval = u64::from(fps_denominator) * 10_000_000 / u64::from(fps_numerator);
        Some(Self {
            format,
            width: width as u16,
            height: height as u16,
            interval: u32::try_from(interval)
                .ok()
                .filter(|&i| i > 0 && i <= 10_000_000)?,
        })
    }

    /// Bytes in a YUY2 frame: 2 per pixel.
    fn bytes(self) -> u32 {
        u32::from(self.width) * u32::from(self.height) * 2
    }
}

/// The sizes the camera offers, from the client's: the valid ones, without repeats, at most
/// [`MAX_FRAMES`].
pub fn frame_sizes(sizes: impl IntoIterator<Item = Option<FrameSize>>) -> Vec<FrameSize> {
    let mut kept: Vec<FrameSize> = Vec::new();
    for size in sizes.into_iter().flatten() {
        if !kept
            .iter()
            .any(|k| k.width == size.width && k.height == size.height)
        {
            kept.push(size);
        }
    }
    kept.truncate(MAX_FRAMES);
    kept
}

// --- usbredir ---------------------------------------------------------------------------------

mod packet {
    pub const HELLO: u32 = 0;
    pub const DEVICE_CONNECT: u32 = 1;
    pub const RESET: u32 = 3;
    pub const INTERFACE_INFO: u32 = 4;
    pub const EP_INFO: u32 = 5;
    pub const SET_CONFIGURATION: u32 = 6;
    pub const GET_CONFIGURATION: u32 = 7;
    pub const CONFIGURATION_STATUS: u32 = 8;
    pub const SET_ALT_SETTING: u32 = 9;
    pub const GET_ALT_SETTING: u32 = 10;
    pub const ALT_SETTING_STATUS: u32 = 11;
    pub const START_ISO_STREAM: u32 = 12;
    pub const STOP_ISO_STREAM: u32 = 13;
    pub const ISO_STREAM_STATUS: u32 = 14;
    pub const START_INTERRUPT_RECEIVING: u32 = 15;
    pub const STOP_INTERRUPT_RECEIVING: u32 = 16;
    pub const INTERRUPT_RECEIVING_STATUS: u32 = 17;
    pub const ALLOC_BULK_STREAMS: u32 = 18;
    pub const FREE_BULK_STREAMS: u32 = 19;
    pub const BULK_STREAMS_STATUS: u32 = 20;
    pub const CANCEL_DATA_PACKET: u32 = 21;
    pub const FILTER_REJECT: u32 = 22;
    pub const CONTROL_PACKET: u32 = 100;
    pub const BULK_PACKET: u32 = 101;
}

mod status {
    pub const SUCCESS: u8 = 0;
    pub const CANCELLED: u8 = 1;
    pub const INVAL: u8 = 2;
    pub const STALL: u8 = 4;
}

/// Capabilities, as bit numbers. QEMU attaches a device to an xHCI controller only if the
/// usb-host has the last three.
mod cap {
    pub const CONNECT_DEVICE_VERSION: u32 = 1;
    pub const EP_INFO_MAX_PACKET_SIZE: u32 = 4;
    pub const IDS_64BITS: u32 = 5;
    pub const BULK_LENGTH_32BITS: u32 = 6;
}

const OUR_CAPS: u32 = 1 << cap::CONNECT_DEVICE_VERSION
    | 1 << cap::EP_INFO_MAX_PACKET_SIZE
    | 1 << cap::IDS_64BITS
    | 1 << cap::BULK_LENGTH_32BITS;

/// A packet of the usb-guest.
#[derive(Debug, PartialEq)]
struct Packet {
    kind: u32,
    id: u64,
    body: Vec<u8>,
}

/// The largest packet taken from the usb-guest: it sends control transfers (at most 64 KiB)
/// and requests, never bulk data, to a camera.
const MAX_PACKET: usize = 70_000;

/// The packets in `buffer`, taken out of it as they are whole. `ids64`: whether the header has
/// a 64-bit id, which both sides agree on in their hellos; until then, 32 bits.
fn take_packets(buffer: &mut Vec<u8>, ids64: &mut bool, ours: u32) -> Result<Vec<Packet>> {
    let mut packets = Vec::new();
    let mut at = 0;
    loop {
        let header = if *ids64 { 16 } else { 12 };
        if buffer.len() - at < header {
            break;
        }
        let word = |i: usize| u32::from_le_bytes(buffer[at + i..at + i + 4].try_into().unwrap());
        let kind = word(0);
        let length = word(4) as usize;
        if length > MAX_PACKET {
            bail!("usbredir packet of {length} bytes");
        }
        let id = if *ids64 {
            u64::from_le_bytes(buffer[at + 8..at + 16].try_into().unwrap())
        } else {
            u64::from(word(8))
        };
        if buffer.len() - at - header < length {
            break;
        }
        let body = buffer[at + header..at + header + length].to_vec();
        at += header + length;
        if kind == packet::HELLO {
            let theirs = body
                .get(64..68)
                .map_or(0, |c| u32::from_le_bytes(c.try_into().unwrap()));
            // Every packet after the hellos: they come first both ways.
            *ids64 = theirs & ours & (1 << cap::IDS_64BITS) != 0;
            for needed in [cap::EP_INFO_MAX_PACKET_SIZE, cap::BULK_LENGTH_32BITS] {
                if theirs & (1 << needed) == 0 {
                    bail!("the usb-guest lacks usbredir capability {needed}");
                }
            }
        }
        packets.push(Packet { kind, id, body });
    }
    buffer.drain(..at);
    Ok(packets)
}

/// A packet for the usb-guest.
fn encode(kind: u32, id: u64, ids64: bool, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + body.len());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    if ids64 {
        out.extend_from_slice(&id.to_le_bytes());
    } else {
        out.extend_from_slice(&(id as u32).to_le_bytes());
    }
    out.extend_from_slice(body);
    out
}

fn hello() -> Vec<u8> {
    let mut body = vec![0u8; 64];
    let version = concat!("qemu-dbus-webrtc ", env!("CARGO_PKG_VERSION"));
    body[..version.len()].copy_from_slice(version.as_bytes());
    body.extend_from_slice(&OUR_CAPS.to_le_bytes());
    encode(packet::HELLO, 0, false, &body)
}

// --- the device's descriptors ---------------------------------------------------------------

/// The bulk IN endpoint that carries the video.
const VIDEO_ENDPOINT: u8 = 0x81;
const BULK_MAX_PACKET: u16 = 512;
/// The most bytes of one bulk payload, its header included: a frame goes in several, as real
/// bulk cameras send it.
const MAX_PAYLOAD: usize = 32 * 1024;
/// The payload header: its length and flags, the presentation time, the source clock.
const HEADER: usize = 12;
/// The UVC clock, in Hz: the payload headers' times count in it.
const CLOCK_HZ: u32 = 48_000_000;

/// YUY2's GUID ({32595559-0000-0010-8000-00AA00389B71}), as the descriptor carries it.
const YUY2: [u8; 16] = [
    0x59, 0x55, 0x59, 0x32, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// The formats' indexes: H.264 first, the format applications take by default.
const FORMAT_H264: u8 = 1;
const FORMAT_YUY2: u8 = 2;
/// PROTOTYPE: whether the test pattern is offered too. Without it, the guest's applications
/// take H.264 or nothing.
const OFFER_PATTERN: bool = true;
/// PROTOTYPE: whether H.264 is offered.
const OFFER_H264: bool = true;

/// The descriptors' index of a format: the offered ones, numbered from 1.
fn format_index(format: u8) -> u8 {
    if format == FORMAT_YUY2 && OFFER_H264 {
        2
    } else {
        1
    }
}

/// The format of a descriptors' index.
fn format_of(index: u8) -> u8 {
    match index {
        1 if OFFER_H264 => FORMAT_H264,
        _ if OFFER_PATTERN => FORMAT_YUY2,
        _ => FORMAT_H264,
    }
}

/// The interfaces' protocol of a UVC 1.5 function.
const PC_PROTOCOL_15: u8 = 0x01;

const STRING_MANUFACTURER: u8 = 1;
const STRING_PRODUCT: u8 = 2;
const STRING_SERIAL: u8 = 3;

fn device_descriptor() -> Vec<u8> {
    let mut d = vec![18, 1];
    d.extend_from_slice(&0x0200u16.to_le_bytes()); // USB 2.0
    // Miscellaneous class, common class, interface association: the interfaces are told by
    // their association descriptor.
    d.extend_from_slice(&[0xEF, 0x02, 0x01, 64]);
    d.extend_from_slice(&VENDOR_ID.to_le_bytes());
    d.extend_from_slice(&PRODUCT_ID.to_le_bytes());
    d.extend_from_slice(&0x0100u16.to_le_bytes());
    d.extend_from_slice(&[STRING_MANUFACTURER, STRING_PRODUCT, STRING_SERIAL, 1]);
    d
}

/// The device qualifier a high-speed device has: what it would be at full speed.
fn qualifier_descriptor() -> Vec<u8> {
    let mut d = vec![10, 6];
    d.extend_from_slice(&0x0200u16.to_le_bytes());
    d.extend_from_slice(&[0xEF, 0x02, 0x01, 64, 1, 0]);
    d
}

/// The configuration, with all its interfaces, class descriptors and endpoint.
fn configuration_descriptor(sizes: &[FrameSize]) -> Vec<u8> {
    // VideoControl: header, camera input terminal (1), output terminal (2).
    let mut terminals = Vec::new();
    // Camera terminal: no control.
    terminals.extend_from_slice(&[18, 0x24, 0x02, 1]);
    terminals.extend_from_slice(&0x0201u16.to_le_bytes()); // ITT_CAMERA
    terminals.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0]);
    // Encoding unit (3), fed by the camera terminal: no control.
    terminals.extend_from_slice(&[13, 0x24, 0x07, 3, 1, 0, 3, 0, 0, 0, 0, 0, 0]);
    // Streaming output terminal, fed by the encoding unit.
    terminals.extend_from_slice(&[9, 0x24, 0x03, 2]);
    terminals.extend_from_slice(&0x0101u16.to_le_bytes()); // TT_STREAMING
    terminals.extend_from_slice(&[0, 3, 0]);
    let mut vc_header = vec![13, 0x24, 0x01];
    vc_header.extend_from_slice(&0x0150u16.to_le_bytes()); // UVC 1.5
    vc_header.extend_from_slice(&((13 + terminals.len()) as u16).to_le_bytes());
    vc_header.extend_from_slice(&CLOCK_HZ.to_le_bytes());
    vc_header.extend_from_slice(&[1, 1]); // one streaming interface: 1

    // VideoStreaming: input header, then each format with its frames and color matching.
    // BT.709 primaries and transfer, SMPTE 170M (BT.601) matrix: the class's defaults.
    let color = [6, 0x24, 0x0D, 1, 1, 4];
    // H.264 (UVC 1.5 H.264 payload, table 3-1): one stream, no simulcast nor scalability.
    let peak_macroblocks = sizes
        .iter()
        .map(|size| {
            let macroblocks =
                u64::from(size.width).div_ceil(16) * u64::from(size.height).div_ceil(16);
            macroblocks * 10_000_000 / u64::from(size.interval)
        })
        .max()
        .unwrap_or(0);
    let mut formats = Vec::new();
    if OFFER_H264 {
        formats.extend_from_slice(&[52, 0x24, 0x13, FORMAT_H264, sizes.len() as u8]);
        // Default frame 1, a frame to answer a command, one slice per frame, IDR frames with
        // SPS and PPS, no resolution scaling, reserved, variable bit rate.
        formats.extend_from_slice(&[1, 1, 0, 0x02, 0, 0, 0x01]);
        // Macroblocks a second, in thousands, for one stream; none for the other layouts.
        formats.extend_from_slice(&(peak_macroblocks.div_ceil(1000) as u16).to_le_bytes());
        formats.extend_from_slice(&[0; 38]);
        for (i, size) in sizes.iter().enumerate() {
            // Up to 20 Mbit/s: what a client camera sends at most.
            let bits_per_second: u32 = 20_000_000;
            let pixels = u32::from(size.width) * u32::from(size.height);
            // The lowest level for the size at 30 frames a second: 3.0, 3.1, 4.0.
            let level: u8 = match pixels {
                0..=414_720 => 30,
                414_721..=921_600 => 31,
                _ => 40,
            };
            formats.extend_from_slice(&[44 + 4, 0x24, 0x14, i as u8 + 1]);
            formats.extend_from_slice(&size.width.to_le_bytes());
            formats.extend_from_slice(&size.height.to_le_bytes());
            formats.extend_from_slice(&1u16.to_le_bytes()); // square samples
            formats.extend_from_slice(&1u16.to_le_bytes());
            // Constrained Baseline, what the client's WebRTC sends, as the payload specification
            // writes it (table 3-2): 0x4240, though the stream's own constraint flags are 0xE0.
            formats.extend_from_slice(&0x4240u16.to_le_bytes());
            formats.push(level);
            formats.extend_from_slice(&0u16.to_le_bytes()); // constrained toolset: reserved
            // Usages: real-time mode 0, and file storage I and P, which every device has.
            formats.extend_from_slice(&0x0001_0001u32.to_le_bytes());
            // CAVLC only, no picture reordering: Constrained Baseline.
            formats.extend_from_slice(&0x0021u16.to_le_bytes());
            formats.extend_from_slice(&[0; 8]); // no SVC, no MVC
            formats.extend_from_slice(&(bits_per_second / 20).to_le_bytes());
            formats.extend_from_slice(&bits_per_second.to_le_bytes());
            formats.extend_from_slice(&size.interval.to_le_bytes());
            formats.push(1); // one interval
            formats.extend_from_slice(&size.interval.to_le_bytes());
        }
        formats.extend_from_slice(&color);
    }
    let count = u8::from(OFFER_H264) + u8::from(OFFER_PATTERN);
    if OFFER_PATTERN {
        formats.extend_from_slice(&[27, 0x24, 0x04, format_index(FORMAT_YUY2), sizes.len() as u8]);
        formats.extend_from_slice(&YUY2);
        formats.extend_from_slice(&[16, 1, 0, 0, 0, 0]);
        for (i, size) in sizes.iter().enumerate() {
            let bits_per_second = size.bytes() * 8 * (10_000_000 / size.interval);
            formats.extend_from_slice(&[30, 0x24, 0x05, i as u8 + 1, 0]);
            formats.extend_from_slice(&size.width.to_le_bytes());
            formats.extend_from_slice(&size.height.to_le_bytes());
            formats.extend_from_slice(&bits_per_second.to_le_bytes());
            formats.extend_from_slice(&bits_per_second.to_le_bytes());
            formats.extend_from_slice(&size.bytes().to_le_bytes());
            formats.extend_from_slice(&size.interval.to_le_bytes());
            formats.push(1); // one discrete interval
            formats.extend_from_slice(&size.interval.to_le_bytes());
        }
        formats.extend_from_slice(&color);
    }
    let header_length = 13 + count;
    let mut vs_header = vec![header_length, 0x24, 0x01, count];
    vs_header
        .extend_from_slice(&((usize::from(header_length) + formats.len()) as u16).to_le_bytes());
    // Endpoint, no dynamic format change, terminal 2, no still image, no trigger, one
    // control byte per format: no control.
    vs_header.extend_from_slice(&[VIDEO_ENDPOINT, 0, 2, 0, 0, 0, 1]);
    vs_header.extend(std::iter::repeat_n(0, usize::from(count)));

    let mut body = Vec::new();
    // Interface association: interfaces 0 and 1, video interface collection.
    body.extend_from_slice(&[8, 0x0B, 0, 2, 0x0E, 0x03, 0, STRING_PRODUCT]);
    // VideoControl interface, no endpoint; UVC 1.5 protocol (PC_PROTOCOL_15), which UVC 1.5
    // requires of both interfaces.
    body.extend_from_slice(&[9, 4, 0, 0, 0, 0x0E, 0x01, PC_PROTOCOL_15, STRING_PRODUCT]);
    body.extend_from_slice(&vc_header);
    body.extend_from_slice(&terminals);
    // VideoStreaming interface, one endpoint.
    body.extend_from_slice(&[9, 4, 1, 0, 1, 0x0E, 0x02, PC_PROTOCOL_15, 0]);
    body.extend_from_slice(&vs_header);
    body.extend_from_slice(&formats);
    body.extend_from_slice(&[7, 5, VIDEO_ENDPOINT, 0x02]);
    body.extend_from_slice(&BULK_MAX_PACKET.to_le_bytes());
    body.push(0);

    let mut d = vec![9, 2];
    d.extend_from_slice(&((9 + body.len()) as u16).to_le_bytes());
    // Two interfaces, configuration 1, no string, bus powered, 500 mA.
    d.extend_from_slice(&[2, 1, 0, 0x80, 250]);
    d.extend_from_slice(&body);
    d
}

fn string_descriptor(text: &str) -> Vec<u8> {
    let units: Vec<u16> = text.encode_utf16().take(126).collect();
    let mut d = vec![(2 + units.len() * 2) as u8, 3];
    for unit in units {
        d.extend_from_slice(&unit.to_le_bytes());
    }
    d
}

/// Where each endpoint goes, for the usb-guest: OUT endpoints 0 to 15, then IN 0 to 15.
fn ep_info() -> Vec<u8> {
    let mut types = [255u8; 32];
    let intervals = [0u8; 32];
    let mut interfaces = [0u8; 32];
    let mut max_packet = [0u16; 32];
    for control in [0, 16] {
        types[control] = 0;
        max_packet[control] = 64;
    }
    let video = 16 + usize::from(VIDEO_ENDPOINT & 0x0F);
    types[video] = 2;
    interfaces[video] = 1;
    max_packet[video] = BULK_MAX_PACKET;
    let mut body = Vec::with_capacity(160);
    body.extend_from_slice(&types);
    body.extend_from_slice(&intervals);
    body.extend_from_slice(&interfaces);
    for size in max_packet {
        body.extend_from_slice(&size.to_le_bytes());
    }
    body
}

fn interface_info() -> Vec<u8> {
    let mut body = 2u32.to_le_bytes().to_vec();
    let mut numbers = [0u8; 32];
    let mut classes = [0u8; 32];
    let mut subclasses = [0u8; 32];
    numbers[1] = 1;
    classes[..2].copy_from_slice(&[0x0E, 0x0E]);
    subclasses[..2].copy_from_slice(&[0x01, 0x02]);
    let mut protocols = [0u8; 32];
    protocols[..2].copy_from_slice(&[PC_PROTOCOL_15, PC_PROTOCOL_15]);
    for array in [numbers, classes, subclasses, protocols] {
        body.extend_from_slice(&array);
    }
    body
}

fn device_connect() -> Vec<u8> {
    // High speed, the device descriptor's class.
    let mut body = vec![2, 0xEF, 0x02, 0x01];
    body.extend_from_slice(&VENDOR_ID.to_le_bytes());
    body.extend_from_slice(&PRODUCT_ID.to_le_bytes());
    body.extend_from_slice(&0x0100u16.to_le_bytes());
    body
}

// --- the device -----------------------------------------------------------------------------

/// The UVC 1.5 streaming parameters (probe and commit controls): 48 bytes.
const PROBE_LENGTH: usize = 48;

/// Request codes of the video class.
mod request {
    pub const SET_CUR: u8 = 0x01;
    pub const GET_CUR: u8 = 0x81;
    pub const GET_MIN: u8 = 0x82;
    pub const GET_MAX: u8 = 0x83;
    pub const GET_RES: u8 = 0x84;
    pub const GET_LEN: u8 = 0x85;
    pub const GET_INFO: u8 = 0x86;
    pub const GET_DEF: u8 = 0x87;
    pub const VS_PROBE: u8 = 1;
    pub const VS_COMMIT: u8 = 2;
    pub const VC_REQUEST_ERROR_CODE: u8 = 2;
}

/// A bulk IN request of the usb-guest, waiting for video: its id and how many bytes it takes.
#[derive(Debug)]
struct Request {
    id: u64,
    length: usize,
}

/// What the guest asks of the client's camera.
#[derive(Debug, PartialEq)]
pub enum Call {
    /// Stream in this format of the client's announcement.
    Start(u32),
    Stop,
    /// The guest needs a keyframe.
    Keyframe,
}

/// Access units waiting for the guest, at most: past that, it takes them more slowly than
/// they come, and they are dropped until a keyframe.
const QUEUED_UNITS: usize = 8;

/// The camera as the guest sees it.
struct Device {
    name: String,
    serial: String,
    sizes: Vec<FrameSize>,
    ids64: bool,
    configuration: u8,
    /// The format and frame size (an index in `sizes`) last probed, and committed.
    probed: (u8, usize),
    committed: Option<(u8, usize)>,
    requests: VecDeque<Request>,
    /// H.264 access units of the client, waiting for the guest.
    units: VecDeque<Vec<u8>>,
    /// No access unit goes to the guest before a keyframe: at the start, after a drop.
    broken: bool,
    /// The frame being sent, and how much of it went.
    frame: Option<(Vec<u8>, usize)>,
    /// The frame id bit of the payload headers: toggles at each frame.
    fid: bool,
    frames: u64,
    /// Where the device clock starts, and the presentation time of the frame being sent.
    epoch: std::time::Instant,
    pts: u32,
    /// DIAGNOSTIC: bulk requests, their last length, cancels, payloads and frames sent.
    stats: [u64; 5],
}

impl Device {
    fn new(name: String, serial: String, sizes: Vec<FrameSize>) -> Self {
        Self {
            name,
            serial,
            sizes,
            ids64: false,
            configuration: 0,
            probed: (format_of(1), 0),
            committed: None,
            requests: VecDeque::new(),
            units: VecDeque::new(),
            broken: true,
            frame: None,
            fid: false,
            frames: 0,
            epoch: std::time::Instant::now(),
            pts: 0,
            stats: [0; 5],
        }
    }

    fn out(&self, kind: u32, id: u64, body: &[u8]) -> Vec<u8> {
        encode(kind, id, self.ids64, body)
    }

    /// The device is gone or was reset: no stream.
    fn stop(&mut self) {
        self.committed = None;
        self.frame = None;
        self.units.clear();
    }

    /// The device's description, after the hellos: endpoints, interfaces, then the device.
    fn describe(&self) -> Vec<Vec<u8>> {
        vec![
            self.out(packet::EP_INFO, 0, &ep_info()),
            self.out(packet::INTERFACE_INFO, 0, &interface_info()),
            self.out(packet::DEVICE_CONNECT, 0, &device_connect()),
        ]
    }

    /// A packet of the usb-guest: the packets to answer it with.
    fn packet(&mut self, packet: Packet) -> Result<Vec<Vec<u8>>> {
        let id = packet.id;
        let body = packet.body;
        let byte = |i: usize| body.get(i).copied().unwrap_or(0);
        // DIAGNOSTIC: every packet of the usb-guest but bulk requests.
        if packet.kind != packet::BULK_PACKET {
            info!(camera = self.name, kind = packet.kind, id, body = ?&body[..body.len().min(24)], "UVC usbredir packet");
        }
        Ok(match packet.kind {
            packet::HELLO => self.describe(),
            packet::RESET => {
                self.stop();
                Vec::new()
            }
            packet::SET_CONFIGURATION => {
                self.stop();
                let value = byte(0);
                let ok = value <= 1;
                if ok {
                    self.configuration = value;
                }
                let mut out = Vec::new();
                if ok {
                    out.push(self.out(packet::EP_INFO, 0, &ep_info()));
                    out.push(self.out(packet::INTERFACE_INFO, 0, &interface_info()));
                }
                let status = if ok { status::SUCCESS } else { status::STALL };
                out.push(self.out(
                    packet::CONFIGURATION_STATUS,
                    id,
                    &[status, self.configuration],
                ));
                out
            }
            packet::GET_CONFIGURATION => vec![self.out(
                packet::CONFIGURATION_STATUS,
                id,
                &[status::SUCCESS, self.configuration],
            )],
            packet::SET_ALT_SETTING => {
                let (interface, alt) = (byte(0), byte(1));
                if interface == 1 {
                    self.stop();
                }
                let ok = interface <= 1 && alt == 0;
                let mut out = Vec::new();
                if ok {
                    out.push(self.out(packet::EP_INFO, 0, &ep_info()));
                    out.push(self.out(packet::INTERFACE_INFO, 0, &interface_info()));
                }
                let status = if ok { status::SUCCESS } else { status::STALL };
                out.push(self.out(packet::ALT_SETTING_STATUS, id, &[status, interface, 0]));
                out
            }
            packet::GET_ALT_SETTING => {
                vec![self.out(
                    packet::ALT_SETTING_STATUS,
                    id,
                    &[status::SUCCESS, byte(0), 0],
                )]
            }
            packet::START_ISO_STREAM | packet::STOP_ISO_STREAM => {
                vec![self.out(packet::ISO_STREAM_STATUS, id, &[status::INVAL, byte(0)])]
            }
            packet::START_INTERRUPT_RECEIVING | packet::STOP_INTERRUPT_RECEIVING => vec![self.out(
                packet::INTERRUPT_RECEIVING_STATUS,
                id,
                &[status::INVAL, byte(0)],
            )],
            packet::ALLOC_BULK_STREAMS | packet::FREE_BULK_STREAMS => {
                let mut reply = body.get(..4).unwrap_or(&[0; 4]).to_vec();
                reply.extend_from_slice(&[0, 0, 0, 0, status::INVAL]);
                vec![self.out(packet::BULK_STREAMS_STATUS, id, &reply)]
            }
            packet::CANCEL_DATA_PACKET => match self.requests.iter().position(|r| r.id == id) {
                Some(at) => {
                    self.stats[2] += 1;
                    self.requests.remove(at);
                    vec![self.bulk_reply(id, status::CANCELLED, &[])]
                }
                None => Vec::new(),
            },
            packet::FILTER_REJECT => bail!("the usb-guest's filter rejected the camera"),
            packet::CONTROL_PACKET => vec![self.control(id, &body)],
            packet::BULK_PACKET => {
                if body.len() < 10 {
                    bail!("short usbredir bulk packet");
                }
                let length = usize::from(u16::from_le_bytes([body[2], body[3]]))
                    | usize::from(u16::from_le_bytes([body[8], body[9]])) << 16;
                if body[0] != VIDEO_ENDPOINT || self.configuration != 1 {
                    vec![self.bulk_reply_on(body[0], id, status::STALL, &[])]
                } else {
                    self.stats[0] += 1;
                    self.stats[1] = length as u64;
                    self.requests.push_back(Request { id, length });
                    self.serve()
                }
            }
            other => {
                debug!(kind = other, "usbredir packet ignored");
                Vec::new()
            }
        })
    }

    fn bulk_reply(&self, id: u64, status: u8, data: &[u8]) -> Vec<u8> {
        self.bulk_reply_on(VIDEO_ENDPOINT, id, status, data)
    }

    fn bulk_reply_on(&self, endpoint: u8, id: u64, status: u8, data: &[u8]) -> Vec<u8> {
        let length = data.len() as u32;
        let mut body = vec![endpoint, status];
        body.extend_from_slice(&(length as u16).to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&((length >> 16) as u16).to_le_bytes());
        body.extend_from_slice(data);
        self.out(packet::BULK_PACKET, id, &body)
    }

    /// A control transfer: its answer, the same header with a status and a length, and the
    /// data read for an IN transfer.
    fn control(&mut self, id: u64, body: &[u8]) -> Vec<u8> {
        if body.len() < 10 {
            let mut header = body.to_vec();
            header.resize(10, 0);
            header[3] = status::INVAL;
            return self.out(packet::CONTROL_PACKET, id, &header);
        }
        let (request, request_type) = (body[1], body[2]);
        let value = u16::from_le_bytes([body[4], body[5]]);
        let index = u16::from_le_bytes([body[6], body[7]]);
        let length = usize::from(u16::from_le_bytes([body[8], body[9]]));
        let data = &body[10..];
        let answer: Option<Vec<u8>> = if request_type & 0x80 != 0 {
            self.control_in(request_type, request, value, index)
                .map(|mut d| {
                    d.truncate(length);
                    d
                })
        } else {
            self.control_out(request_type, request, value, index, data)
                .then(Vec::new)
        };
        let mut header = body[..10].to_vec();
        match &answer {
            Some(read) => {
                header[3] = status::SUCCESS;
                let written = if request_type & 0x80 != 0 {
                    read.len()
                } else {
                    data.len()
                };
                header[8..10].copy_from_slice(&(written as u16).to_le_bytes());
            }
            None => {
                info!(
                    request_type,
                    request, value, index, "control transfer stalled"
                );
                header[3] = status::STALL;
                header[8..10].copy_from_slice(&0u16.to_le_bytes());
            }
        }
        if let Some(read) = answer {
            header.extend_from_slice(&read);
        }
        self.out(packet::CONTROL_PACKET, id, &header)
    }

    fn control_in(
        &mut self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
    ) -> Option<Vec<u8>> {
        let [selector, _] = value.to_be_bytes();
        let interface = index as u8;
        match (request_type, request) {
            // GET_STATUS of the device, an interface, an endpoint: nothing to report.
            (0x80..=0x82, 0) => Some(vec![0, 0]),
            // GET_DESCRIPTOR.
            (0x80, 6) => {
                let [kind, which] = value.to_be_bytes();
                match kind {
                    1 => Some(device_descriptor()),
                    2 => Some(configuration_descriptor(&self.sizes)),
                    3 => match which {
                        0 => Some(vec![4, 3, 0x09, 0x04]), // US English
                        STRING_MANUFACTURER => Some(string_descriptor("Ameleo")),
                        STRING_PRODUCT => Some(string_descriptor(&self.name)),
                        STRING_SERIAL => Some(string_descriptor(&self.serial)),
                        _ => None,
                    },
                    6 => Some(qualifier_descriptor()),
                    _ => None,
                }
            }
            // VideoStreaming: the probe and commit controls.
            (0xA1, _)
                if interface == 1
                    && (selector == request::VS_PROBE || selector == request::VS_COMMIT) =>
            {
                match request {
                    request::GET_CUR if selector == request::VS_COMMIT => {
                        Some(self.probe(self.committed.unwrap_or(self.probed)))
                    }
                    request::GET_CUR => Some(self.probe(self.probed)),
                    request::GET_MIN | request::GET_DEF => Some(self.probe((self.probed.0, 0))),
                    request::GET_MAX => Some(self.probe((self.probed.0, self.sizes.len() - 1))),
                    request::GET_RES => Some(vec![0; PROBE_LENGTH]),
                    request::GET_LEN => Some((PROBE_LENGTH as u16).to_le_bytes().to_vec()),
                    request::GET_INFO => Some(vec![0x03]),
                    _ => None,
                }
            }
            // VideoControl: the request error code control, the only one there is.
            (0xA1, _)
                if interface == 0
                    && index >> 8 == 0
                    && selector == request::VC_REQUEST_ERROR_CODE =>
            {
                match request {
                    request::GET_CUR => Some(vec![0]),
                    request::GET_INFO => Some(vec![0x01]),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn control_out(
        &mut self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &[u8],
    ) -> bool {
        let [selector, _] = value.to_be_bytes();
        match (request_type, request) {
            // CLEAR_FEATURE and SET_FEATURE: a halt cleared on the video endpoint ends the
            // stream (the guest's way to stop a bulk camera).
            (0x00..=0x02, 1 | 3) => {
                if request_type == 0x02 && request == 1 && index as u8 == VIDEO_ENDPOINT {
                    self.frame = None;
                }
                true
            }
            (0x21, request::SET_CUR)
                if index as u8 == 1
                    && (selector == request::VS_PROBE || selector == request::VS_COMMIT) =>
            {
                // bFormatIndex and bFrameIndex, 1-based; what is out of range takes the first.
                let format = format_of(data.get(2).copied().unwrap_or(1));
                let frame = usize::from(data.get(3).copied().unwrap_or(1));
                let size = if (1..=self.sizes.len()).contains(&frame) {
                    frame - 1
                } else {
                    0
                };
                if selector == request::VS_PROBE {
                    self.probed = (format, size);
                } else {
                    let size_of = self.sizes[size];
                    info!(
                        camera = self.name,
                        format = if format == FORMAT_H264 {
                            "H.264"
                        } else {
                            "YUY2"
                        },
                        width = size_of.width,
                        height = size_of.height,
                        interval = size_of.interval,
                        "UVC camera committed"
                    );
                    self.committed = Some((format, size));
                    self.frame = None;
                    self.units.clear();
                }
                true
            }
            _ => false,
        }
    }

    /// The streaming parameters for a format and frame size. An H.264 frame is never larger
    /// than an uncompressed one: the same bounds hold.
    fn probe(&self, (format, size): (u8, usize)) -> Vec<u8> {
        let frame = self.sizes[size];
        let mut p = Vec::with_capacity(PROBE_LENGTH);
        p.extend_from_slice(&1u16.to_le_bytes()); // bmHint: the frame interval is fixed
        p.extend_from_slice(&[format_index(format), size as u8 + 1]);
        p.extend_from_slice(&frame.interval.to_le_bytes());
        p.extend_from_slice(&[0; 10]); // key frame rate to delay: the device's own
        p.extend_from_slice(&frame.bytes().to_le_bytes());
        p.extend_from_slice(&(MAX_PAYLOAD as u32).to_le_bytes());
        p.extend_from_slice(&CLOCK_HZ.to_le_bytes());
        p.push(0x03); // FID and EOF are used
        if format == FORMAT_H264 {
            // H.264 payload version 1.5; real-time mode 0, 8-bit, CAVLC only and no
            // reordering, any number of reference frames, variable bit rate, one layer.
            p.extend_from_slice(&[5, 5, 5, 1, 8, 0x21, 0]);
            p.extend_from_slice(&1u16.to_le_bytes());
        } else {
            p.extend_from_slice(&[0; 9]);
        }
        p.extend_from_slice(&[0; 8]);
        p
    }

    /// The format and frame size streaming now, if one is.
    fn streaming(&self) -> Option<(u8, FrameSize)> {
        self.committed
            .map(|(format, size)| (format, self.sizes[size]))
    }

    /// The client's format the guest takes now: H.264 committed, and video asked for.
    fn wanted(&self) -> Option<u32> {
        match self.streaming() {
            Some((FORMAT_H264, size)) if !self.requests.is_empty() => Some(size.format),
            _ => None,
        }
    }

    /// An access unit of the client: to the guest, if it streams H.264. Also whether a
    /// keyframe is needed.
    fn unit(&mut self, unit: Vec<u8>) -> (Vec<Vec<u8>>, bool) {
        if !matches!(self.streaming(), Some((FORMAT_H264, _))) {
            return (Vec::new(), false);
        }
        if self.broken {
            if !super::cameras::keyframe(&unit) {
                return (Vec::new(), false);
            }
            self.broken = false;
        }
        if self.units.len() >= QUEUED_UNITS {
            warn!(
                camera = self.name,
                "the guest takes the camera's frames too slowly: dropped until a keyframe"
            );
            self.units.clear();
            self.broken = true;
            return (Vec::new(), true);
        }
        self.units.push_back(unit);
        (self.serve(), false)
    }

    /// Time for a new frame of the test pattern: started if the guest waits for one and the
    /// last one went.
    fn tick(&mut self) -> Vec<Vec<u8>> {
        let Some((FORMAT_YUY2, size)) = self.streaming() else {
            return Vec::new();
        };
        if self.frame.is_none() && !self.requests.is_empty() {
            self.frame = Some((test_pattern(size, self.frames), 0));
            self.frames += 1;
        }
        self.serve()
    }

    /// Answer the waiting requests with the frame being sent, a payload each.
    fn serve(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            if self.frame.is_none()
                && let Some(unit) = self.units.pop_front()
            {
                self.frame = Some((unit, 0));
            }
            let Some((frame, sent)) = &mut self.frame else {
                break;
            };
            let Some(request) = self.requests.pop_front() else {
                break;
            };
            let room = request.length.min(MAX_PAYLOAD).saturating_sub(HEADER);
            let part = room.min(frame.len() - *sent);
            let end = *sent + part == frame.len();
            // The device clock, and the 1 ms frame number of the bus (11 bits).
            let elapsed = self.epoch.elapsed();
            let clock = (elapsed.as_nanos() * u128::from(CLOCK_HZ) / 1_000_000_000) as u32;
            let sof = (elapsed.as_millis() & 0x7FF) as u16;
            if *sent == 0 {
                self.pts = clock;
            }
            let mut payload = Vec::with_capacity(HEADER + part);
            // Header: its length; end of header, source clock, presentation time, end of
            // frame, frame id; the presentation time; the source clock and frame number.
            payload.push(HEADER as u8);
            payload.push(0x80 | 0x08 | 0x04 | u8::from(end) << 1 | u8::from(self.fid));
            payload.extend_from_slice(&self.pts.to_le_bytes());
            payload.extend_from_slice(&clock.to_le_bytes());
            payload.extend_from_slice(&sof.to_le_bytes());
            payload.extend_from_slice(&frame[*sent..*sent + part]);
            *sent += part;
            let data = payload;
            if end {
                self.frame = None;
                self.fid = !self.fid;
            }
            self.stats[3] += 1;
            if end {
                self.stats[4] += 1;
            }
            out.push(self.bulk_reply(request.id, status::SUCCESS, &data));
        }
        out
    }
}

/// Eight colour bars in YUY2 (BT.601, limited range) that scroll by a few pixels a frame.
fn test_pattern(size: FrameSize, frame: u64) -> Vec<u8> {
    const BARS: [(u8, u8, u8); 8] = [
        (235, 128, 128), // white
        (210, 16, 146),  // yellow
        (170, 166, 16),  // cyan
        (145, 54, 34),   // green
        (106, 202, 222), // magenta
        (81, 90, 240),   // red
        (41, 240, 110),  // blue
        (16, 128, 128),  // black
    ];
    let width = usize::from(size.width);
    let height = usize::from(size.height);
    let shift = (frame as usize * 4) % width;
    let mut row = Vec::with_capacity(width * 2);
    for x in (0..width).step_by(2) {
        let (y, u, v) = BARS[((x + shift) % width) * 8 / width];
        row.extend_from_slice(&[y, u, y, v]);
    }
    let mut frame = Vec::with_capacity(row.len() * height);
    for _ in 0..height {
        frame.extend_from_slice(&row);
    }
    frame
}

/// How long the guest may ask for no H.264 before the client stops streaming: between a
/// request answered and the next, none waits.
const IDLE_STOP: Duration = Duration::from_secs(1);

/// Play the camera on a usb-redir slot's `stream` until the slot closes or the task is
/// aborted. `serial`: the camera's USB serial number, which lets the guest know it again. The
/// client's H.264 access units come in `units`; what the guest asks of the client goes out in
/// `calls`.
pub async fn run(
    stream: UnixStream,
    name: String,
    serial: String,
    sizes: Vec<FrameSize>,
    units: mpsc::Receiver<Vec<u8>>,
    calls: mpsc::UnboundedSender<Call>,
) {
    if sizes.is_empty() {
        return;
    }
    let device = Device::new(name.clone(), serial, sizes);
    let mut started = None;
    match play(stream, device, units, &calls, &mut started).await {
        Err(e) => warn!(camera = name, error = %format!("{e:#}"), "UVC camera ended"),
        Ok(()) => info!(camera = name, "UVC camera slot closed"),
    }
    if started.is_some() {
        let _ = calls.send(Call::Stop);
    }
}

async fn play(
    mut stream: UnixStream,
    mut device: Device,
    mut units: mpsc::Receiver<Vec<u8>>,
    calls: &mpsc::UnboundedSender<Call>,
    started: &mut Option<u32>,
) -> Result<()> {
    stream.write_all(&hello()).await?;
    let mut buffer = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut next_frame = Instant::now();
    // When the guest last asked for H.264.
    let mut last_wanted = Instant::now();
    let mut check = tokio::time::interval(Duration::from_millis(250));
    let mut ticks = 0u64;
    let mut logged = [0u64; 5];
    loop {
        let streaming = device.streaming();
        let pattern = matches!(streaming, Some((FORMAT_YUY2, _)));
        let wake = next_frame;
        let out = tokio::select! {
            read = stream.read(&mut chunk) => {
                let n = read?;
                if n == 0 {
                    return Ok(());
                }
                buffer.extend_from_slice(&chunk[..n]);
                let mut out = Vec::new();
                for packet in take_packets(&mut buffer, &mut device.ids64, OUR_CAPS)? {
                    out.extend(device.packet(packet)?);
                }
                out
            }
            Some(unit) = units.recv() => {
                let (out, keyframe) = device.unit(unit);
                if keyframe {
                    let _ = calls.send(Call::Keyframe);
                }
                out
            }
            () = tokio::time::sleep_until(wake), if pattern => {
                let interval = streaming.map_or(333_333, |(_, size)| size.interval);
                let interval = Duration::from_nanos(u64::from(interval) * 100);
                next_frame = (next_frame + interval).max(Instant::now());
                device.tick()
            }
            _ = check.tick() => {
                ticks += 1;
                if ticks.is_multiple_of(8) && device.stats != logged {
                    logged = device.stats;
                    let [requests, length, cancels, payloads, frames] = logged;
                    info!(camera = device.name, requests, length, cancels, payloads, frames,
                        waiting = device.requests.len(), queued = device.units.len(),
                        streaming = ?device.committed, "UVC camera stats");
                }
                Vec::new()
            }
        };
        for packet in out {
            stream.write_all(&packet).await?;
        }
        // The client streams the format the guest takes, from a keyframe; and stops a while
        // after the guest stopped asking.
        let wanted = device.wanted();
        if wanted.is_some() {
            last_wanted = Instant::now();
        }
        match (wanted, *started) {
            (Some(format), current) if current != Some(format) => {
                info!(
                    camera = device.name,
                    format, "UVC camera asks for the client's video"
                );
                device.broken = true;
                *started = Some(format);
                let _ = calls.send(Call::Start(format));
                let _ = calls.send(Call::Keyframe);
            }
            (None, Some(_)) if last_wanted.elapsed() >= IDLE_STOP => {
                info!(camera = device.name, "UVC camera no longer asks for video");
                *started = None;
                let _ = calls.send(Call::Stop);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sizes() -> Vec<FrameSize> {
        frame_sizes([
            FrameSize::new(0, 640, 480, 30, 1),
            FrameSize::new(1, 1280, 720, 30, 1),
            FrameSize::new(2, 1280, 720, 15, 1),
            FrameSize::new(3, 3840, 2160, 30, 1),
        ])
    }

    #[test]
    fn sizes_kept() {
        let sizes = sizes();
        assert_eq!(sizes.len(), 2);
        assert_eq!(sizes[0].interval, 333_333);
        assert_eq!((sizes[1].width, sizes[1].height), (1280, 720));
    }

    /// Every descriptor's length is its first byte, and they fill the configuration to its
    /// total length; the class headers' total lengths cover their descriptors.
    #[test]
    fn configuration_adds_up() {
        let d = configuration_descriptor(&sizes());
        assert_eq!(usize::from(u16::from_le_bytes([d[2], d[3]])), d.len());
        let mut at = 0;
        let mut kinds = Vec::new();
        while at < d.len() {
            let length = usize::from(d[at]);
            assert!(length >= 2 && at + length <= d.len());
            kinds.push((d[at + 1], d.get(at + 2).copied()));
            at += length;
        }
        assert_eq!(at, d.len());
        // Configuration, association, VC interface + header + terminal, unit, terminal, VS
        // interface + header + H.264 (format, 2 frames, color) [+ YUY2 (the same)], endpoint.
        let formats = u8::from(OFFER_H264) + u8::from(OFFER_PATTERN);
        assert_eq!(kinds.len(), 10 + 4 * usize::from(formats));
        let subtypes: Vec<u8> = kinds
            .iter()
            .filter(|(kind, _)| *kind == 0x24)
            .filter_map(|(_, subtype)| *subtype)
            .collect();
        let mut expected = vec![0x01, 0x02, 0x07, 0x03, 0x01];
        if OFFER_H264 {
            expected.extend_from_slice(&[0x13, 0x14, 0x14, 0x0D]);
        }
        if OFFER_PATTERN {
            expected.extend_from_slice(&[0x04, 0x05, 0x05, 0x0D]);
        }
        assert_eq!(subtypes, expected);
        // The VC header: UVC 1.5, its total length from it to the end of the terminals.
        let vc = 9 + 8 + 9;
        assert_eq!(u16::from_le_bytes([d[vc + 3], d[vc + 4]]), 0x0150);
        assert_eq!(u16::from_le_bytes([d[vc + 5], d[vc + 6]]), 13 + 18 + 13 + 9);
        // The VS input header's: from it to the endpoint.
        let vs = vc + 13 + 18 + 13 + 9 + 9;
        assert_eq!((d[vs + 2], d[vs + 3]), (0x01, formats));
        assert_eq!(
            usize::from(u16::from_le_bytes([d[vs + 4], d[vs + 5]])),
            d.len() - 7 - vs
        );
        // Both interfaces have the UVC 1.5 protocol.
        assert_eq!(
            (d[9 + 8 + 7], d[vs - 9 + 7]),
            (PC_PROTOCOL_15, PC_PROTOCOL_15)
        );
        // The H.264 format and frame descriptors have the sizes of the payload's tables.
        if OFFER_H264 {
            let h264 = vs + usize::from(d[vs]);
            assert_eq!((d[h264], d[h264 + 2]), (52, 0x13));
            assert_eq!((d[h264 + 52], d[h264 + 54]), (48, 0x14));
        }
    }

    #[test]
    fn packets_come_whole() {
        let mut ids64 = false;
        let mut hello_body = vec![0u8; 64];
        hello_body.extend_from_slice(&OUR_CAPS.to_le_bytes());
        let mut wire = encode(packet::HELLO, 0, false, &hello_body);
        wire.extend(encode(packet::GET_CONFIGURATION, 7, true, &[]));
        let mut buffer = wire[..20].to_vec();
        assert!(
            take_packets(&mut buffer, &mut ids64, OUR_CAPS)
                .unwrap()
                .is_empty()
        );
        buffer.extend_from_slice(&wire[20..]);
        let packets = take_packets(&mut buffer, &mut ids64, OUR_CAPS).unwrap();
        assert!(ids64);
        assert_eq!(packets.len(), 2);
        assert_eq!(
            packets[1],
            Packet {
                kind: packet::GET_CONFIGURATION,
                id: 7,
                body: vec![]
            }
        );
        assert!(buffer.is_empty());
    }

    fn control(
        device: &mut Device,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &[u8],
        length: u16,
    ) -> (u8, Vec<u8>) {
        let mut body = vec![0, request, request_type, 0];
        body.extend_from_slice(&value.to_le_bytes());
        body.extend_from_slice(&index.to_le_bytes());
        body.extend_from_slice(&length.to_le_bytes());
        body.extend_from_slice(data);
        let reply = device.control(1, &body);
        // 12-byte header (32-bit ids), then the control header.
        (reply[12 + 3], reply[12 + 10..].to_vec())
    }

    /// The guest probes a size, commits it, and reads a frame in payloads, the last one marked.
    #[test]
    fn a_frame_streams() {
        let mut device = Device::new("cam".into(), "1".into(), sizes());
        device.configuration = 1;
        let mut probe = vec![0u8; PROBE_LENGTH];
        probe[2] = format_index(FORMAT_YUY2);
        probe[3] = 2;
        assert_eq!(
            control(&mut device, 0x21, request::SET_CUR, 0x0100, 1, &probe, 34).0,
            status::SUCCESS
        );
        let (status, read) = control(&mut device, 0xA1, request::GET_CUR, 0x0100, 1, &[], 34);
        assert_eq!(status, status::SUCCESS);
        assert_eq!(read[3], 2);
        assert_eq!(
            u32::from_le_bytes(read[18..22].try_into().unwrap()),
            1280 * 720 * 2
        );
        control(&mut device, 0x21, request::SET_CUR, 0x0200, 1, &read, 34);
        assert_eq!(device.streaming().unwrap().1.width, 1280);

        let frame = 1280 * 720 * 2;
        let request = MAX_PAYLOAD;
        let mut got = 0;
        let mut last = 0;
        let mut payloads = 0;
        for id in 0..1000 {
            let mut body = vec![VIDEO_ENDPOINT, 0];
            body.extend_from_slice(&((request & 0xFFFF) as u16).to_le_bytes());
            body.extend_from_slice(&0u32.to_le_bytes());
            body.extend_from_slice(&((request >> 16) as u16).to_le_bytes());
            let mut out = device
                .packet(Packet {
                    kind: packet::BULK_PACKET,
                    id,
                    body,
                })
                .unwrap();
            if id == 0 {
                assert!(out.is_empty(), "no frame before the tick");
                out = device.tick();
            }
            for reply in out {
                let payload = &reply[12 + 10..];
                assert_eq!(payload[0], HEADER as u8);
                assert!(payload.len() <= MAX_PAYLOAD);
                got += payload.len() - HEADER;
                last = payload[1];
                payloads += 1;
            }
            if got == frame {
                break;
            }
        }
        assert_eq!(got, frame);
        assert_eq!(payloads, frame.div_ceil(request - HEADER));
        // End of header, source clock, presentation time, end of frame; first frame id.
        assert_eq!(last, 0x80 | 0x08 | 0x04 | 0x02);
    }

    fn bulk_request(id: u64, length: usize) -> Packet {
        let mut body = vec![VIDEO_ENDPOINT, 0];
        body.extend_from_slice(&((length & 0xFFFF) as u16).to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&((length >> 16) as u16).to_le_bytes());
        Packet {
            kind: packet::BULK_PACKET,
            id,
            body,
        }
    }

    /// The guest commits H.264: it asks for the client's format of the size, and gets its
    /// access units from a keyframe, one each, whole and marked.
    #[test]
    fn h264_relays_access_units() {
        if !OFFER_H264 {
            return;
        }
        let mut device = Device::new("cam".into(), "1".into(), sizes());
        device.configuration = 1;
        let mut commit = vec![0u8; PROBE_LENGTH];
        commit[2] = FORMAT_H264;
        commit[3] = 2;
        control(&mut device, 0x21, request::SET_CUR, 0x0200, 1, &commit, 34);
        assert_eq!(device.wanted(), None, "no video asked for yet");
        assert!(device.packet(bulk_request(1, 65_536)).unwrap().is_empty());
        assert_eq!(device.wanted(), Some(1), "the client's format of 1280x720");

        let slice = vec![0, 0, 1, 0x41, 9, 9];
        let idr = vec![0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3];
        assert_eq!(
            device.unit(slice.clone()),
            (Vec::new(), false),
            "before a keyframe"
        );
        let (out, _) = device.unit(idr.clone());
        assert_eq!(out.len(), 1);
        let payload = &out[0][12 + 10..];
        assert_eq!((payload[0], payload[1] & 0x03), (HEADER as u8, 0x02));
        assert_eq!(&payload[HEADER..], idr);
        let (out, _) = device.unit(slice.clone());
        assert!(out.is_empty(), "waits for a request");
        let out = device.packet(bulk_request(2, 65_536)).unwrap();
        // The next frame: the frame id toggled.
        let payload = &out[0][12 + 10..];
        assert_eq!(payload[1] & 0x03, 0x02 | 1);
        assert_eq!(&payload[HEADER..], slice);
    }

    #[test]
    fn a_waiting_request_is_cancelled() {
        let mut device = Device::new("cam".into(), "1".into(), sizes());
        device.configuration = 1;
        let mut body = vec![VIDEO_ENDPOINT, 0, 0, 2, 0, 0, 0, 0, 0, 0];
        body[2..4].copy_from_slice(&512u16.to_le_bytes());
        assert!(
            device
                .packet(Packet {
                    kind: packet::BULK_PACKET,
                    id: 9,
                    body
                })
                .unwrap()
                .is_empty()
        );
        let out = device
            .packet(Packet {
                kind: packet::CANCEL_DATA_PACKET,
                id: 9,
                body: vec![],
            })
            .unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0][12 + 1], status::CANCELLED);
        assert!(device.requests.is_empty());
    }
}
