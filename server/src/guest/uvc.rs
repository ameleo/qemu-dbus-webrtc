// SPDX-License-Identifier: MPL-2.0

//! A camera of the client, shown in the guest as a USB video class (UVC 1.5) camera, without
//! the guest agent: the server speaks usbredir on one of the VM's usb-redir slots as the
//! usb-host, the side that owns the device, and plays the device itself. The guest takes it
//! with its own UVC driver (usbvideo.sys, uvcvideo).
//!
//! The camera has two formats in the sizes the client announced. The first is H.264, in the
//! UVC 1.5 H.264 payload format: the client's own video, relayed as it comes, without
//! transcoding, for the few applications that take it. The second is uncompressed NV12: the
//! client's H.264 decoded on the host's GPU, what most applications take (Windows inserts no
//! H.264 decoder between a camera and them).
//!
//! The usbredir side follows the protocol description, version 0.7 (usbredir's
//! usb-redirection-protocol.md); the device side follows the USB 2.0 specification (chapter 9)
//! and the USB Device Class Definition for Video Devices, revision 1.5, with its uncompressed
//! and H.264 payload formats. One configuration: a VideoControl interface with a camera terminal, a
//! processing unit (the client's controls: [`controls`]), an encoding unit and a streaming
//! output terminal, and a VideoStreaming interface with one bulk IN endpoint. Each
//! bulk transfer is one payload: a 12-byte header, then part of a frame (an access unit for
//! H.264).

mod controls;

use controls::error;
pub use controls::{Control, Set as ControlSet};

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::usbredir::{
    ControlTransfer, MAX_PACKET, OUR_CAPS, Packet, bulk_header, common_answer, encode, hello,
    packet, short_control_answer, status, string_descriptor, take_packets,
};
use anyhow::{Result, bail};
use qdw_video::h264::params::Sps;
use qdw_video::h264::stream::{NalUnit, nal_type, nal_units};
use qdw_video_vaapi::H264Decoder;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// The vendor id QEMU gives its own USB devices (0x46f4, the CRC-16 of "QEMU", which usb.ids
/// lists as QEMU; not assigned by the USB-IF), with a product id far from QEMU's, which go
/// from 0x0001 (usb-storage) to 0x0005 (u2f-key) in QEMU 11.
pub const VENDOR_ID: u16 = 0x46f4;
pub const PRODUCT_ID: u16 = 0x0100;

/// The largest frame offered: 1920x1080.
const MAX_WIDTH: u32 = 1920;
const MAX_HEIGHT: u32 = 1080;

/// The shortest frame interval offered, in 100 ns units: 120 frames a second. An NV12 frame
/// rate's bit rate fits the descriptor's 32 bits up to about 172 frames a second at
/// 1920x1080.
const MIN_INTERVAL: u64 = 10_000_000 / 120;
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
    /// A size of the client's camera, if the camera can offer it: even both ways (NV12 has a
    /// chroma sample for two by two pixels), within 1920x1080, from 1 to 120 frames a second.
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
            || !height.is_multiple_of(2)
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
                .filter(|&i| u64::from(i) >= MIN_INTERVAL && i <= 10_000_000)?,
        })
    }

    /// Bytes in an NV12 frame: 12 bits per pixel.
    fn bytes(self) -> u32 {
        u32::from(self.width) * u32::from(self.height) * 3 / 2
    }
}

/// H.264 levels (table A-1): `level_idc`, MaxMBPS, MaxFS and MaxBR in 1000 bits/s, the
/// Baseline profiles' cpbBrVclFactor (A.3.1). Level 1b, which Baseline signals with a
/// constraint flag, is left out.
const H264_LEVELS: [(u8, u64, u64, u32); 16] = [
    (10, 1_485, 99, 64),
    (11, 3_000, 396, 192),
    (12, 6_000, 396, 384),
    (13, 11_880, 396, 768),
    (20, 11_880, 396, 2_000),
    (21, 19_800, 792, 4_000),
    (22, 20_250, 1_620, 4_000),
    (30, 40_500, 1_620, 10_000),
    (31, 108_000, 3_600, 14_000),
    (32, 216_000, 5_120, 20_000),
    (40, 245_760, 8_192, 20_000),
    (41, 245_760, 8_192, 50_000),
    (42, 522_240, 8_704, 50_000),
    (50, 589_824, 22_080, 135_000),
    (51, 983_040, 36_864, 240_000),
    (52, 2_073_600, 36_864, 240_000),
];

