// SPDX-License-Identifier: MPL-2.0

//! A tablet for the pointer, shown in the guest as a USB HID absolute mouse, without the guest
//! agent: the server speaks usbredir on one of the VM's usb-redir slots as the usb-host and
//! plays the device itself, as it does a camera ([`super::uvc`]). The guest takes it with its
//! own HID driver (hidusb.sys and mouhid.sys, usbhid).
//!
//! QEMU's own tablet places the pointer on one screen. This one's position covers the guest's
//! whole desktop: the session places it on each screen ([`crate::session::placement`]).
//!
//! The device side follows the USB 2.0 specification (chapter 9), the Device Class Definition
//! for HID, version 1.11, and the HID Usage Tables, version 1.7. A full-speed device, one
//! configuration, one HID interface (no boot subclass) with one interrupt IN endpoint and one
//! input report: five buttons, X and Y absolute from 0 to [`ABS_MAX`], a wheel and a horizontal
//! wheel (AC Pan), relative.
//!
//! Linux's joystick driver takes an absolute mouse for a joystick unless its buttons are exactly
//! left, right and middle (joydev's `joydev_dev_is_absolute_mouse`): with back and forward, a
//! Linux guest also gets a legacy joystick node (`/dev/input/js*`) for the tablet. udev still
//! classifies the tablet as a pointer, not a joystick; the guest can drop the node with a udev
//! rule on the tablet's ids.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{debug, info};

use super::usbredir::{
    OUR_CAPS, Packet, encode, hello, packet, status, string_descriptor, take_packets,
};

/// QEMU's vendor id (see [`super::uvc`]), with the product id after the camera's.
const VENDOR_ID: u16 = 0x46f4;
const PRODUCT_ID: u16 = 0x0101;

/// The largest absolute position, both ways: the report's X and Y go from 0 to it.
pub const ABS_MAX: u16 = 32767;

/// The buttons: the Button page's usages 1 to 5 (HUT 12), which Windows and Linux take as left,
/// right, middle, back and forward.
pub mod button {
    pub const LEFT: u8 = 1 << 0;
    pub const RIGHT: u8 = 1 << 1;
    pub const MIDDLE: u8 = 1 << 2;
    pub const BACK: u8 = 1 << 3;
    pub const FORWARD: u8 = 1 << 4;
}

/// The interface's interrupt IN endpoint.
const ENDPOINT: u8 = 0x81;
/// A report fits one packet: 7 bytes.
const ENDPOINT_MAX_PACKET: u16 = 8;
/// Polled every millisecond (a full-speed interrupt endpoint's bInterval is in milliseconds,
/// USB 2.0 9.6.6).
const INTERVAL: u8 = 1;
const CONTROL_MAX_PACKET: u8 = 64;

const STRING_MANUFACTURER: u8 = 1;
const STRING_PRODUCT: u8 = 2;

/// HID class descriptor types (HID 1.11, 7.1).
const HID_DESCRIPTOR: u8 = 0x21;
const REPORT_DESCRIPTOR: u8 = 0x22;

/// HID class requests (HID 1.11, 7.2).
mod request {
    pub const GET_REPORT: u8 = 0x01;
    pub const GET_IDLE: u8 = 0x02;
    pub const SET_IDLE: u8 = 0x0A;
}

/// The input report's type in a GET_REPORT's wValue (HID 1.11, 7.2.1).
const INPUT_REPORT: u8 = 1;