/// The lowest H.264 level for a frame size at its frame rate (A.3.1: the frame's macroblocks
/// within MaxFS, each side within Sqrt(MaxFS * 8), the macroblocks a second within MaxMBPS),
/// and the level's highest bit rate in bits a second. 1920x1080 at 120 frames a second, the
/// most [`FrameSize::new`] lets in, needs 5.1.
fn h264_level(size: FrameSize) -> (u8, u32) {
    let width = u64::from(size.width).div_ceil(16);
    let height = u64::from(size.height).div_ceil(16);
    let frame = width * height;
    // Rounded down: the interval itself is rounded down from the client's exact rate (30
    // frames a second: 333 333), and 720p at 30 would otherwise exceed 3.1 by a fraction.
    let per_second = frame * 10_000_000 / u64::from(size.interval);
    let &(level, _, _, max_bit_rate) = H264_LEVELS
        .iter()
        .find(|&&(_, max_mbps, max_fs, _)| {
            frame <= max_fs
                && width * width <= max_fs * 8
                && height * height <= max_fs * 8
                && per_second <= max_mbps
        })
        .unwrap_or(&H264_LEVELS[H264_LEVELS.len() - 1]);
    (level, max_bit_rate * 1000)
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

/// The client's controls the camera takes: those whose numbers fit.
pub fn controls(announced: &[qdw_protocol::v1::CameraControl]) -> Vec<Control> {
    announced
        .iter()
        .filter_map(|c| {
            Some(Control {
                set: u8::try_from(c.set).ok()?,
                property: u8::try_from(c.property).ok()?,
                capabilities: u8::try_from(c.capabilities).ok()?,
                min: c.min,
                max: c.max.max(c.min),
                step: c.step,
                default: c.default,
                mode: u8::try_from(c.mode).ok()?,
                value: c.value,
            })
        })
        .collect()
}

/// A control's value the client says, if its numbers fit.
pub fn control_value(value: &qdw_protocol::v1::CameraControlValue) -> Option<ControlSet> {
    Some(ControlSet {
        set: u8::try_from(value.set).ok()?,
        property: u8::try_from(value.property).ok()?,
        mode: u8::try_from(value.mode).ok()?,
        value: value.value,
    })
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

/// NV12's GUID ({3231564E-0000-0010-8000-00AA00389B71}), as the descriptor carries it
/// (Uncompressed Payload, table 2-1).
const NV12: [u8; 16] = [
    0x4E, 0x56, 0x31, 0x32, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// The formats' indexes in the descriptors (bFormatIndex). NV12 is offered only when the
/// host's GPU decodes H.264.
const FORMAT_H264: u8 = 1;
const FORMAT_NV12: u8 = 2;

/// The format of a descriptors' index: what is out of range, or NV12 not offered, takes the
/// last format offered.
fn format_of(index: u8, nv12: bool) -> u8 {
    if index == FORMAT_H264 || !nv12 {
        FORMAT_H264
    } else {
        FORMAT_NV12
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
fn configuration_descriptor(
    sizes: &[FrameSize],
    controls: &controls::Controls,
    nv12: bool,
) -> Vec<u8> {
    // VideoControl: header, camera input terminal (1), processing unit (4), encoding unit (3),
    // output terminal (2).
    let mut terminals = Vec::new();
    // Camera terminal (table 3-6), with the client's camera controls; its zoom's range as
    // the objective focal lengths, no ocular one.
    terminals.extend_from_slice(&[18, 0x24, 0x02, controls::CAMERA_TERMINAL]);
    terminals.extend_from_slice(&0x0201u16.to_le_bytes()); // ITT_CAMERA
    terminals.extend_from_slice(&[0, 0]);
    let (focal_min, focal_max) = controls.focal_lengths();
    terminals.extend_from_slice(&focal_min.to_le_bytes());
    terminals.extend_from_slice(&focal_max.to_le_bytes());
    terminals.extend_from_slice(&0u16.to_le_bytes());
    terminals.push(3);
    terminals.extend_from_slice(&controls.bitmap(controls::CAMERA_TERMINAL));
    // Processing unit (table 3-8), fed by the camera terminal, with the client's processing
    // controls: no digital multiplier, no string, no analog video standard.
    terminals.extend_from_slice(&[
        13,
        0x24,
        0x05,
        controls::PROCESSING_UNIT,
        controls::CAMERA_TERMINAL,
        0,
        0,
        3,
    ]);
    terminals.extend_from_slice(&controls.bitmap(controls::PROCESSING_UNIT));
    terminals.extend_from_slice(&[0, 0]);
    // Encoding unit (3), fed by the processing unit: no control.
    terminals.extend_from_slice(&[
        13,
        0x24,
        0x07,
        3,
        controls::PROCESSING_UNIT,
        0,
        3,
        0,
        0,
        0,
        0,
        0,
        0,
    ]);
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
    {
        formats.extend_from_slice(&[52, 0x24, 0x13, FORMAT_H264, sizes.len() as u8]);
        // Default frame 1, a frame to answer a command, one slice per frame, IDR frames with
        // SPS and PPS, no resolution scaling, reserved, variable bit rate.
        formats.extend_from_slice(&[1, 1, 0, 0x02, 0, 0, 0x01]);
        // Macroblocks a second, in thousands, for one stream; none for the other layouts.
        formats.extend_from_slice(&(peak_macroblocks.div_ceil(1000) as u16).to_le_bytes());
        formats.extend_from_slice(&[0; 38]);
        for (i, size) in sizes.iter().enumerate() {
            let (level, max_bit_rate) = h264_level(*size);
            // Up to 20 Mbit/s, what a client camera sends at most, within the level's.
            let bits_per_second = max_bit_rate.min(20_000_000);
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
    let count = 1 + u8::from(nv12);
    if nv12 {
        // Uncompressed NV12 (Uncompressed Payload, table 3-1): 12 bits per pixel, default
        // frame 1, no aspect ratio, not interlaced, no copy protection.
        formats.extend_from_slice(&[27, 0x24, 0x04, FORMAT_NV12, sizes.len() as u8]);
        formats.extend_from_slice(&NV12);
        formats.extend_from_slice(&[12, 1, 0, 0, 0, 0]);
        for (i, size) in sizes.iter().enumerate() {
            // At most 120 frames a second (`FrameSize::new`): within 32 bits.
            let bits_per_second = size.bytes() * 8 * (10_000_000 / size.interval);
            // Uncompressed Payload, table 3-2: no still image, a fixed frame rate.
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

/// A VideoControl entity a class request addresses: the interface itself (0), or a terminal
/// or unit of the descriptor (camera terminal 1, output terminal 2, encoding unit 3,
/// processing unit 4); another stalls as an invalid unit.
fn known_entity(entity: u8) -> Result<u8, u8> {
    if entity <= controls::PROCESSING_UNIT {
        Ok(entity)
    } else {
        Err(error::INVALID_UNIT)
    }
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

/// The most bulk requests of the usb-guest that wait for video: far more than a UVC driver
/// posts (Linux's five), so that only a guest that floods the endpoint meets a stall.
const MAX_REQUESTS: usize = 256;

/// A bulk IN request of the usb-guest, waiting for video: its id and how many bytes it takes.
#[derive(Debug)]
struct Request {
    id: u64,
    length: usize,
}

/// What comes from the client for the device.
#[derive(Debug)]
pub enum Change {
    /// A control's mode and value now.
    Control(ControlSet),
    /// The client came back (a new viewer of the same user), with its controls now: it streams
    /// again what the guest takes, from a keyframe.
    Back(Vec<Control>),
}

/// What the guest asks of the client's camera.
#[derive(Debug, PartialEq)]
pub enum Call {
    /// Stream in this format of the client's announcement.
    Start(u32),
    Stop,
    /// The guest needs a keyframe.
    Keyframe,
    /// Set a control.
    Control(ControlSet),
}

/// Access units waiting for the guest, at most: past that, it takes them more slowly than
/// they come, and they are dropped until a keyframe.
const QUEUED_UNITS: usize = 8;

/// The camera as the guest sees it.
struct Device {
    name: String,
    serial: String,
    sizes: Vec<FrameSize>,
    /// Whether NV12 is offered: the host's GPU decodes H.264.
    nv12: bool,
    controls: controls::Controls,
    /// Controls the guest set, for the client.
    sets: Vec<ControlSet>,
    ids64: bool,
    configuration: u8,
    /// The format and frame size (an index in `sizes`) last probed, and committed.
    probed: (u8, usize),
    committed: Option<(u8, usize)>,
    requests: VecDeque<Request>,
    /// Frames waiting for the guest: H.264 access units of the client, or the last NV12 frame
    /// decoded.
    units: VecDeque<Vec<u8>>,
    /// No access unit goes to the guest before a keyframe: at the start, after a drop, after
    /// a commit.
    broken: bool,
    /// A keyframe to ask the client for: the guest committed a stream, which starts at one.
    keyframe_wanted: bool,
    /// The request error code control (4.2.1.2): why the last class request stalled, 0 if
    /// it did not.
    request_error: u8,
    /// The frame being sent, and how much of it went into payloads.
    frame: Option<(Vec<u8>, usize)>,
    /// The payload being sent (header and data), and how much of it went: a payload is one
    /// bulk transfer, which can take several of the guest's requests.
    payload: Option<(Vec<u8>, usize)>,
    /// A payload shorter than the most ended exactly at the end of a request: the next
    /// request ends its transfer with a zero-length packet.
    close_payload: bool,
    /// The frame id bit of the payload headers: toggles at each frame.
    fid: bool,
    /// Where the device clock starts, and the presentation time of the frame being sent.
    epoch: std::time::Instant,
    pts: u32,
}

impl Device {
    fn new(
        name: String,
        serial: String,
        sizes: Vec<FrameSize>,
        controls: Vec<Control>,
        nv12: bool,
    ) -> Self {
        Self {
            name,
            serial,
            sizes,
            nv12,
            controls: controls::Controls::new(controls),
            sets: Vec::new(),
            ids64: false,
            configuration: 0,
            probed: (format_of(1, nv12), 0),
            committed: None,
            requests: VecDeque::new(),
            units: VecDeque::new(),
            broken: true,
            keyframe_wanted: false,
            request_error: 0,
            frame: None,
            payload: None,
            close_payload: false,
            fid: false,
            epoch: std::time::Instant::now(),
            pts: 0,
        }
    }

    fn out(&self, kind: u32, id: u64, body: &[u8]) -> Vec<u8> {
        encode(kind, id, self.ids64, body)
    }

    /// The device is gone or was reset: no stream.
    fn stop(&mut self) {
        self.committed = None;
        self.drop_frame();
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
        if let Some((kind, answer)) = common_answer(packet.kind, &packet.body, self.configuration) {
            return Ok(vec![self.out(kind, packet.id, &answer)]);
        }
        let id = packet.id;
        let body = packet.body;
        let byte = |i: usize| body.get(i).copied().unwrap_or(0);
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
            packet::CANCEL_DATA_PACKET => match self.requests.iter().position(|r| r.id == id) {
                Some(at) => {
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
                if body[0] != VIDEO_ENDPOINT
                    || self.configuration != 1
                    || self.requests.len() >= MAX_REQUESTS
                {
                    vec![self.bulk_reply_on(body[0], id, status::STALL, &[])]
                } else {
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
        let mut body = bulk_header(endpoint, status, data.len());
        body.extend_from_slice(data);
        self.out(packet::BULK_PACKET, id, &body)
    }

    /// A control transfer: its answer, the same header with a status and a length, and the
    /// data read for an IN transfer.
    fn control(&mut self, id: u64, body: &[u8]) -> Vec<u8> {
        let Some(transfer) = ControlTransfer::parse(body) else {
            return self.out(packet::CONTROL_PACKET, id, &short_control_answer(body));
        };
        let ControlTransfer {
            request_type,
            request,
            value,
            index,
            ..
        } = transfer;
        let answer: Result<Vec<u8>, u8> = if transfer.is_in() {
            self.control_in(request_type, request, value, index)
        } else {
            self.control_out(request_type, request, value, index, transfer.data)
                .map(|()| Vec::new())
        };
        // A class request sets the request error code control, success included.
        if request_type & 0x60 == 0x20 {
            self.request_error = *answer.as_ref().err().unwrap_or(&0);
        }
        if let Err(code) = answer {
            debug!(
                request_type,
                request, value, index, code, "control transfer stalled"
            );
        }
        self.out(packet::CONTROL_PACKET, id, &transfer.answer(answer.ok()))
    }

    fn control_in(
        &mut self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
    ) -> Result<Vec<u8>, u8> {
        let [selector, _] = value.to_be_bytes();
        let interface = index as u8;
        match (request_type, request) {
            // GET_STATUS of the device, an interface, an endpoint: nothing to report.
            (0x80..=0x82, 0) => Ok(vec![0, 0]),
            // GET_DESCRIPTOR.
            (0x80, 6) => {
                let [kind, which] = value.to_be_bytes();
                let descriptor = match kind {
                    1 => Some(device_descriptor()),
                    2 => Some(configuration_descriptor(
                        &self.sizes,
                        &self.controls,
                        self.nv12,
                    )),
                    3 => match which {
                        0 => Some(vec![4, 3, 0x09, 0x04]), // US English
                        STRING_MANUFACTURER => Some(string_descriptor("Ameleo")),
                        STRING_PRODUCT => Some(string_descriptor(&self.name)),
                        STRING_SERIAL => Some(string_descriptor(&self.serial)),
                        _ => None,
                    },
                    6 => Some(qualifier_descriptor()),
                    _ => None,
                };
                descriptor.ok_or(error::INVALID_REQUEST)
            }
            // VideoStreaming: the probe and commit controls.
            (0xA1, _)
                if interface == 1
                    && (selector == request::VS_PROBE || selector == request::VS_COMMIT) =>
            {
                match request {
                    request::GET_CUR if selector == request::VS_COMMIT => {
                        Ok(self.probe(self.committed.unwrap_or(self.probed)))
                    }
                    request::GET_CUR => Ok(self.probe(self.probed)),
                    request::GET_MIN | request::GET_DEF => Ok(self.probe((self.probed.0, 0))),
                    request::GET_MAX => Ok(self.probe((self.probed.0, self.sizes.len() - 1))),
                    request::GET_RES => Ok(vec![0; PROBE_LENGTH]),
                    request::GET_LEN => Ok((PROBE_LENGTH as u16).to_le_bytes().to_vec()),
                    request::GET_INFO => Ok(vec![0x03]),
                    _ => Err(error::INVALID_REQUEST),
                }
            }
            // VideoControl: the request error code control, the only one there is.
            (0xA1, _)
                if interface == 0
                    && index >> 8 == 0
                    && selector == request::VC_REQUEST_ERROR_CODE =>
            {
                match request {
                    // What the previous class request left; this one resets it on success.
                    request::GET_CUR => Ok(vec![self.request_error]),
                    request::GET_INFO => Ok(vec![0x01]),
                    _ => Err(error::INVALID_REQUEST),
                }
            }
            // The camera terminal's and processing unit's controls.
            (0xA1, _) if interface == 0 => {
                let [entity, _] = index.to_be_bytes();
                known_entity(entity)?;
                self.controls.get(entity, selector, request)
            }
            // A streaming control other than probe and commit.
            (0xA1, _) if interface == 1 => Err(error::INVALID_CONTROL),
            _ => Err(error::INVALID_REQUEST),
        }
    }

    fn control_out(
        &mut self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &[u8],
    ) -> Result<(), u8> {
        let [selector, _] = value.to_be_bytes();
        match (request_type, request) {
            // CLEAR_FEATURE and SET_FEATURE: a halt cleared on the video endpoint ends the
            // stream (the guest's way to stop a bulk camera).
            (0x00..=0x02, 1 | 3) => {
                if request_type == 0x02 && request == 1 && index as u8 == VIDEO_ENDPOINT {
                    self.drop_frame();
                }
                Ok(())
            }
            (0x21, request::SET_CUR) if index as u8 == 0 => {
                let [entity, _] = index.to_be_bytes();
                // The request error code control is read-only.
                if known_entity(entity)? == 0 {
                    return Err(error::INVALID_REQUEST);
                }
                self.sets.extend(self.controls.set(entity, selector, data)?);
                Ok(())
            }
            (0x21, request::SET_CUR)
                if index as u8 == 1
                    && (selector == request::VS_PROBE || selector == request::VS_COMMIT) =>
            {
                // bFormatIndex and bFrameIndex, 1-based. A format out of range takes the last one
                // offered (`format_of`), a frame size out of range the first.
                let format = format_of(data.get(2).copied().unwrap_or(1), self.nv12);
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
                            "NV12"
                        },
                        width = size_of.width,
                        height = size_of.height,
                        interval = size_of.interval,
                        "UVC camera committed"
                    );
                    self.committed = Some((format, size));
                    self.drop_frame();
                    self.units.clear();
                    // A new stream for the guest's decoder, or for ours after H.264: from an
                    // IDR picture, which the client sends only when asked.
                    self.broken = true;
                    self.keyframe_wanted = true;
                }
                Ok(())
            }
            (0x21, request::SET_CUR) if index as u8 == 1 => Err(error::INVALID_CONTROL),
            _ => Err(error::INVALID_REQUEST),
        }
    }

    /// The streaming parameters for a format and frame size. An H.264 frame is never larger
    /// than an uncompressed one: the same bounds hold.
    fn probe(&self, (format, size): (u8, usize)) -> Vec<u8> {
        let frame = self.sizes[size];
        let mut p = Vec::with_capacity(PROBE_LENGTH);
        p.extend_from_slice(&1u16.to_le_bytes()); // bmHint: the frame interval is fixed
        p.extend_from_slice(&[format, size as u8 + 1]);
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

    /// The client's format the guest takes now: a format committed, and video asked for.
    fn wanted(&self) -> Option<u32> {
        match self.streaming() {
            Some((_, size)) if !self.requests.is_empty() => Some(size.format),
            _ => None,
        }
    }

    /// Whether an access unit of the client goes on, to the guest or to the decoder: from a
    /// keyframe.
    fn admit(&mut self, unit: &[u8]) -> bool {
        if self.broken {
            if !keyframe(unit) {
                return false;
            }
            self.broken = false;
        }
        true
    }

    /// An access unit of the client: to the guest, if it streams H.264. Also whether a
    /// keyframe is needed.
    fn unit(&mut self, unit: Vec<u8>) -> (Vec<Vec<u8>>, bool) {
        if !matches!(self.streaming(), Some((FORMAT_H264, _))) || !self.admit(&unit) {
            return (Vec::new(), false);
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

    /// A frame decoded, in NV12 at the size of `size`: to the guest if it still streams NV12 in
    /// that size, in place of the one waiting (the guest takes the last).
    fn decoded(&mut self, size: (u16, u16), frame: Vec<u8>) -> Vec<Vec<u8>> {
        match self.streaming() {
            Some((FORMAT_NV12, now)) if (now.width, now.height) == size => {
                self.units.clear();
                self.units.push_back(frame);
                self.serve()
            }
            _ => Vec::new(),
        }
    }

    /// No frame is being sent anymore.
    fn drop_frame(&mut self) {
        self.frame = None;
        self.payload = None;
        self.close_payload = false;
    }

    /// The next payload of the frame being sent, if there is one: a header, then as much of
    /// the frame as fits in [`MAX_PAYLOAD`].
    fn next_payload(&mut self) -> Option<Vec<u8>> {
        if self.frame.is_none()
            && let Some(unit) = self.units.pop_front()
        {
            self.frame = Some((unit, 0));
        }
        let (frame, sent) = self.frame.as_mut()?;
        let part = (MAX_PAYLOAD - HEADER).min(frame.len() - *sent);
        let end = *sent + part == frame.len();
        // The device clock, and the 1 ms frame number of the bus (11 bits).
        let elapsed = self.epoch.elapsed();
        let clock = (elapsed.as_nanos() * u128::from(CLOCK_HZ) / 1_000_000_000) as u32;
        let sof = (elapsed.as_millis() & 0x7FF) as u16;
        if *sent == 0 {
            self.pts = clock;
        }
        let mut payload = Vec::with_capacity(HEADER + part);
        // Header: its length; end of header, source clock, presentation time, end of frame,
        // frame id; the presentation time; the source clock and frame number.
        payload.push(HEADER as u8);
        payload.push(0x80 | 0x08 | 0x04 | u8::from(end) << 1 | u8::from(self.fid));
        payload.extend_from_slice(&self.pts.to_le_bytes());
        payload.extend_from_slice(&clock.to_le_bytes());
        payload.extend_from_slice(&sof.to_le_bytes());
        payload.extend_from_slice(&frame[*sent..*sent + part]);
        *sent += part;
        if end {
            self.frame = None;
            self.fid = !self.fid;
        }
        Some(payload)
    }

    /// Answer the waiting requests with the payloads of the frame being sent.
    ///
    /// A payload is one bulk transfer (UVC 1.5, 2.4.3.2), which ends when it reaches the
    /// guest's request length or a short packet: a payload longer than a request goes on in
    /// the next ones, with no header of its own; one that is shorter than the most
    /// (dwMaxPayloadTransferSize, [`MAX_PAYLOAD`]) but fills a request exactly is closed by a
    /// zero-length packet, as Linux's driver reads a full request as more to come.
    fn serve(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(request) = self.requests.front() {
            let length = request.length;
            if self.close_payload {
                let request = self.requests.pop_front().unwrap();
                self.close_payload = false;
                out.push(self.bulk_reply(request.id, status::SUCCESS, &[]));
                continue;
            }
            if self.payload.is_none() {
                match self.next_payload() {
                    Some(payload) => self.payload = Some((payload, 0)),
                    None => break,
                }
            }
            let request = self.requests.pop_front().unwrap();
            let (payload, sent) = self.payload.as_mut().unwrap();
            let part = length.min(payload.len() - *sent);
            let data = payload[*sent..*sent + part].to_vec();
            *sent += part;
            if *sent == payload.len() {
                self.close_payload = part == length && payload.len() < MAX_PAYLOAD;
                self.payload = None;
            }
            out.push(self.bulk_reply(request.id, status::SUCCESS, &data));
        }
        out
    }
}

/// How long the guest may ask for no video before the client stops streaming: between a
/// request answered and the next, none waits.
const IDLE_STOP: Duration = Duration::from_secs(1);

/// Play the camera on a usb-redir slot's `stream` until the slot closes or the task is
/// aborted. `serial`: the camera's USB serial number, which lets the guest know it again. The
/// client's H.264 access units come in `units`, its controls' values in `changes`; what the
/// guest asks of the client goes out in `calls`.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    stream: UnixStream,
    name: String,
    serial: String,
    sizes: Vec<FrameSize>,
    controls: Vec<Control>,
    units: Units,
    changes: mpsc::UnboundedReceiver<Change>,
    calls: mpsc::UnboundedSender<Call>,
) {
    if sizes.is_empty() {
        return;
    }
    // NV12 only if the host's GPU decodes H.264: an application that took it would otherwise
    // wait for frames that never come.
    let decoder = match tokio::task::spawn_blocking(|| H264Decoder::open(None)).await {
        Ok(Ok(decoder)) => Some(decoder),
        Ok(Err(e)) => {
            warn!(camera = name, error = %e, "no GPU decodes H.264: the camera offers H.264 only");
            None
        }
        Err(_) => None,
    };
    let device = Device::new(name.clone(), serial, sizes, controls, decoder.is_some());
    let mut started = None;
    match play(
        stream,
        device,
        decoder,
        units,
        changes,
        &calls,
        &mut started,
    )
    .await
    {
        Err(e) => warn!(camera = name, error = %format!("{e:#}"), "UVC camera ended"),
        Ok(()) => info!(camera = name, "UVC camera slot closed"),
    }
    if started.is_some() {
        let _ = calls.send(Call::Stop);
    }
}

/// Access units of the client waiting for the camera, at most: past that, they are dropped.
const UNITS_QUEUED: usize = 32;

/// Where the client's access units go to a camera: one that does not fit is dropped, and the
/// camera told so with the next one.
pub struct UnitSender {
    sender: mpsc::Sender<Vec<u8>>,
    lost: Arc<AtomicBool>,
}

/// The client's access units for a camera, each with whether some were dropped before it.
pub struct Units {
    receiver: mpsc::Receiver<Vec<u8>>,
    lost: Arc<AtomicBool>,
}

/// The two ends of a camera's access units.
pub fn units() -> (UnitSender, Units) {
    let (sender, receiver) = mpsc::channel(UNITS_QUEUED);
    let lost = Arc::new(AtomicBool::new(false));
    (
        UnitSender {
            sender,
            lost: lost.clone(),
        },
        Units { receiver, lost },
    )
}

impl UnitSender {
    /// Give the camera `unit`; dropped if the camera is behind.
    pub fn send(&self, unit: &[u8]) {
        if let Err(mpsc::error::TrySendError::Full(_)) = self.sender.try_send(unit.to_vec()) {
            self.lost.store(true, Ordering::Release);
        }
    }
}

impl Units {
    /// The next access unit, and whether some before it were dropped: then the pictures that
    /// refer to them cannot decode.
    async fn recv(&mut self) -> Option<(Vec<u8>, bool)> {
        let unit = self.receiver.recv().await?;
        Some((unit, self.lost.swap(false, Ordering::AcqRel)))
    }
}

/// What the decoder sends back.
#[derive(Debug)]
enum Decoded {
    /// A picture, in NV12 at the size it was asked for.
    Frame((u16, u16), Vec<u8>),
    /// The stream broke: the decoder refuses pictures until a keyframe.
    Lost,
}

/// Access units waiting for the decoder, at most: past that, it decodes more slowly than they
/// come, and they are dropped until a keyframe.
const DECODER_QUEUE: usize = 8;
/// The largest side of a picture decoded: that of the largest frame size offered to a guest,
/// in either orientation. A camera may answer with other proportions, which `fit` scales.
const MAX_DECODED: u32 = MAX_WIDTH;
/// How often a keyframe is asked again while the camera waits for one: the request, or the
/// keyframe, may be lost.
const KEYFRAME_RETRY: Duration = Duration::from_secs(1);

/// Decode the client's access units, each with the size the guest takes, on the host's GPU,
/// until `units` closes. Run on a thread of its own: decoding blocks.
fn decode(
    name: &str,
    mut decoder: H264Decoder,
    mut units: mpsc::Receiver<(Vec<u8>, (u16, u16))>,
    out: mpsc::Sender<Decoded>,
) {
    // When the decoder last asked for a keyframe, while it waits for one.
    let mut lost: Option<std::time::Instant> = None;
    // A unit was not given to the decoder: those that follow refer to it, until a keyframe.
    let mut refused = false;
    while let Some((unit, size)) = units.blocking_recv() {
        let pictures = match oversized(&unit) {
            Some((width, height)) => {
                refused = true;
                Err(format!("pictures of {width}x{height}"))
            }
            None if refused && !keyframe(&unit) => Err("after refused pictures".into()),
            None => {
                refused = false;
                decoder.decode(&unit).map_err(|e| e.to_string())
            }
        };
        let sent = match pictures {
            Ok(frames) => {
                lost = None;
                frames.into_iter().all(|frame| {
                    out.blocking_send(Decoded::Frame(size, fit(frame, size)))
                        .is_ok()
                })
            }
            Err(e) => {
                if lost.is_none_or(|at| at.elapsed() >= KEYFRAME_RETRY) {
                    if lost.is_none() {
                        debug!(camera = name, error = %e, "the camera's H.264 does not decode");
                    }
                    lost = Some(std::time::Instant::now());
                    out.blocking_send(Decoded::Lost).is_ok()
                } else {
                    true
                }
            }
        };
        if !sent {
            return;
        }
    }
}

/// The size of the pictures that a parameter set of `unit` announces, if it is over
/// `MAX_DECODED`: the decoder takes the GPU's memory for up to 17 of them.
fn oversized(unit: &[u8]) -> Option<(u32, u32)> {
    nal_units(unit)
        .filter_map(|bytes| NalUnit::parse(bytes).ok())
        .filter(|unit| unit.nal_unit_type == nal_type::SPS)
        .filter_map(|unit| Sps::parse(&unit.rbsp()).ok())
        .map(|sps| sps.coded_size())
        .find(|&(width, height)| width.max(height) > MAX_DECODED)
}

/// Whether to ask again for a keyframe at `now`: every `KEYFRAME_RETRY` while the camera is
/// `broken`, from the first request, which goes when it breaks. `asked` is the last one.
fn ask_again(asked: &mut Option<Instant>, broken: bool, now: Instant) -> bool {
    if !broken {
        *asked = None;
        return false;
    }
    let last = *asked.get_or_insert(now);
    let due = now.saturating_duration_since(last) >= KEYFRAME_RETRY;
    if due {
        *asked = Some(now);
    }
    due
}

/// A decoded picture at the size the guest takes: the client's encoder may lower its size on
/// a slow link. Scaled to the nearest sample, which is enough for these moments.
fn fit(frame: qdw_video_vaapi::DecodedFrame, (width, height): (u16, u16)) -> Vec<u8> {
    let (width, height) = (usize::from(width), usize::from(height));
    let (from_width, from_height) = (frame.width as usize, frame.height as usize);
    if (from_width, from_height) == (width, height) {
        return frame.data;
    }
    let luma_bytes = width * height;
    if from_width < 2 || from_height < 2 || frame.data.len() < from_width * from_height * 3 / 2 {
        // Black.
        let mut black = vec![16; luma_bytes];
        black.resize(luma_bytes * 3 / 2, 128);
        return black;
    }
    let (luma, chroma) = frame.data.split_at(from_width * from_height);
    let mut out = Vec::with_capacity(luma_bytes * 3 / 2);
    for y in 0..height {
        let row = &luma[y * from_height / height * from_width..][..from_width];
        out.extend((0..width).map(|x| row[x * from_width / width]));
    }
    // The chroma plane: a U, V pair for two by two pixels.
    let (pairs, rows) = (width / 2, height / 2);
    let (from_pairs, from_rows) = (from_width / 2, from_height / 2);
    for y in 0..rows {
        let row = &chroma[y * from_rows / rows * from_pairs * 2..][..from_pairs * 2];
        for x in 0..pairs {
            let at = x * from_pairs / pairs * 2;
            out.extend_from_slice(&row[at..at + 2]);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn play(
    mut stream: UnixStream,
    mut device: Device,
    decoder: Option<H264Decoder>,
    mut units: Units,
    mut changes: mpsc::UnboundedReceiver<Change>,
    calls: &mpsc::UnboundedSender<Call>,
    started: &mut Option<u32>,
) -> Result<()> {
    // The decoder, for NV12, on a thread of its own: it ends when `to_decoder` goes, with
    // this function. The runtime's, which waits for it when the server stops: the process
    // would otherwise exit, and the GPU's driver free its global state, while the decoder
    // closes that driver.
    let (to_decoder, decoder_units) = mpsc::channel(DECODER_QUEUE);
    let (decoder_out, mut decoded) = mpsc::channel(2);
    if let Some(decoder) = decoder {
        let name = device.name.clone();
        tokio::task::spawn_blocking(move || decode(&name, decoder, decoder_units, decoder_out));
    }

    stream.write_all(&hello()).await?;
    let mut buffer = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    // When the guest last asked for video.
    let mut last_wanted = Instant::now();
    // When a keyframe was last asked for, while the camera waits for one.
    let mut asked = None;
    let mut check = tokio::time::interval(Duration::from_millis(250));
    loop {
        let out = tokio::select! {
            read = stream.read(&mut chunk) => {
                let n = read?;
                if n == 0 {
                    return Ok(());
                }
                buffer.extend_from_slice(&chunk[..n]);
                let mut out = Vec::new();
                for packet in take_packets(&mut buffer, &mut device.ids64, OUR_CAPS, MAX_PACKET)? {
                    out.extend(device.packet(packet)?);
                }
                out
            }
            Some((unit, lost)) = units.recv() => {
                // Units were dropped before this one: none goes on before a keyframe.
                if lost && !device.broken {
                    warn!(camera = device.name, "camera frames dropped: waiting for a keyframe");
                    device.broken = true;
                    let _ = calls.send(Call::Keyframe);
                }
                match device.streaming() {
                    Some((FORMAT_NV12, size)) => {
                        if device.admit(&unit) {
                            match to_decoder.try_send((unit, (size.width, size.height))) {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    warn!(camera = device.name,
                                        "the camera's H.264 decodes too slowly: dropped until a keyframe");
                                    device.broken = true;
                                    let _ = calls.send(Call::Keyframe);
                                }
                                // The decoder stopped (it panicked): rather than let the
                                // guest wait for frames, the camera goes.
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    bail!("the camera's decoder stopped");
                                }
                            }
                        }
                        Vec::new()
                    }
                    _ => {
                        let (out, keyframe) = device.unit(unit);
                        if keyframe {
                            let _ = calls.send(Call::Keyframe);
                        }
                        out
                    }
                }
            }
            Some(picture) = decoded.recv() => match picture {
                Decoded::Frame(size, frame) => device.decoded(size, frame),
                Decoded::Lost => {
                    let _ = calls.send(Call::Keyframe);
                    Vec::new()
                }
            },
            Some(change) = changes.recv() => {
                match change {
                    Change::Control(c) => {
                        device.controls.changed(c.set, c.property, c.mode, c.value);
                    }
                    Change::Back(controls) => {
                        for c in controls {
                            device.controls.changed(c.set, c.property, c.mode, c.value);
                        }
                        // Streamed again below if the guest still takes it.
                        *started = None;
                    }
                }
                Vec::new()
            }
            // To stop the client's video a while after the guest stopped asking.
            _ = check.tick() => Vec::new(),
        };
        for packet in out {
            stream.write_all(&packet).await?;
        }
        for set in device.sets.drain(..) {
            let _ = calls.send(Call::Control(set));
        }
        let again = ask_again(
            &mut asked,
            device.broken && started.is_some(),
            Instant::now(),
        );
        if std::mem::take(&mut device.keyframe_wanted) || again {
            let _ = calls.send(Call::Keyframe);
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

/// Whether an H.264 access unit (Annex B: each NAL unit after a 0x000001 start code) decodes
/// on its own: it has an IDR slice (nal_unit_type 5) before any other slice (1). A parameter
/// set alone is not enough: the pictures after it still need their references. The server
/// puts the SPS and PPS before each IDR (`peer.rs`).
fn keyframe(au: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < au.len() {
        if au[i..i + 3] == [0, 0, 1] {
            match au[i + 3] & 0x1f {
                5 => return true,
                1 => return false,
                _ => {}
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyframes_are_told_apart() {
        // SPS, PPS, IDR slice; with an access unit delimiter first, and 3-byte start codes.
        assert!(keyframe(&[
            0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3
        ]));
        assert!(keyframe(&[0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x65, 3]));
        // A non-IDR slice, even with an SPS-looking byte in its data.
        assert!(!keyframe(&[0, 0, 0, 1, 0x41, 0x67, 0, 0, 1, 0x67]));
        assert!(!keyframe(&[0, 0, 0, 1]));
        assert!(!keyframe(&[]));
        // Parameter sets without an IDR slice, alone or before a non-IDR slice.
        assert!(!keyframe(&[0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2]));
        assert!(!keyframe(&[
            0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x41, 3
        ]));
    }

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

    /// Up to 120 frames a second, whose NV12 bit rate the descriptor holds at 1920x1080.
    #[test]
    fn h264_levels_follow_table_a1() {
        let level = |width, height, fps| {
            let size = FrameSize::new(0, width, height, fps, 1).expect("a valid size");
            h264_level(size)
        };
        assert_eq!(level(320, 240, 30), (13, 768_000));
        assert_eq!(level(640, 480, 30), (30, 10_000_000));
        assert_eq!(level(1280, 720, 30), (31, 14_000_000));
        assert_eq!(level(1280, 720, 60), (32, 20_000_000));
        assert_eq!(level(1920, 1080, 30), (40, 20_000_000));
        assert_eq!(level(1920, 1080, 60), (42, 50_000_000));
        assert_eq!(level(1920, 1080, 120), (51, 240_000_000));
        // A wide frame passes on its side, not its area: 1920 is 120 macroblocks, beyond
        // Sqrt(1620 * 8) = 113 of level 3.
        assert_eq!(level(1920, 64, 30), (31, 14_000_000));
    }

    #[test]
    fn frame_rates_fit() {
        let at = |fps| FrameSize::new(0, 1920, 1080, fps, 1);
        let fastest = at(120).unwrap();
        let bits = u64::from(fastest.bytes()) * 8 * (10_000_000 / u64::from(fastest.interval));
        assert!(bits <= u64::from(u32::MAX));
        assert!(at(121).is_none());
        assert!(at(240).is_none());
        assert!(FrameSize::new(0, 1920, 1080, 1, 2).is_none());
    }

    /// Without a GPU that decodes H.264, the camera offers H.264 alone, and a probe of any
    /// other format takes it.
    #[test]
    fn without_a_decoder_h264_only() {
        let d = configuration_descriptor(&sizes(), &controls::Controls::new(Vec::new()), false);
        assert_eq!(usize::from(u16::from_le_bytes([d[2], d[3]])), d.len());
        let vs = 9 + 8 + 9 + 13 + 18 + 13 + 13 + 9 + 9;
        assert_eq!((d[vs + 2], d[vs + 3]), (0x01, 1), "one format");
        assert!(!d.windows(NV12.len()).any(|w| w == NV12));
        assert_eq!(format_of(FORMAT_NV12, false), FORMAT_H264);
        assert_eq!(format_of(FORMAT_NV12, true), FORMAT_NV12);
        assert_eq!(format_of(0, true), FORMAT_NV12);
        let device = Device::new("cam".into(), "1".into(), sizes(), Vec::new(), false);
        assert_eq!(device.probed.0, FORMAT_H264);
    }

    /// Every descriptor's length is its first byte, and they fill the configuration to its
    /// total length; the class headers' total lengths cover their descriptors.
    #[test]
    fn configuration_adds_up() {
        let d = configuration_descriptor(&sizes(), &controls::Controls::new(Vec::new()), true);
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
        // Configuration, association, VC interface + header + terminal, two units, terminal, VS
        // interface + header + H.264 (format, 2 frames, color) + NV12 (the same), endpoint.
        let formats = 2;
        assert_eq!(kinds.len(), 11 + 4 * usize::from(formats));
        let subtypes: Vec<u8> = kinds
            .iter()
            .filter(|(kind, _)| *kind == 0x24)
            .filter_map(|(_, subtype)| *subtype)
            .collect();
        assert_eq!(
            subtypes,
            [
                0x01, 0x02, 0x05, 0x07, 0x03, 0x01, 0x13, 0x14, 0x14, 0x0D, 0x04, 0x05, 0x05, 0x0D
            ]
        );
        // The VC header: UVC 1.5, its total length from it to the end of the terminals.
        let vc = 9 + 8 + 9;
        assert_eq!(u16::from_le_bytes([d[vc + 3], d[vc + 4]]), 0x0150);
        assert_eq!(
            u16::from_le_bytes([d[vc + 5], d[vc + 6]]),
            13 + 18 + 13 + 13 + 9
        );
        // The VS input header's: from it to the endpoint.
        let vs = vc + 13 + 18 + 13 + 13 + 9 + 9;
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
        let h264 = vs + usize::from(d[vs]);
        assert_eq!((d[h264], d[h264 + 2], d[h264 + 3]), (52, 0x13, FORMAT_H264));
        assert_eq!((d[h264 + 52], d[h264 + 54]), (48, 0x14));
        // NV12 after it, 12 bits per pixel, and its frames' size.
        let nv12 = h264 + 52 + 2 * 48 + 6;
        assert_eq!((d[nv12], d[nv12 + 2], d[nv12 + 3]), (27, 0x04, FORMAT_NV12));
        assert_eq!((&d[nv12 + 5..nv12 + 21], d[nv12 + 21]), (&NV12[..], 12));
        let frame = nv12 + 27;
        assert_eq!(
            u32::from_le_bytes(d[frame + 17..frame + 21].try_into().unwrap()),
            640 * 480 * 3 / 2
        );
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

    /// The request error code control tells why the last class request stalled, and goes
    /// back to 0 after one that did not (4.2.1.2).
    #[test]
    fn stalls_leave_their_error_code() {
        let brightness = Control {
            set: 2,
            property: 2,
            capabilities: controls::MANUAL,
            min: -64,
            max: 64,
            step: 1,
            default: 0,
            mode: controls::MANUAL,
            value: 0,
        };
        let mut device = Device::new("cam".into(), "1".into(), sizes(), vec![brightness], false);
        let error_code = |device: &mut Device| {
            let (status, read) = control(device, 0xA1, request::GET_CUR, 0x0200, 0x0000, &[], 1);
            assert_eq!(status, status::SUCCESS);
            read[0]
        };
        let (status, _) = control(
            &mut device,
            0x21,
            request::SET_CUR,
            0x0200,
            0x0400,
            &100i16.to_le_bytes(),
            2,
        );
        assert_eq!(status, status::STALL);
        assert_eq!(error_code(&mut device), error::OUT_OF_RANGE);
        // Reading it succeeded: no error now.
        assert_eq!(error_code(&mut device), 0);
        assert_eq!(
            control(&mut device, 0xA1, request::GET_CUR, 0x0200, 0x0900, &[], 2).0,
            status::STALL
        );
        assert_eq!(error_code(&mut device), error::INVALID_UNIT);
        assert_eq!(
            control(&mut device, 0xA1, request::GET_CUR, 0x0300, 0x0400, &[], 2).0,
            status::STALL
        );
        assert_eq!(error_code(&mut device), error::INVALID_CONTROL);
        assert_eq!(
            control(&mut device, 0x21, request::SET_CUR, 0x0200, 0x0000, &[0], 1).0,
            status::STALL
        );
        assert_eq!(error_code(&mut device), error::INVALID_REQUEST);
        let (status, _) = control(
            &mut device,
            0x21,
            request::SET_CUR,
            0x0200,
            0x0400,
            &(-5i16).to_le_bytes(),
            2,
        );
        assert_eq!(status, status::SUCCESS);
        assert_eq!(error_code(&mut device), 0);
    }

    /// The guest probes NV12 in a size, commits it, and reads a decoded frame in payloads, the
    /// last one marked.
    #[test]
    fn a_frame_streams() {
        let mut device = Device::new("cam".into(), "1".into(), sizes(), Vec::new(), true);
        device.configuration = 1;
        let mut probe = vec![0u8; PROBE_LENGTH];
        probe[2] = FORMAT_NV12;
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
            1280 * 720 * 3 / 2
        );
        control(&mut device, 0x21, request::SET_CUR, 0x0200, 1, &read, 34);
        assert_eq!(device.streaming().unwrap().1.width, 1280);

        let frame = 1280 * 720 * 3 / 2;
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
                assert!(out.is_empty(), "no frame before one is decoded");
                assert_eq!(device.wanted(), Some(1), "the client's format of 1280x720");
                assert!(
                    device
                        .decoded((640, 480), vec![0; 640 * 480 * 3 / 2])
                        .is_empty(),
                    "a frame of an older size"
                );
                out = device.decoded((1280, 720), vec![0; frame]);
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

    /// An access unit that does not fit is dropped, and the next unit the camera takes says
    /// so, once.
    #[tokio::test]
    async fn dropped_units_are_told() {
        let (sender, mut units) = units();
        for i in 0..=UNITS_QUEUED {
            sender.send(&[i as u8]);
        }
        for i in 0..UNITS_QUEUED {
            assert_eq!(units.recv().await, Some((vec![i as u8], i == 0)));
        }
        sender.send(&[7]);
        assert_eq!(units.recv().await, Some((vec![7], false)));
    }

    /// The guest commits H.264: it asks for the client's format of the size, and gets its
    /// access units from a keyframe, one each, whole and marked.
    #[test]
    fn h264_relays_access_units() {
        let mut device = Device::new("cam".into(), "1".into(), sizes(), Vec::new(), true);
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

        // Committed again (the application restarted): from an IDR picture, asked for.
        device.keyframe_wanted = false;
        control(&mut device, 0x21, request::SET_CUR, 0x0200, 1, &commit, 34);
        assert!(device.keyframe_wanted);
        assert!(device.packet(bulk_request(3, 65_536)).unwrap().is_empty());
        assert_eq!(device.unit(slice.clone()), (Vec::new(), false));
        assert_eq!(device.unit(idr.clone()).0.len(), 1);
    }

    /// A Constrained Baseline SPS of pictures of `width` by `height` macroblocks (7.3.2.1.1).
    fn sps(width: u32, height: u32) -> Vec<u8> {
        let mut bits = String::new();
        let mut ue = |v: u32| {
            let code = format!("{:b}", v + 1);
            bits += &"0".repeat(code.len() - 1);
            bits += &code;
        };
        // The set's id, log2_max_frame_num, the picture order count's type, a reference frame.
        for v in [0, 0, 2, 1] {
            ue(v);
        }
        // No gaps in frame_num: the flag's bit, 0, then the size.
        bits.push('0');
        for v in [width - 1, height - 1] {
            let code = format!("{:b}", v + 1);
            bits += &"0".repeat(code.len() - 1);
            bits += &code;
        }
        // Frames only, direct_8x8_inference, no crop, no VUI; the stop bit.
        bits += "11001";
        while !bits.len().is_multiple_of(8) {
            bits.push('0');
        }
        let mut unit = vec![0, 0, 0, 1, 0x67, 66, 0xC0, 51];
        unit.extend(
            bits.as_bytes()
                .chunks(8)
                .map(|b| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 2).unwrap()),
        );
        unit
    }

    /// Pictures with a side too large are told, wherever the parameter set is in the access
    /// unit; either orientation goes, and other proportions.
    #[test]
    fn oversized_pictures_are_refused() {
        for (width, height) in [(120, 68), (68, 120), (100, 75), (120, 120)] {
            let unit = sps(width, height);
            assert!(Sps::parse(&unit[5..]).is_ok());
            assert_eq!(oversized(&unit), None, "{width}x{height}");
        }
        let slice = [0, 0, 1, 0x65, 3];
        for (width, height) in [(121, 68), (68, 121), (512, 512)] {
            let unit = [&slice[..], &sps(width, height), &slice].concat();
            assert_eq!(oversized(&unit), Some((width * 16, height * 16)));
        }
        assert_eq!(oversized(&slice), None);
    }

    /// A keyframe is asked again every second while the camera waits for one.
    #[test]
    fn a_keyframe_is_asked_again() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut asked = None;
        assert!(!ask_again(&mut asked, false, at(0)));
        // It breaks: asked for then, by what broke it.
        assert!(!ask_again(&mut asked, true, at(5000)));
        assert!(!ask_again(&mut asked, true, at(5999)));
        assert!(ask_again(&mut asked, true, at(6000)));
        assert!(!ask_again(&mut asked, true, at(6500)));
        assert!(ask_again(&mut asked, true, at(7000)));
        // The keyframe came, then the next break starts over.
        assert!(!ask_again(&mut asked, false, at(7100)));
        assert!(!ask_again(&mut asked, true, at(9000)));
    }

    /// A picture of another size is scaled to the nearest sample, both planes.
    #[test]
    fn pictures_fit() {
        // 4x2: luma 0..8, one chroma row of two pairs.
        let mut data: Vec<u8> = (0..8).collect();
        data.extend_from_slice(&[100, 101, 102, 103]);
        let frame = qdw_video_vaapi::DecodedFrame {
            width: 4,
            height: 2,
            data,
        };
        assert_eq!(
            fit(frame, (2, 4)),
            [0, 2, 0, 2, 4, 6, 4, 6, 100, 101, 100, 101]
        );
    }

    /// Requests smaller than a payload, as Linux's driver makes them (16 KiB): a payload
    /// goes on in the next request without a header, and one that fills a request exactly
    /// is closed by a zero-length packet.
    #[test]
    fn payloads_span_requests() {
        let mut device = Device::new("cam".into(), "1".into(), sizes(), Vec::new(), true);
        device.configuration = 1;
        let mut commit = vec![0u8; PROBE_LENGTH];
        commit[2] = FORMAT_H264;
        commit[3] = 2;
        control(&mut device, 0x21, request::SET_CUR, 0x0200, 1, &commit, 34);
        let request = 16 * 1024;
        // A keyframe of a payload and a half: 32 KiB, then 16 KiB exactly.
        let mut unit = vec![0, 0, 1, 0x65];
        unit.resize(MAX_PAYLOAD - HEADER + request - HEADER, 7);
        assert!(device.unit(unit.clone()).0.is_empty());
        let mut replies = Vec::new();
        for id in 0..5 {
            replies.extend(device.packet(bulk_request(id, request)).unwrap());
        }
        let data: Vec<&[u8]> = replies.iter().map(|r| &r[12 + 10..]).collect();
        assert_eq!(
            data.iter().map(|d| d.len()).collect::<Vec<_>>(),
            [request, request, request, 0],
            "the first payload in two requests, the second in one, then its end"
        );
        // Headers at the start of each payload only; the second one ends the frame.
        assert_eq!((data[0][0], data[0][1] & 0x02), (HEADER as u8, 0));
        assert_eq!(&data[1][..4], &unit[request - HEADER..request - HEADER + 4]);
        assert_eq!((data[2][0], data[2][1] & 0x02), (HEADER as u8, 0x02));
        let mut got = data[0][HEADER..].to_vec();
        got.extend_from_slice(data[1]);
        got.extend_from_slice(&data[2][HEADER..]);
        assert_eq!(got, unit);
        assert_eq!(
            device.requests.len(),
            1,
            "the last request waits for a frame"
        );
    }

    /// Requests past [`MAX_REQUESTS`] are stalled, not kept.
    #[test]
    fn requests_are_bounded() {
        let mut device = Device::new("cam".into(), "1".into(), sizes(), Vec::new(), true);
        device.configuration = 1;
        for id in 0..MAX_REQUESTS as u64 {
            assert!(device.packet(bulk_request(id, 512)).unwrap().is_empty());
        }
        let out = device.packet(bulk_request(999, 512)).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0][12 + 1], status::STALL);
        assert_eq!(device.requests.len(), MAX_REQUESTS);
    }

    #[test]
    fn a_waiting_request_is_cancelled() {
        let mut device = Device::new("cam".into(), "1".into(), sizes(), Vec::new(), true);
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

    /// The answers to the packets every device handles alike, byte for byte: a change of the
    /// shared framing in usbredir shows here.
    #[test]
    fn common_packets_answer_byte_for_byte() {
        let mut device = Device::new("cam".into(), "1".into(), sizes(), Vec::new(), false);
        let control = |request_type: u8, request: u8, value: u16, length: u16, data: &[u8]| {
            let mut body = vec![0, request, request_type, 0];
            body.extend_from_slice(&value.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            body.extend_from_slice(&length.to_le_bytes());
            body.extend_from_slice(data);
            body
        };
        let packets = [
            (packet::GET_CONFIGURATION, vec![]),
            (packet::GET_ALT_SETTING, vec![1]),
            (packet::START_ISO_STREAM, vec![0x81, 0, 0]),
            (packet::STOP_INTERRUPT_RECEIVING, vec![0x82]),
            (packet::ALLOC_BULK_STREAMS, vec![1, 2, 3, 4, 5]),
            (packet::FREE_BULK_STREAMS, vec![]),
            (packet::CONTROL_PACKET, vec![0, 6]),
            // The device descriptor, cut to 8 bytes.
            (packet::CONTROL_PACKET, control(0x80, 6, 0x0100, 8, &[])),
            // The languages.
            (packet::CONTROL_PACKET, control(0x80, 6, 0x0300, 255, &[])),
            (packet::CONTROL_PACKET, control(0x80, 6, 0x7700, 64, &[])),
            (packet::CONTROL_PACKET, control(0x00, 1, 0, 3, &[1, 2, 3])),
            (packet::CONTROL_PACKET, control(0x40, 9, 0, 0, &[])),
            (packet::BULK_PACKET, vec![0x05, 0, 4, 0, 0, 0, 0, 0, 1, 0]),
        ];
        let mut answers = Vec::new();
        for (id, (kind, body)) in packets.into_iter().enumerate() {
            for answer in device
                .packet(Packet {
                    kind,
                    id: id as u64,
                    body,
                })
                .unwrap()
            {
                answers.push(
                    answer
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>(),
                );
            }
        }
        let expected = [
            "0800000002000000000000000000",
            "0b0000000300000001000000000100",
            "0e00000002000000020000000281",
            "1100000002000000030000000282",
            "140000000900000004000000010203040000000002",
            "140000000900000005000000000000000000000002",
            "640000000a0000000600000000060002000000000000",
            "6400000012000000070000000006800000010000080012010002ef020140",
            "640000000e000000080000000006800000030000040004030904",
            "640000000a0000000900000000068004007700000000",
            "640000000a0000000a00000000010000000000000300",
            "640000000a0000000b00000000094004000000000000",
            "650000000a0000000c00000005040000000000000000",
        ];
        assert_eq!(answers, expected);
    }
}