/// The report descriptor (HID 1.11, 6.2.2; usages from HUT 1.7): a mouse application
/// collection, holding a pointer physical collection.
#[rustfmt::skip]
const REPORT: [u8; 70] = [
    0x05, 0x01,        // Usage Page (Generic Desktop)
    0x09, 0x02,        // Usage (Mouse)
    0xA1, 0x01,        // Collection (Application)
    0x09, 0x01,        //   Usage (Pointer)
    0xA1, 0x00,        //   Collection (Physical)
    0x05, 0x09,        //     Usage Page (Button)
    0x19, 0x01,        //     Usage Minimum (1)
    0x29, 0x05,        //     Usage Maximum (5)
    0x15, 0x00,        //     Logical Minimum (0)
    0x25, 0x01,        //     Logical Maximum (1)
    0x95, 0x05,        //     Report Count (5)
    0x75, 0x01,        //     Report Size (1)
    0x81, 0x02,        //     Input (Data, Variable, Absolute)
    0x95, 0x01,        //     Report Count (1)
    0x75, 0x03,        //     Report Size (3)
    0x81, 0x01,        //     Input (Constant): padding to a byte
    0x05, 0x01,        //     Usage Page (Generic Desktop)
    0x09, 0x30,        //     Usage (X)
    0x09, 0x31,        //     Usage (Y)
    0x15, 0x00,        //     Logical Minimum (0)
    0x26, 0xFF, 0x7F,  //     Logical Maximum (32767)
    0x75, 0x10,        //     Report Size (16)
    0x95, 0x02,        //     Report Count (2)
    0x81, 0x02,        //     Input (Data, Variable, Absolute)
    0x09, 0x38,        //     Usage (Wheel)
    0x15, 0x81,        //     Logical Minimum (-127)
    0x25, 0x7F,        //     Logical Maximum (127)
    0x75, 0x08,        //     Report Size (8)
    0x95, 0x01,        //     Report Count (1)
    0x81, 0x06,        //     Input (Data, Variable, Relative)
    0x05, 0x0C,        //     Usage Page (Consumer)
    0x0A, 0x38, 0x02,  //     Usage (AC Pan)
    0x81, 0x06,        //     Input (Data, Variable, Relative): the same extent and size
    0xC0,              //   End Collection
    0xC0,              // End Collection
];

/// What the session does with the tablet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event {
    /// The pointer goes to this absolute position, each way from 0 to [`ABS_MAX`].
    Move { x: u16, y: u16 },
    /// These buttons are down now, the others up ([`button`]).
    Buttons(u8),
    /// Wheel notches: up and right positive.
    Wheel { vertical: i8, horizontal: i8 },
}

/// What the tablet holds now, and the wheel's notches of the next pointer report only.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct State {
    buttons: u8,
    x: u16,
    y: u16,
    wheel: i8,
    pan: i8,
}

impl State {
    /// The input report.
    fn report(&self) -> Vec<u8> {
        let mut out = vec![self.buttons & 0x1F];
        out.extend_from_slice(&self.x.to_le_bytes());
        out.extend_from_slice(&self.y.to_le_bytes());
        out.push(self.wheel as u8);
        out.push(self.pan as u8);
        out
    }

    /// What the tablet holds, the wheel at rest.
    fn held(&self) -> Self {
        Self {
            wheel: 0,
            pan: 0,
            ..*self
        }
    }
}

fn device_descriptor() -> Vec<u8> {
    let mut d = vec![18, 1];
    d.extend_from_slice(&0x0200u16.to_le_bytes()); // USB 2.0
    // The class is the interfaces'.
    d.extend_from_slice(&[0, 0, 0, CONTROL_MAX_PACKET]);
    d.extend_from_slice(&VENDOR_ID.to_le_bytes());
    d.extend_from_slice(&PRODUCT_ID.to_le_bytes());
    d.extend_from_slice(&0x0100u16.to_le_bytes());
    // No serial number: one tablet a VM, nothing to tell apart.
    d.extend_from_slice(&[STRING_MANUFACTURER, STRING_PRODUCT, 0, 1]);
    d
}

/// The HID descriptor (HID 1.11, 6.2.1): one report descriptor.
fn hid_descriptor() -> Vec<u8> {
    let mut d = vec![9, HID_DESCRIPTOR];
    d.extend_from_slice(&0x0111u16.to_le_bytes()); // HID 1.11
    d.extend_from_slice(&[0, 1, REPORT_DESCRIPTOR]); // not localized, one descriptor
    d.extend_from_slice(&(REPORT.len() as u16).to_le_bytes());
    d
}

/// The configuration, then the interface's descriptor, HID descriptor and endpoint (HID 1.11,
/// 7.1: the HID descriptor between the interface and its endpoints).
fn configuration_descriptor() -> Vec<u8> {
    // Interface 0, HID, no boot subclass.
    let mut rest = vec![9, 4, 0, 0, 1, 0x03, 0, 0, 0];
    rest.extend(hid_descriptor());
    rest.extend_from_slice(&[7, 5, ENDPOINT, 0x03]); // interrupt
    rest.extend_from_slice(&ENDPOINT_MAX_PACKET.to_le_bytes());
    rest.push(INTERVAL);
    let mut d = vec![9, 2];
    d.extend_from_slice(&((9 + rest.len()) as u16).to_le_bytes());
    // One interface, configuration 1, no string, bus powered (bit 7 is reserved, set), 100 mA.
    d.extend_from_slice(&[1, 1, 0, 0x80, 50]);
    d.extend(rest);
    d
}

/// Where each endpoint goes, for the usb-guest: OUT endpoints 0 to 15, then IN 0 to 15.
fn ep_info() -> Vec<u8> {
    let mut types = [255u8; 32];
    let mut intervals = [0u8; 32];
    let interfaces = [0u8; 32];
    let mut max_packet = [0u16; 32];
    for control in [0, 16] {
        types[control] = 0;
        max_packet[control] = u16::from(CONTROL_MAX_PACKET);
    }
    let at = 16 + usize::from(ENDPOINT & 0x0F);
    types[at] = 3;
    intervals[at] = INTERVAL;
    max_packet[at] = ENDPOINT_MAX_PACKET;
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
    let mut body = 1u32.to_le_bytes().to_vec();
    // Interface 0, HID.
    let numbers = [0u8; 32];
    let mut classes = [0u8; 32];
    classes[0] = 0x03;
    let subclasses = [0u8; 32];
    let protocols = [0u8; 32];
    for array in [numbers, classes, subclasses, protocols] {
        body.extend_from_slice(&array);
    }
    body
}

fn device_connect() -> Vec<u8> {
    // Full speed, the device descriptor's class.
    let mut body = vec![1, 0, 0, 0];
    body.extend_from_slice(&VENDOR_ID.to_le_bytes());
    body.extend_from_slice(&PRODUCT_ID.to_le_bytes());
    body.extend_from_slice(&0x0100u16.to_le_bytes());
    body
}

/// The tablet as the guest sees it.
struct Device {
    ids64: bool,
    configuration: u8,
    /// The guest receives the reports (it started interrupt receiving on the endpoint).
    receiving: bool,
    /// The idle rate (HID 1.11, 7.2.4), in 4 ms units: 0, a report only when it changes.
    idle: u8,
    state: State,
    /// The buttons each holder of the tablet holds down: the report has those of all, so that
    /// a viewer leaving releases its own only.
    held: HashMap<u64, u8>,
    /// The last report the guest got: one that changed while the guest did not take reports
    /// goes when it takes them again.
    last_sent: Vec<u8>,
    /// The id of the next report. Unsolicited, they count from 0 (usbredir, interrupt packet).
    next_id: u64,
}

impl Device {
    fn new() -> Self {
        Self {
            ids64: false,
            configuration: 0,
            receiving: false,
            idle: 0,
            state: State::default(),
            held: HashMap::new(),
            last_sent: State::default().report(),
            next_id: 0,
        }
    }

    fn out(&self, kind: u32, id: u64, body: &[u8]) -> Vec<u8> {
        encode(kind, id, self.ids64, body)
    }

    /// Whether the guest takes the reports now.
    fn ready(&self) -> bool {
        self.configuration == 1 && self.receiving
    }

    fn describe(&self) -> Vec<Vec<u8>> {
        vec![
            self.out(packet::EP_INFO, 0, &ep_info()),
            self.out(packet::INTERFACE_INFO, 0, &interface_info()),
            self.out(packet::DEVICE_CONNECT, 0, &device_connect()),
        ]
    }

    /// The device as plugged: unconfigured, no report going.
    fn reset(&mut self) {
        self.configuration = 0;
        self.receiving = false;
        self.idle = 0;
        // A guest that configures the device again has nothing of it yet.
        self.last_sent = State::default().report();
    }

    /// The report of `state`, for the guest.
    fn send(&mut self, state: State) -> Vec<u8> {
        let mut body = vec![ENDPOINT, status::SUCCESS];
        let data = state.report();
        body.extend_from_slice(&(data.len() as u16).to_le_bytes());
        body.extend_from_slice(&data);
        self.last_sent = data;
        let id = self.next_id;
        self.next_id += 1;
        self.out(packet::INTERRUPT_PACKET, id, &body)
    }

    /// An event of holder `holder`: the report to send, if the guest takes it and it changed.
    fn event(&mut self, holder: u64, event: Event) -> Option<Vec<u8>> {
        let before = self.state.held();
        let mut state = before;
        match event {
            Event::Move { x, y } => {
                state.x = x.min(ABS_MAX);
                state.y = y.min(ABS_MAX);
            }
            Event::Buttons(buttons) => {
                if buttons == 0 {
                    self.held.remove(&holder);
                } else {
                    self.held.insert(holder, buttons & 0x1F);
                }
                state.buttons = self.held.values().fold(0, |all, b| all | b);
            }
            Event::Wheel {
                vertical,
                horizontal,
            } => {
                // -128 is out of the logical extent.
                state.wheel = vertical.max(-127);
                state.pan = horizontal.max(-127);
            }
        }
        self.state = state;
        (self.ready() && state.report() != before.report()).then(|| self.send(state))
    }

    /// A packet of the usb-guest: the packets to answer it with.
    fn packet(&mut self, packet: Packet) -> Result<Vec<Vec<u8>>> {
        let id = packet.id;
        let body = packet.body;
        let byte = |i: usize| body.get(i).copied().unwrap_or(0);
        Ok(match packet.kind {
            packet::HELLO => self.describe(),
            packet::RESET => {
                self.reset();
                Vec::new()
            }
            packet::SET_CONFIGURATION => {
                let value = byte(0);
                let ok = value <= 1;
                if ok {
                    self.reset();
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
                let ok = interface == 0 && alt == 0;
                let mut out = Vec::new();
                if ok {
                    out.push(self.out(packet::EP_INFO, 0, &ep_info()));
                    out.push(self.out(packet::INTERFACE_INFO, 0, &interface_info()));
                }
                let status = if ok { status::SUCCESS } else { status::STALL };
                out.push(self.out(packet::ALT_SETTING_STATUS, id, &[status, interface, 0]));
                out
            }
            packet::GET_ALT_SETTING => vec![self.out(
                packet::ALT_SETTING_STATUS,
                id,
                &[status::SUCCESS, byte(0), 0],
            )],
            packet::START_ISO_STREAM | packet::STOP_ISO_STREAM => {
                vec![self.out(packet::ISO_STREAM_STATUS, id, &[status::INVAL, byte(0)])]
            }
            packet::START_INTERRUPT_RECEIVING => {
                let ours = byte(0) == ENDPOINT && self.configuration == 1;
                if ours {
                    self.receiving = true;
                }
                let status = if ours { status::SUCCESS } else { status::INVAL };
                let mut out =
                    vec![self.out(packet::INTERRUPT_RECEIVING_STATUS, id, &[status, byte(0)])];
                // What changed while it did not take reports (a button let go): the guest
                // holds the last one it got.
                let state = self.state.held();
                if ours && state.report() != self.last_sent {
                    out.push(self.send(state));
                }
                out
            }
            packet::STOP_INTERRUPT_RECEIVING => {
                let ours = byte(0) == ENDPOINT;
                if ours {
                    self.receiving = false;
                }
                let status = if ours { status::SUCCESS } else { status::INVAL };
                vec![self.out(packet::INTERRUPT_RECEIVING_STATUS, id, &[status, byte(0)])]
            }
            packet::ALLOC_BULK_STREAMS | packet::FREE_BULK_STREAMS => {
                let mut reply = body.get(..4).unwrap_or(&[0; 4]).to_vec();
                reply.extend_from_slice(&[0, 0, 0, 0, status::INVAL]);
                vec![self.out(packet::BULK_STREAMS_STATUS, id, &reply)]
            }
            // Control transfers are answered as they come: nothing waits to be cancelled.
            packet::CANCEL_DATA_PACKET => Vec::new(),
            packet::FILTER_REJECT => bail!("the usb-guest's filter rejected the tablet"),
            packet::CONTROL_PACKET => vec![self.control(id, &body)],
            // No bulk endpoint, no interrupt OUT endpoint.
            packet::BULK_PACKET => {
                let mut reply = vec![byte(0), status::STALL];
                reply.extend_from_slice(&[0; 8]);
                vec![self.out(packet::BULK_PACKET, id, &reply)]
            }
            packet::INTERRUPT_PACKET => vec![self.out(
                packet::INTERRUPT_PACKET,
                id,
                &[byte(0), status::STALL, 0, 0],
            )],
            other => {
                debug!(kind = other, "usbredir packet ignored");
                Vec::new()
            }
        })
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
        let answer = if request_type & 0x80 != 0 {
            self.control_in(request_type, request, value, index)
                .map(|mut d| {
                    d.truncate(length);
                    d
                })
        } else {
            self.control_out(request_type, request, value, index)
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
                debug!(
                    request_type,
                    request, value, index, "tablet control transfer stalled"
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

    /// An IN control request: what it reads, `None` to stall.
    fn control_in(&self, request_type: u8, request: u8, value: u16, index: u16) -> Option<Vec<u8>> {
        let [kind, which] = value.to_be_bytes();
        // A request to an interface addresses ours, interface 0.
        let ours = index == 0;
        match (request_type, request) {
            // GET_STATUS of the device, an interface, an endpoint: nothing to report.
            (0x80..=0x82, 0) => Some(vec![0, 0]),
            // GET_DESCRIPTOR of the device. A full-speed only device has no device qualifier
            // (USB 2.0, 9.6.2): that one stalls, as any other.
            (0x80, 6) => match kind {
                1 => Some(device_descriptor()),
                2 => Some(configuration_descriptor()),
                3 => match which {
                    0 => Some(vec![4, 3, 0x09, 0x04]), // US English
                    STRING_MANUFACTURER => Some(string_descriptor("Ameleo")),
                    STRING_PRODUCT => Some(string_descriptor("Ameleo tablet")),
                    _ => None,
                },
                _ => None,
            },
            // GET_DESCRIPTOR of an interface's HID class descriptors (HID 1.11, 7.1.1).
            (0x81, 6) if ours => match kind {
                HID_DESCRIPTOR => Some(hid_descriptor()),
                REPORT_DESCRIPTOR => Some(REPORT.to_vec()),
                _ => None,
            },
            // GET_REPORT of an input report (HID 1.11, 7.2.1): what the tablet holds.
            (0xA1, request::GET_REPORT) if ours && kind == INPUT_REPORT && which == 0 => {
                Some(self.state.held().report())
            }
            (0xA1, request::GET_IDLE) if ours && which == 0 => Some(vec![self.idle]),
            _ => None,
        }
    }

    /// An OUT control request: whether it was taken (false stalls).
    fn control_out(&mut self, request_type: u8, request: u8, value: u16, index: u16) -> bool {
        let [duration, report_id] = value.to_be_bytes();
        let ours = index == 0;
        match (request_type, request) {
            // CLEAR_FEATURE and SET_FEATURE of the device (remote wakeup) or an endpoint
            // (halt): a tablet neither wakes the host nor halts.
            (0x00 | 0x02, 1 | 3) => true,
            // SET_IDLE (HID 1.11, 7.2.4), for the one report.
            (0x21, request::SET_IDLE) if ours && report_id == 0 => {
                self.idle = duration;
                true
            }
            // No output or feature report, no boot protocol (SET_PROTOCOL is for boot
            // devices, HID 1.11 7.2.6).
            _ => false,
        }
    }

    /// When an idle rate repeats the report sent at `last`.
    fn repeat(&self, last: Instant) -> Option<Instant> {
        (self.ready() && self.idle > 0)
            .then(|| last + Duration::from_millis(4 * u64::from(self.idle)))
    }
}

/// The tablet for the session: its events go to the guest while it takes them.
#[derive(Clone)]
pub struct Tablet {
    events: mpsc::UnboundedSender<(u64, Event)>,
    ready: watch::Receiver<bool>,
    /// Whose events these are: each holder's buttons are its own.
    holder: u64,
}

impl Tablet {
    /// Whether the guest takes the tablet's reports now: its driver configured the device and
    /// polls it.
    pub fn ready(&self) -> bool {
        // A tablet whose task ended keeps the last value.
        *self.ready.borrow() && self.alive()
    }

    /// Whether its task still plays it: the slot is open.
    pub fn alive(&self) -> bool {
        !self.events.is_closed()
    }

    pub fn send(&self, event: Event) {
        let _ = self.events.send((self.holder, event));
    }

    /// The tablet for holder `holder`: its buttons, apart from the others'.
    pub fn for_holder(&self, holder: u64) -> Self {
        Self {
            holder,
            ..self.clone()
        }
    }
}

/// A tablet for a usb-redir slot's stream, and the task that plays it until the slot closes or
/// every [`Tablet`] is dropped.
pub fn start(stream: UnixStream) -> (Tablet, impl std::future::Future<Output = ()>) {
    let (events_tx, events) = mpsc::unbounded_channel();
    let (ready_tx, ready) = watch::channel(false);
    let task = async move {
        match play(stream, events, ready_tx).await {
            Err(e) => info!(error = %format!("{e:#}"), "tablet ended"),
            Ok(()) => info!("tablet unplugged"),
        }
    };
    (
        Tablet {
            events: events_tx,
            ready,
            holder: 0,
        },
        task,
    )
}

/// The events, a move followed by another move left out: what the guest takes of them is where
/// the pointer is at each button and wheel event, and at the end.
fn coalesce(events: Vec<(u64, Event)>) -> Vec<(u64, Event)> {
    let mut out: Vec<(u64, Event)> = Vec::with_capacity(events.len());
    for event in events {
        if let (Some((_, Event::Move { .. })), (_, Event::Move { .. })) = (out.last(), event) {
            out.pop();
        }
        out.push(event);
    }
    out
}

async fn play(
    mut stream: UnixStream,
    mut events: mpsc::UnboundedReceiver<(u64, Event)>,
    ready: watch::Sender<bool>,
) -> Result<()> {
    let mut device = Device::new();
    stream.write_all(&hello()).await?;
    let mut buffer = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    // When the last report went: an idle rate repeats it after its duration.
    let mut last_report = Instant::now();
    loop {
        let repeat = device.repeat(last_report);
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
            event = events.recv() => {
                let Some(event) = event else {
                    return Ok(());
                };
                // With those that came while QEMU did not read (the VM paused or asleep): of
                // moves in a row, the last only, so that the guest does not replay them.
                let mut pending = vec![event];
                while let Ok(event) = events.try_recv() {
                    pending.push(event);
                }
                let reports: Vec<Vec<u8>> = coalesce(pending)
                    .into_iter()
                    .filter_map(|(holder, event)| device.event(holder, event))
                    .collect();
                if !reports.is_empty() {
                    last_report = Instant::now();
                }
                reports
            }
            () = async { tokio::time::sleep_until(repeat.unwrap()).await }, if repeat.is_some() => {
                last_report = Instant::now();
                let state = device.state.held();
                vec![device.send(state)]
            }
        };
        if ready.send_if_modified(|r| std::mem::replace(r, device.ready()) != device.ready()) {
            info!(ready = device.ready(), "tablet");
        }
        for packet in out {
            stream.write_all(&packet).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(
        device: &mut Device,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        length: u16,
    ) -> (u8, Vec<u8>) {
        let mut body = vec![0, request, request_type, 0];
        body.extend_from_slice(&value.to_le_bytes());
        body.extend_from_slice(&index.to_le_bytes());
        body.extend_from_slice(&length.to_le_bytes());
        let reply = device.control(1, &body);
        // 12-byte header (32-bit ids), then the control header.
        (reply[12 + 3], reply[12 + 10..].to_vec())
    }

    /// The report descriptor's items add up to the report sent: 5 buttons and 3 bits of
    /// padding, X and Y of 16 bits, the wheel and the pan of 8.
    #[test]
    fn report_matches_its_descriptor() {
        let state = State {
            buttons: button::LEFT | button::FORWARD,
            x: 0x1234,
            y: ABS_MAX,
            wheel: -1,
            pan: 2,
        };
        assert_eq!(state.report().len(), (5 + 3 + 2 * 16 + 8 + 8) / 8);
        assert_eq!(state.report(), [0x11, 0x34, 0x12, 0xFF, 0x7F, 0xFF, 0x02]);
        let hid = hid_descriptor();
        assert_eq!(
            usize::from(u16::from_le_bytes([hid[7], hid[8]])),
            REPORT.len()
        );
    }

    /// The configuration's total length is what it holds, the HID descriptor before the
    /// endpoint.
    #[test]
    fn configuration_adds_up() {
        let d = configuration_descriptor();
        assert_eq!(usize::from(u16::from_le_bytes([d[2], d[3]])), d.len());
        assert_eq!(d.len(), 9 + 9 + 9 + 7);
        assert_eq!(d[4], 1);
        assert_eq!(d[9 + 9 + 1], HID_DESCRIPTOR);
        assert_eq!(d[9 + 9 + 9 + 2], ENDPOINT);
    }

    fn start(device: &mut Device, endpoint: u8) -> u8 {
        device
            .packet(Packet {
                kind: packet::START_INTERRUPT_RECEIVING,
                id: 3,
                body: vec![endpoint],
            })
            .unwrap()[0][12]
    }

    fn configure(device: &mut Device) {
        device
            .packet(Packet {
                kind: packet::SET_CONFIGURATION,
                id: 2,
                body: vec![1],
            })
            .unwrap();
    }

    /// Reports go only once the guest configured the device and polls it, and only when they
    /// changed; the wheel moves once: the next report has it at rest.
    #[test]
    fn reports_go_once_polled() {
        let mut device = Device::new();
        assert!(device.event(0, Event::Move { x: 10, y: 20 }).is_none());
        // Not configured yet: refused.
        assert_eq!(start(&mut device, ENDPOINT), status::INVAL);
        configure(&mut device);
        // Not our endpoint.
        assert_eq!(start(&mut device, 0x82), status::INVAL);
        // The move made before goes once the guest takes reports: report 0.
        let started = device
            .packet(Packet {
                kind: packet::START_INTERRUPT_RECEIVING,
                id: 3,
                body: vec![ENDPOINT],
            })
            .unwrap();
        assert_eq!(started.len(), 2);
        assert_eq!(&started[1][16..], &[0, 10, 0, 20, 0, 0, 0]);
        assert!(device.ready());
        let report = device
            .event(
                0,
                Event::Wheel {
                    vertical: -128,
                    horizontal: 0,
                },
            )
            .unwrap();
        // Header, interrupt header, then the report: the position kept, the wheel within its
        // extent.
        assert_eq!(&report[12..16], &[ENDPOINT, status::SUCCESS, 7, 0]);
        assert_eq!(&report[16..], &[0, 10, 0, 20, 0, 0x81, 0]);
        let report = device.event(0, Event::Buttons(button::RIGHT)).unwrap();
        assert_eq!(&report[16..], &[button::RIGHT, 10, 0, 20, 0, 0, 0]);
        // The reports count from 0.
        assert_eq!(u32::from_le_bytes(report[8..12].try_into().unwrap()), 2);
        // Back and forward in the same report; nothing new, nothing sent.
        let report = device
            .event(0, Event::Buttons(button::BACK | button::FORWARD))
            .unwrap();
        assert_eq!(&report[16..], &[0x18, 10, 0, 20, 0, 0, 0]);
        assert!(
            device
                .event(0, Event::Buttons(button::BACK | button::FORWARD))
                .is_none()
        );
    }

    /// The HID requests: the descriptors, the input report, the idle rate; another interface,
    /// the boot protocol and output reports stall.
    #[test]
    fn hid_requests() {
        let mut device = Device::new();
        let (status, data) = control(
            &mut device,
            0x81,
            6,
            u16::from(REPORT_DESCRIPTOR) << 8,
            0,
            255,
        );
        assert_eq!(
            (status, data.as_slice()),
            (status::SUCCESS, REPORT.as_slice())
        );
        let (status, data) = control(&mut device, 0x81, 6, u16::from(HID_DESCRIPTOR) << 8, 0, 9);
        assert_eq!((status, data), (status::SUCCESS, hid_descriptor()));
        assert_eq!(
            control(
                &mut device,
                0x81,
                6,
                u16::from(REPORT_DESCRIPTOR) << 8,
                1,
                255
            )
            .0,
            status::STALL
        );
        // SET_IDLE of 500 ms, then GET_IDLE.
        assert_eq!(
            control(&mut device, 0x21, request::SET_IDLE, 125 << 8, 0, 0).0,
            status::SUCCESS
        );
        assert_eq!(
            control(&mut device, 0xA1, request::GET_IDLE, 0, 0, 1),
            (status::SUCCESS, vec![125])
        );
        let (status, data) = control(
            &mut device,
            0xA1,
            request::GET_REPORT,
            u16::from(INPUT_REPORT) << 8,
            0,
            7,
        );
        assert_eq!((status, data.len()), (status::SUCCESS, 7));
        // SET_PROTOCOL, SET_REPORT, the device qualifier.
        assert_eq!(control(&mut device, 0x21, 0x0B, 1, 0, 0).0, status::STALL);
        assert_eq!(
            control(&mut device, 0x21, 0x09, 0x0200, 0, 0).0,
            status::STALL
        );
        assert_eq!(
            control(&mut device, 0x80, 6, 0x0600, 0, 10).0,
            status::STALL
        );
    }

    /// Moves in a row keep the last only; buttons and the wheel stay, in order, each where the
    /// pointer was then.
    #[test]
    fn moves_in_a_row_coalesce() {
        let at = |x| (0, Event::Move { x, y: 0 });
        let buttons = |b| (0, Event::Buttons(b));
        let wheel = (
            0,
            Event::Wheel {
                vertical: 1,
                horizontal: 0,
            },
        );
        let events = vec![
            at(1),
            at(2),
            buttons(button::LEFT),
            at(3),
            at(4),
            at(5),
            buttons(0),
            wheel,
            at(6),
        ];
        assert_eq!(
            coalesce(events),
            vec![
                at(2),
                buttons(button::LEFT),
                at(5),
                buttons(0),
                wheel,
                at(6),
            ]
        );
    }

    /// A button let go while the guest takes no reports goes once it takes them again.
    #[test]
    fn a_change_while_not_polled_goes_on_start() {
        let mut device = Device::new();
        configure(&mut device);
        start(&mut device, ENDPOINT);
        device.event(0, Event::Buttons(button::LEFT)).unwrap();
        device
            .packet(Packet {
                kind: packet::STOP_INTERRUPT_RECEIVING,
                id: 4,
                body: vec![ENDPOINT],
            })
            .unwrap();
        assert!(device.event(0, Event::Buttons(0)).is_none());
        let started = device
            .packet(Packet {
                kind: packet::START_INTERRUPT_RECEIVING,
                id: 5,
                body: vec![ENDPOINT],
            })
            .unwrap();
        assert_eq!(started.len(), 2);
        assert_eq!(started[1][16], 0);
        // Nothing changed since: nothing more.
        device
            .packet(Packet {
                kind: packet::STOP_INTERRUPT_RECEIVING,
                id: 6,
                body: vec![ENDPOINT],
            })
            .unwrap();
        assert_eq!(start_all(&mut device).len(), 1);
    }

    fn start_all(device: &mut Device) -> Vec<Vec<u8>> {
        device
            .packet(Packet {
                kind: packet::START_INTERRUPT_RECEIVING,
                id: 7,
                body: vec![ENDPOINT],
            })
            .unwrap()
    }

    /// Each holder's buttons are its own: one letting go keeps the other's down.
    #[test]
    fn holders_keep_their_own_buttons() {
        let mut device = Device::new();
        configure(&mut device);
        start(&mut device, ENDPOINT);
        device.event(1, Event::Buttons(button::LEFT)).unwrap();
        let report = device.event(2, Event::Buttons(button::RIGHT)).unwrap();
        assert_eq!(report[16], button::LEFT | button::RIGHT);
        let report = device.event(1, Event::Buttons(0)).unwrap();
        assert_eq!(report[16], button::RIGHT);
    }

    /// An idle rate repeats the report; none without one.
    #[test]
    fn idle_rates_repeat() {
        let mut device = Device::new();
        configure(&mut device);
        start(&mut device, ENDPOINT);
        let last = Instant::now();
        assert!(device.repeat(last).is_none());
        control(&mut device, 0x21, request::SET_IDLE, 2 << 8, 0, 0);
        assert_eq!(device.repeat(last), Some(last + Duration::from_millis(8)));
    }
}
