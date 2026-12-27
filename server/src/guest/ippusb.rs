// SPDX-License-Identifier: MPL-2.0

//! A client's IPP printer, played in the guest as an IPP-over-USB printer on a usb-redir slot.
//! The guest's IPP requests go to the client, which sends them to the real printer and returns
//! its responses (the "ipp" data channel; docs/design/ipp-printers.md).
//!
//! It follows the USB Print Interface Class IPP Protocol Specification 1.0 (USB-IF, December
//! 2012): two Print class interfaces whose alternate 0 is protocol 4 (IPP USB), each with one
//! bulk OUT and one bulk IN endpoint (3.2) and the Device Info class-specific descriptor (4.3);
//! HTTP/1.1 only, 505 to HTTP/1.0 (6.1); the Host header's value in the Server header and in the
//! printer's URIs (6.2); the Printer object at /ipp/print (6.3), and the files the printer names
//! in its attributes (its icons, its strings) at the paths their URLs became (6.2), nothing
//! else, as the Device Info descriptor says no "Any HTTP" (6.1). GET_DEVICE_ID, GET_PORT_STATUS
//! and SOFT_RESET follow the USB Device Class Definition for Printing Devices 1.1.
//!
//! A printer announced with a scanner has the Scan capability too (4.3), and a third interface,
//! one more than its functions (3): the guest's requests under /eSCL (Mopria eSCL) go to the
//! client, which sends them to the scanner, and the scanner's responses stream back to the guest
//! as the guest reads them.
//!
//! What the guest writes on an interface is read only as far as the client takes it: a
//! document goes within [`IPP_WINDOW`] unacknowledged bytes, and the guest's bulk OUT transfers
//! complete as they are read, so that the guest waits for a slow printer.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{Result, bail};
use qdw_protocol::{IPP_WINDOW, MAX_CHUNK, MAX_IPP_MESSAGE};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tracing::{debug, info, warn};

use super::ipp::{self, EsclRoot, Files, Names, Uri};
use super::usbredir::{
    ControlTransfer, OUR_CAPS, Packet, bulk_header, common_answer, encode, hello, packet,
    short_control_answer, status, string_descriptor, take_packets,
};

/// A usbredir packet taken from the guest, at most: a bulk OUT transfer carries a document.
const MAX_PACKET: usize = 16 << 20;
/// The bytes of bulk OUT transfers waiting to be read above which the guest's packets are no
/// longer read: what it sends then waits in QEMU, as a USB device NAKs, until the client took
/// enough. A packet or a read more may come in: at most MAX_PACKET more wait.
const MAX_PENDING: usize = 32 << 20;
/// Bulk IN requests kept waiting per endpoint, at most.
const MAX_REQUESTS: usize = 64;
/// The bytes of an interface read ahead of its HTTP parsing while it waits (for the client,
/// the guest, the budget), below which the next transfer is read. It reads on while it needs
/// bytes: what it keeps then is bounded by MAX_HEAD and MAX_LINE.
const READ_AHEAD: usize = 64 * 1024;
/// The largest HTTP head taken, and trailer section.
const MAX_HEAD: usize = 64 * 1024;
/// The largest chunk-size line taken, extensions included.
const MAX_LINE: usize = 4 * 1024;
/// The bytes of responses an interface keeps for the guest above which it takes no next
/// request: until the guest reads them, or resets the interface.
const MAX_OUTPUT: usize = 1024 * 1024;
const BULK_MAX_PACKET: u16 = 512;
/// A request's IPP operation, at most once rewritten: its IppRequest stays within the client's
/// MAX_IPP_MESSAGE, with room for the message around it.
const MAX_OPERATION: usize = MAX_IPP_MESSAGE - 64 * 1024;
/// A document piece, at most: its IppRequestData fits in one data channel message (MAX_CHUNK),
/// with room for the message around it.
const DATA_PIECE: usize = MAX_CHUNK - 64;
/// client-error-request-entity-too-large (RFC 8011, B.1.4.9).
const TOO_LARGE: u16 = 0x0408;
/// client-error-request-value-too-long (RFC 8011, B.1.4.10).
const VALUE_TOO_LONG: u16 = 0x0409;
/// The bytes of a printer's requests waiting for the client's connection, at most: a request
/// holds of it until the connection takes it, and the guest is read no further meanwhile, as
/// for the USB devices (usb.rs). Its largest request (MAX_OPERATION) fits.
const BUDGET: usize = MAX_IPP_MESSAGE;
/// The budget a request needs to start: room for a fetch, whose URL is an IPP value (at most
/// 65535 bytes).
const START: usize = 128 * 1024;

const STRING_MANUFACTURER: u8 = 1;
const STRING_PRODUCT: u8 = 2;
const STRING_SERIAL: u8 = 3;
const STRING_PRINTER_UUID: u8 = 4;

/// The vendor and product ids of the printers: QEMU's vendor id, as for the cameras.
pub const VENDOR: u16 = 0x46f4;
pub const PRODUCT: u16 = 0x0101;

/// What the device says it is.
#[derive(Clone, Debug)]
pub struct Identity {
    pub manufacturer: String,
    pub model: String,
    /// From the printer's uuid; none without one.
    pub serial: Option<String>,
    /// The IEEE 1284 device id, GET_DEVICE_ID's answer, without serial number.
    pub device_id: String,
    /// The printer's `printer-uuid`, empty if unknown.
    pub uuid: String,
}

impl Identity {
    /// The identity of the printer the client announced: its device id gives its make and
    /// model, its uuid the serial number: the same printer is the same device in the guest,
    /// from one session to the next. Without a uuid, no serial number: the guest knows the
    /// device by the port it is on.
    pub fn new(device_id: &str, uuid: &str) -> Result<Self, String> {
        let device_id = ipp::device_id_without_serial(device_id);
        let manufacturer = ipp::device_id_field(&device_id, &["MFG", "MANUFACTURER"])
            .ok_or("the device id has no manufacturer (MFG)")?;
        let model = ipp::device_id_field(&device_id, &["MDL", "MODEL"])
            .ok_or("the device id has no model (MDL)")?;
        let hex: String = uuid
            .strip_prefix("urn:uuid:")
            .unwrap_or(uuid)
            .chars()
            .filter(char::is_ascii_hexdigit)
            .map(|c| c.to_ascii_uppercase())
            .collect();
        let serial = (hex.len() == 32).then_some(hex);
        Ok(Self {
            manufacturer,
            model,
            serial,
            device_id,
            uuid: uuid.to_owned(),
        })
    }
}

/// Bytes of the printer's budget an event holds until the client's connection takes it.
#[derive(Debug, Default)]
pub struct Held(Option<OwnedSemaphorePermit>);

impl Held {
    pub fn into_permit(self) -> Option<OwnedSemaphorePermit> {
        self.0
    }

    /// Hold what `other` holds too: of the same budget.
    fn merge(&mut self, other: Held) {
        match (&mut self.0, other.0) {
            (Some(held), Some(other)) => held.merge(other),
            (held, other) => *held = held.take().or(other),
        }
    }
}

/// Events are equal whatever they hold.
impl PartialEq for Held {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// What the device asks of the client.
#[derive(Debug, PartialEq)]
pub enum Event {
    Request {
        exchange: u32,
        operation: Vec<u8>,
        document: bool,
        held: Held,
    },
    Data {
        exchange: u32,
        data: Vec<u8>,
        held: Held,
    },
    End {
        exchange: u32,
    },
    Abort {
        exchange: u32,
    },
    /// A file of the printer, at its real URL.
    Fetch {
        exchange: u32,
        uri: String,
        held: Held,
    },
    /// An HTTP request to the printer's scanner: `path` and `query` under its eSCL root.
    HttpRequest {
        exchange: u32,
        method: String,
        path: String,
        query: String,
        content_type: String,
        body: bool,
        held: Held,
    },
    /// The guest read `bytes` more bytes of a scanner's response body.
    ResponseAck {
        exchange: u32,
        bytes: u32,
    },
}

/// What the client answers.
#[derive(Debug)]
pub enum Command {
    Response {
        exchange: u32,
        http_status: u32,
        body: Vec<u8>,
        error: String,
        /// A fetched file's.
        content_type: String,
    },
    Ack {
        exchange: u32,
        bytes: u32,
    },
    Abort {
        exchange: u32,
    },
    /// The head of a scanner's response.
    ResponseHead {
        exchange: u32,
        http_status: u32,
        content_type: String,
        location: String,
        length: Option<u64>,
    },
    /// The next piece of its body.
    ResponseData {
        exchange: u32,
        data: Vec<u8>,
    },
    /// The body was sent whole.
    ResponseEnd {
        exchange: u32,
    },
}

impl Command {
    fn exchange(&self) -> u32 {
        match self {
            Command::Response { exchange, .. }
            | Command::Ack { exchange, .. }
            | Command::Abort { exchange }
            | Command::ResponseHead { exchange, .. }
            | Command::ResponseData { exchange, .. }
            | Command::ResponseEnd { exchange } => *exchange,
        }
    }
}

/// The IPP USB interfaces: bulk OUT and IN endpoints of each. A printer has the first two, a
/// printer with a scanner the three.
const INTERFACES: [(u8, u8); 3] = [(0x01, 0x81), (0x02, 0x82), (0x03, 0x83)];

/// The interfaces of a printer, with a scanner or not.
fn interfaces(scanner: bool) -> &'static [(u8, u8)] {
    &INTERFACES[..if scanner { 3 } else { 2 }]
}

fn device_descriptor(identity: &Identity) -> Vec<u8> {
    let mut d = vec![18, 1];
    d.extend_from_slice(&0x0200u16.to_le_bytes()); // USB 2.0
    // The class is the interfaces'.
    d.extend_from_slice(&[0, 0, 0, 64]);
    d.extend_from_slice(&VENDOR.to_le_bytes());
    d.extend_from_slice(&PRODUCT.to_le_bytes());
    d.extend_from_slice(&0x0100u16.to_le_bytes());
    let serial = if identity.serial.is_some() {
        STRING_SERIAL
    } else {
        0
    };
    d.extend_from_slice(&[STRING_MANUFACTURER, STRING_PRODUCT, serial, 1]);
    d
}

fn qualifier_descriptor() -> Vec<u8> {
    let mut d = vec![10, 6];
    d.extend_from_slice(&0x0200u16.to_le_bytes());
    d.extend_from_slice(&[0, 0, 0, 64, 1, 0]);
    d
}

/// The Device Info descriptor (4.3): release 1, one capabilities descriptor, the IPP Basic
/// Capabilities: Print (bit 1, the least significant), and Scan (bit 2) with a scanner; no
/// "Any HTTP" (bit 5), no authentication; the IPP versions left to IPP (index 0), the
/// printer's uuid in a string if known.
fn device_info_descriptor(identity: &Identity, scanner: bool) -> Vec<u8> {
    let mut d = vec![0x0A, 0x21, 0x01, 0x01, 0x00, 0x04];
    let capabilities: u16 = if scanner { 0x0003 } else { 0x0001 };
    d.extend_from_slice(&capabilities.to_le_bytes());
    let uuid = if identity.uuid.is_empty() {
        0
    } else {
        STRING_PRINTER_UUID
    };
    d.extend_from_slice(&[0, uuid]);
    d
}

fn configuration_descriptor(identity: &Identity, scanner: bool) -> Vec<u8> {
    let interfaces = interfaces(scanner);
    let mut body = Vec::new();
    for (number, (out, inp)) in interfaces.iter().enumerate() {
        // Interface: Print class, Printers subclass, protocol 4 (IPP USB), at alternate 0.
        body.extend_from_slice(&[9, 4, number as u8, 0, 2, 0x07, 0x01, 0x04, 0]);
        body.extend(device_info_descriptor(identity, scanner));
        for endpoint in [*out, *inp] {
            body.extend_from_slice(&[7, 5, endpoint, 0x02]);
            body.extend_from_slice(&BULK_MAX_PACKET.to_le_bytes());
            body.push(0);
        }
    }
    let total = (9 + body.len()) as u16;
    let mut d = vec![9, 2];
    d.extend_from_slice(&total.to_le_bytes());
    // The interfaces, configuration 1, self-powered, 2 mA.
    d.extend_from_slice(&[interfaces.len() as u8, 1, 0, 0xC0, 1]);
    d.extend(body);
    d
}

fn ep_info(scanner: bool) -> Vec<u8> {
    let mut types = [255u8; 32];
    let intervals = [0u8; 32];
    let mut owners = [0u8; 32];
    let mut max_packet = [0u16; 32];
    for control in [0, 16] {
        types[control] = 0;
        max_packet[control] = 64;
    }
    for (number, (out, inp)) in interfaces(scanner).iter().enumerate() {
        for endpoint in [*out, *inp] {
            let at = usize::from(endpoint & 0x0F) + if endpoint & 0x80 != 0 { 16 } else { 0 };
            types[at] = 2;
            owners[at] = number as u8;
            max_packet[at] = BULK_MAX_PACKET;
        }
    }
    let mut body = Vec::with_capacity(160);
    body.extend_from_slice(&types);
    body.extend_from_slice(&intervals);
    body.extend_from_slice(&owners);
    for size in max_packet {
        body.extend_from_slice(&size.to_le_bytes());
    }
    body
}

fn interface_info(scanner: bool) -> Vec<u8> {
    let count = interfaces(scanner).len();
    let mut body = (count as u32).to_le_bytes().to_vec();
    let mut numbers = [0u8; 32];
    let mut classes = [0u8; 32];
    let mut subclasses = [0u8; 32];
    let mut protocols = [0u8; 32];
    for number in 0..count {
        numbers[number] = number as u8;
        classes[number] = 0x07;
        subclasses[number] = 0x01;
        protocols[number] = 0x04;
    }
    for array in [numbers, classes, subclasses, protocols] {
        body.extend_from_slice(&array);
    }
    body
}

fn device_connect() -> Vec<u8> {
    // High speed, the device descriptor's class.
    let mut body = vec![2, 0, 0, 0];
    body.extend_from_slice(&VENDOR.to_le_bytes());
    body.extend_from_slice(&PRODUCT.to_le_bytes());
    body.extend_from_slice(&0x0100u16.to_le_bytes());
    body
}

// --- HTTP over the bulk pipes ---------------------------------------------------------------

/// How a request's body comes.
#[derive(Debug, PartialEq)]
enum Framing {
    /// `Content-Length`: this many bytes to come.
    Length(usize),
    /// Chunked: a chunk size line to read.
    ChunkSize,
    /// Chunked: this many bytes of the current chunk to come.
    Chunk(usize),
    /// Chunked: the CRLF after a chunk's data.
    ChunkEnd,
    /// Chunked: the trailers after the last chunk, up to an empty line: their bytes so far.
    Trailers(usize),
}

/// What becomes of a request's body.
#[derive(Debug, PartialEq)]
enum Stage {
    /// The IPP operation, until its end-of-attributes tag.
    Operation,
    /// The operation is whole: whether a document follows is not known yet.
    Deciding,
    /// The document, to the client.
    Document,
    /// The rest of the body is dropped: answered already, or not for the printer.
    Discard,
}

/// One HTTP request of the guest, and what it becomes.
struct Request {
    /// The `Host` header's value, "localhost" if none.
    host: String,
    stage: Stage,
    /// The exchange with the client, if the request goes to the printer.
    exchange: Option<u32>,
    /// It fetches a file of the printer, not an IPP request.
    fetch: bool,
    /// It goes to the printer's scanner (eSCL), not an IPP request.
    escl: bool,
    /// The scanner's response, once its head went to the guest.
    stream: Option<Stream>,
    /// The body's IPP operation, as far as read.
    operation: Vec<u8>,
    /// How far its end was looked for (`ipp::operation_length`).
    operation_seen: usize,
    /// Whether the client was sent the request: then it ends with a response or an abort.
    sent: bool,
    /// Document bytes sent, and acknowledged.
    data_sent: u64,
    data_acked: u64,
    /// The HTTP response for the guest, once known, until it goes to the guest.
    response: Option<Vec<u8>>,
    /// The response went to the guest: the rest of the body, if any, is dropped.
    answered: bool,
}

impl Request {
    fn new(host: String, stage: Stage, exchange: Option<u32>) -> Self {
        Self {
            host,
            stage,
            exchange,
            fetch: false,
            escl: false,
            stream: None,
            operation: Vec::new(),
            operation_seen: ipp::ATTRIBUTES,
            sent: false,
            data_sent: 0,
            data_acked: 0,
            response: None,
            answered: false,
        }
    }

    /// A request answered here, `status`.
    fn local(host: String, status: u32) -> Self {
        let mut request = Self::new(host, Stage::Discard, None);
        request.response = Some(http_response(&request.host, status, None));
        request
    }

    /// Whether the client's answer is awaited: its response, or the rest of a scanner's.
    fn awaited(&self) -> bool {
        self.sent && (self.streaming() || !self.answered && self.response.is_none())
    }

    /// Whether a scanner's response is going to the guest, its end still to come.
    fn streaming(&self) -> bool {
        self.stream.as_ref().is_some_and(|s| !s.ended)
    }

    /// Answer the guest `status` in IPP itself, and drop the rest of the body.
    fn answer_ipp(&mut self, status: u16) {
        let body = ipp::status_response(&self.operation, status);
        self.response = Some(http_response(&self.host, 200, Some((IPP_TYPE, &body))));
        self.stage = Stage::Discard;
    }

    /// The printer did not answer: server-error-service-unavailable, or 503 to a fetch or a
    /// scanner's request.
    fn unavailable(&mut self) {
        if self.fetch || self.escl {
            self.response = Some(http_response(&self.host, 503, None));
            self.stage = Stage::Discard;
        } else {
            self.answer_ipp(ipp::SERVICE_UNAVAILABLE);
        }
    }
}

/// A scanner's response, its head gone to the guest, its body coming.
#[derive(Debug)]
struct Stream {
    /// The body's bytes still to come, by its Content-Length; none when it goes chunked.
    left: Option<u64>,
    /// No body goes to the guest (a 204, a 304, a status not taken): what comes is dropped.
    drop: bool,
    /// The client sent its end.
    ended: bool,
}

enum Phase {
    Head,
    Body(Framing, Request),
    /// The body is read whole; the response awaited.
    Waiting(Request),
    /// The request's framing could not be read: the guest was answered 400, and what it writes
    /// is dropped until it resets the interface (a USB link does not close).
    Broken,
}

/// Why parsing stopped.
#[derive(Debug, PartialEq)]
enum Stop {
    /// It needs more of the guest's bytes.
    Input,
    /// It waits for something else: the client, the guest reading the output, the budget.
    Held,
}

/// How reading a body stopped.
enum BodyStop {
    More(Framing, Stop),
    End,
    /// The framing is wrong.
    Broken,
}

const IPP_TYPE: &str = "application/ipp";

/// A status's reason phrase, empty for those not known (RFC 9112, 4: it may be).
fn reason(status: u32) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "",
    }
}

/// A header field value given by the client, if it may go in a header: not empty, no control
/// characters (RFC 9110, 5.5), so that it cannot end its line.
fn field_value(value: &str) -> Option<&str> {
    (!value.is_empty() && !value.chars().any(char::is_control)).then_some(value)
}

/// The head of a scanner's response for the guest at `host`, and how its body goes: with its
/// Content-Length if the scanner gave one, chunked otherwise. Its `Location` names the guest's
/// scanner ([`EsclRoot::location_to_guest`]). A status out of 200 to 599 is not taken (a 1xx is
/// the client's own): 502, without body.
fn escl_head(
    host: &str,
    root: &EsclRoot,
    status: u32,
    content_type: &str,
    location: &str,
    length: Option<u64>,
) -> (Vec<u8>, Stream) {
    let (status, taken) = if (200..=599).contains(&status) {
        (status, true)
    } else {
        warn!(status, "a scanner's status not taken: 502");
        (502, false)
    };
    let mut head = format!("HTTP/1.1 {status} {}\r\nServer: {host}\r\n", reason(status));
    if !taken {
        head.push_str("Content-Length: 0\r\n\r\n");
        let stream = Stream {
            left: Some(0),
            drop: true,
            ended: false,
        };
        return (head.into_bytes(), stream);
    }
    if let Some(kind) = field_value(content_type) {
        head.push_str(&format!("Content-Type: {kind}\r\n"));
    }
    if let Some(location) = field_value(location) {
        let location = root.location_to_guest(host, location);
        head.push_str(&format!("Location: {location}\r\n"));
    }
    // No body, nor its framing, to a 204 or a 304 (RFC 9110, 8.6, 15.3.5, 15.4.5).
    let bodiless = status == 204 || status == 304;
    let left = match length {
        _ if bodiless => Some(0),
        Some(length) => {
            head.push_str(&format!("Content-Length: {length}\r\n"));
            Some(length)
        }
        None => {
            head.push_str("Transfer-Encoding: chunked\r\n");
            None
        }
    };
    head.push_str("\r\n");
    let stream = Stream {
        left,
        drop: bodiless,
        ended: false,
    };
    (head.into_bytes(), stream)
}

/// An HTTP response: its status, and a body with its Content-Type.
fn http_response(host: &str, status: u32, body: Option<(&str, &[u8])>) -> Vec<u8> {
    let reason = reason(status);
    let (kind, body) = match body {
        Some((kind, body)) => (format!("Content-Type: {kind}\r\n"), body),
        None => (String::new(), &[][..]),
    };
    // After a 400, the rest of what the guest sends is dropped: the connection is done with.
    let close = if status == 400 {
        "Connection: close\r\n"
    } else {
        ""
    };
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nServer: {host}\r\n{close}{kind}Content-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

/// A request target in origin form: an absolute one (RFC 9112, 3.2.2) loses its scheme and
/// authority.
fn origin_form(target: &str) -> String {
    let Some((_, rest)) = target
        .split_once("://")
        .filter(|(scheme, _)| !scheme.contains('/'))
    else {
        return target.to_owned();
    };
    match rest.find(['/', '?']) {
        Some(at) if rest[at..].starts_with('/') => rest[at..].to_owned(),
        Some(at) => format!("/{}", &rest[at..]),
        None => "/".to_owned(),
    }
}

/// How a request's head frames its body (RFC 9112, 6.3).
#[derive(Debug, PartialEq)]
enum Framed {
    Body(Framing),
    /// A transfer coding other than chunked before chunked: 501 (RFC 9112, 6.1), the body
    /// chunked still.
    NotImplemented,
    /// The length cannot be known: 400, and the connection is done with (RFC 9112, 6.3, 3 to 5).
    Invalid,
}

/// The framing the `Content-Length` and `Transfer-Encoding` field values give, all their
/// lines.
fn framing(lengths: &[&str], codings: &[&str]) -> Framed {
    if !codings.is_empty() {
        // Both: handled as an error, and the connection closed (6.1, 6.3 item 3).
        if !lengths.is_empty() {
            return Framed::Invalid;
        }
        let codings: Vec<String> = codings
            .iter()
            .flat_map(|line| line.split(','))
            .map(|coding| coding.trim().to_ascii_lowercase())
            .filter(|coding| !coding.is_empty())
            .collect();
        return match codings.split_last() {
            Some((last, [])) if last == "chunked" => Framed::Body(Framing::ChunkSize),
            Some((last, others)) if last == "chunked" && !others.contains(last) => {
                Framed::NotImplemented
            }
            // Chunked not the final coding, or twice (6.1): the length is not known.
            _ => Framed::Invalid,
        };
    }
    // A list of the same valid value stands for it (6.3 item 5).
    let mut length = None;
    for value in lengths.iter().flat_map(|line| line.split(',')) {
        let value = value.trim_matches([' ', '\t']);
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Framed::Invalid;
        }
        let Ok(value) = value.parse::<usize>() else {
            return Framed::Invalid;
        };
        if length.is_some_and(|length| length != value) {
            return Framed::Invalid;
        }
        length = Some(value);
    }
    Framed::Body(Framing::Length(length.unwrap_or(0)))
}

/// A chunk-size line's size: `1*HEXDIG [ chunk-ext ]` (RFC 9112, 7.1, 7.1.1).
fn chunk_size(line: &[u8]) -> Option<usize> {
    let digits = line.iter().take_while(|b| b.is_ascii_hexdigit()).count();
    let rest = line[digits..].trim_ascii_start();
    if digits == 0 || !(rest.is_empty() || rest.starts_with(b";")) {
        return None;
    }
    usize::from_str_radix(std::str::from_utf8(&line[..digits]).ok()?, 16).ok()
}

fn find(input: &[u8], what: &[u8]) -> Option<usize> {
    input.windows(what.len()).position(|w| w == what)
}

/// Bytes read from the guest and not parsed yet, taken from the front. What is taken is only
/// skipped, and a search goes on where the last one stopped: the parsing takes a time in
/// proportion to the bytes, however small the pieces they come in or are taken in.
#[derive(Default)]
struct Input {
    bytes: Vec<u8>,
    /// Where the bytes not taken yet start.
    start: usize,
    /// What the last search looked for in vain, and in how many bytes.
    searched: (&'static [u8], usize),
}

impl std::ops::Deref for Input {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes[self.start..]
    }
}

impl Input {
    fn extend(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    /// Take the first `n` bytes.
    fn take(&mut self, n: usize) {
        self.start += n;
        self.searched = Default::default();
        // The bytes left move once as many were taken: each moves once on average.
        if self.start >= self.bytes.len() - self.start {
            self.bytes.drain(..self.start);
            self.start = 0;
        }
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    /// Where `what` is first.
    fn find(&mut self, what: &'static [u8]) -> Option<usize> {
        let from = match self.searched {
            // It may have started in the last bytes searched.
            (last, bytes) if last == what => bytes.saturating_sub(what.len() - 1),
            _ => 0,
        };
        let found = find(&self[from..], what).map(|at| from + at);
        if found.is_none() {
            self.searched = (what, self.len());
        }
        found
    }
}

/// One IPP USB interface: an HTTP/1.1 connection over its bulk pipes.
struct Pipe {
    /// Bulk OUT transfers not read yet: id, endpoint, data.
    pending: VecDeque<(u64, Vec<u8>)>,
    pending_bytes: usize,
    /// Bytes of the transfers read, not parsed yet.
    input: Input,
    phase: Phase,
    output: VecDeque<u8>,
    /// Bulk IN requests waiting for bytes: id, length.
    waiting: VecDeque<(u64, usize)>,
    /// The output's bytes the guest has read since the pipe was made.
    read: u64,
    /// The pieces of a scanner's response in the output, until the guest read them: their
    /// exchange, where they end counted as `read` counts, their body bytes.
    acks: VecDeque<(u32, u64, u32)>,
    /// The body bytes in `acks`, by exchange in the output's order: what `unread` sums
    /// without going through every piece.
    unread: VecDeque<(u32, u64)>,
}

/// What a pipe's parsing does besides its own state.
struct Cx<'a> {
    real: &'a Uri,
    /// The printer's files the guest may fetch.
    files: &'a Files,
    /// The printer's scanner, if it has one.
    escl: Option<&'a EsclRoot>,
    /// The guest may print: otherwise it only reads what the printer is, for its scanner.
    printing: bool,
    exchanges: &'a AtomicU32,
    events: &'a mut Vec<Event>,
    /// The printer's bytes waiting for the client's connection take this budget.
    budget: &'a Arc<Semaphore>,
    /// Bytes of the budget the parsing waits for, if it does.
    wanted: &'a mut usize,
}

impl Cx<'_> {
    /// `n` bytes of the budget, if it has them; otherwise they are wanted.
    fn hold(&mut self, n: usize) -> Option<Held> {
        let n = n.min(BUDGET);
        match self.budget.clone().try_acquire_many_owned(n as u32) {
            Ok(held) => Some(Held(Some(held))),
            Err(_) => {
                *self.wanted = (*self.wanted).max(n);
                None
            }
        }
    }
}

impl Pipe {
    fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            pending_bytes: 0,
            input: Input::default(),
            phase: Phase::Head,
            output: VecDeque::new(),
            waiting: VecDeque::new(),
            read: 0,
            acks: VecDeque::new(),
            unread: VecDeque::new(),
        }
    }

    /// The guest reset the interface: its request in progress ends, and the bulk OUT
    /// transfers not read yet are cancelled: their ids.
    fn reset(&mut self, events: &mut Vec<Event>) -> Vec<u64> {
        if let Some(exchange) = self.in_progress() {
            events.push(Event::Abort { exchange });
        }
        self.input.clear();
        self.phase = Phase::Head;
        self.output.clear();
        self.acks.clear();
        self.unread.clear();
        self.pending_bytes = 0;
        self.pending.drain(..).map(|(id, _)| id).collect()
    }

    /// The exchange of the request in progress the client still answers, if any.
    fn in_progress(&self) -> Option<u32> {
        match &self.phase {
            Phase::Body(_, r) | Phase::Waiting(r) if r.awaited() => r.exchange,
            _ => None,
        }
    }

    fn request_mut(&mut self, exchange: u32) -> Option<&mut Request> {
        current(&mut self.phase, exchange)
    }

    /// The guest read `n` bytes of the output: the pieces of a scanner's response it read whole
    /// are acknowledged to the client.
    fn read(&mut self, n: usize, events: &mut Vec<Event>) {
        self.read += n as u64;
        let mut read: Vec<(u32, u32)> = Vec::new();
        while let Some(&(exchange, end, bytes)) = self.acks.front() {
            if end > self.read {
                break;
            }
            self.acks.pop_front();
            if let Some(front) = self.unread.front_mut() {
                front.1 -= u64::from(bytes);
                if front.1 == 0 {
                    self.unread.pop_front();
                }
            }
            match read.last_mut() {
                Some((last, sum)) if *last == exchange => *sum += bytes,
                _ => read.push((exchange, bytes)),
            }
        }
        events.extend(
            read.into_iter()
                .map(|(exchange, bytes)| Event::ResponseAck { exchange, bytes }),
        );
    }

    /// The body bytes of `exchange`'s response the guest has not read yet.
    fn unread(&self, exchange: u32) -> u64 {
        self.unread
            .iter()
            .filter(|run| run.0 == exchange)
            .map(|run| run.1)
            .sum()
    }

    /// A piece of the response streaming to the guest, for `stream`: false if it does not fit
    /// its Content-Length or the window.
    fn stream_data(&mut self, exchange: u32, stream: &mut Stream, data: &[u8]) -> bool {
        if stream.drop || data.is_empty() {
            return true;
        }
        let n = data.len() as u64;
        if stream.left.is_some_and(|left| n > left)
            || self.unread(exchange) + n > u64::from(IPP_WINDOW)
        {
            return false;
        }
        match &mut stream.left {
            Some(left) => {
                *left -= n;
                self.output.extend(data);
            }
            None => {
                self.output
                    .extend(format!("{:x}\r\n", data.len()).as_bytes());
                self.output.extend(data);
                self.output.extend(b"\r\n");
            }
        }
        let end = self.read + self.output.len() as u64;
        self.acks.push_back((exchange, end, data.len() as u32));
        match self.unread.back_mut() {
            Some(run) if run.0 == exchange => run.1 += n,
            _ => self.unread.push_back((exchange, n)),
        }
        true
    }

    /// The end of the response streaming to the guest: false if its body was short of its
    /// Content-Length.
    fn stream_end(&mut self, stream: &mut Stream) -> bool {
        if stream.left.is_some_and(|left| left > 0) && !stream.drop {
            return false;
        }
        if stream.left.is_none() {
            self.output.extend(b"0\r\n\r\n");
        }
        stream.ended = true;
        true
    }

    /// Read the transfers and parse what they bring, as far as the requests allow: the bulk
    /// OUT transfers completed, for the guest. A transfer is read whenever the parsing needs
    /// more bytes, and ahead of it up to READ_AHEAD bytes when it waits for something else.
    fn pump(&mut self, cx: &mut Cx, completed: &mut Vec<(u64, usize)>) {
        loop {
            if self.parse(cx) == Stop::Held && self.input.len() >= READ_AHEAD {
                return;
            }
            let Some((id, data)) = self.pending.pop_front() else {
                return;
            };
            self.pending_bytes -= data.len();
            completed.push((id, data.len()));
            self.input.extend(&data);
        }
    }

    /// Give the guest the request's response, if known.
    fn respond(&mut self, request: &mut Request) {
        if let Some(response) = request.response.take() {
            self.output.extend(response);
            request.answered = true;
        }
    }

    /// The framing is lost: 400 (RFC 9112, 6.3), and the guest's bytes dropped until it resets
    /// the interface. The client no longer answers the request.
    fn broken(&mut self, host: &str, request: Option<&Request>, cx: &mut Cx) {
        warn!("an HTTP request's framing is wrong: the rest is dropped until the guest resets");
        if let Some(exchange) = request.filter(|r| r.awaited()).and_then(|r| r.exchange) {
            cx.events.push(Event::Abort { exchange });
        }
        // Not within a response gone in part.
        if request.is_none_or(|r| r.stream.is_none()) {
            self.output.extend(http_response(host, 400, None));
        }
        self.phase = Phase::Broken;
    }

    /// A scanner's response cannot go on: the guest has part of it, and what it writes is
    /// dropped until it resets the interface.
    fn cut(&mut self, exchange: u32) {
        warn!(
            exchange,
            "a scanner's response cut short: dropped until the guest resets"
        );
        self.acks.retain(|piece| piece.0 != exchange);
        self.unread.retain(|run| run.0 != exchange);
        self.phase = Phase::Broken;
    }

    /// Parse the input as far as it goes.
    fn parse(&mut self, cx: &mut Cx) -> Stop {
        loop {
            match std::mem::replace(&mut self.phase, Phase::Head) {
                Phase::Broken => {
                    self.input.clear();
                    self.phase = Phase::Broken;
                    return Stop::Input;
                }
                Phase::Head => {
                    // No next request while the guest has not read enough of the responses,
                    // nor while the budget could not take the next exchange's start.
                    if self.output.len() > MAX_OUTPUT {
                        return Stop::Held;
                    }
                    if cx.budget.available_permits() < START {
                        *cx.wanted = (*cx.wanted).max(START);
                        return Stop::Held;
                    }
                    let end = self.input.find(b"\r\n\r\n");
                    if end.map_or(self.input.len(), |end| end + 4) > MAX_HEAD {
                        warn!("an HTTP head over {MAX_HEAD} bytes");
                        self.broken("localhost", None, cx);
                        continue;
                    }
                    let Some(end) = end else {
                        return Stop::Input;
                    };
                    let text = String::from_utf8_lossy(&self.input[..end]).into_owned();
                    self.input.take(end + 4);
                    self.head(&text, cx);
                }
                Phase::Body(framing, mut request) => {
                    // A response before the body's end goes as it comes.
                    self.respond(&mut request);
                    match self.body(framing, &mut request, cx) {
                        BodyStop::More(framing, stop) => {
                            self.phase = Phase::Body(framing, request);
                            return stop;
                        }
                        BodyStop::End => {
                            if finish(&mut request, cx) {
                                self.phase = Phase::Waiting(request);
                            } else {
                                // The budget did not take it: ended, again later.
                                self.phase = Phase::Body(Framing::Length(0), request);
                                return Stop::Held;
                            }
                        }
                        BodyStop::Broken => {
                            let host = request.host.clone();
                            self.broken(&host, Some(&request), cx);
                        }
                    }
                }
                Phase::Waiting(mut request) => {
                    self.respond(&mut request);
                    // A scanner's response: until its end.
                    if !request.answered || request.streaming() {
                        self.phase = Phase::Waiting(request);
                        return Stop::Held;
                    }
                }
            }
        }
    }

    /// A request's head: the phase it starts.
    fn head(&mut self, text: &str, cx: &mut Cx) {
        let mut lines = text.split("\r\n");
        let line = lines.next().unwrap_or_default();
        let mut parts = line.split(' ');
        let (method, path, version) = (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        );
        let (mut host, mut lengths, mut codings, mut continues, mut content_type) =
            (String::new(), Vec::new(), Vec::new(), false, "");
        for header in lines {
            let Some((key, value)) = header.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "host" => host = value.to_owned(),
                "content-length" => lengths.push(value),
                "transfer-encoding" => codings.push(value),
                "expect" => continues = value.eq_ignore_ascii_case("100-continue"),
                "content-type" => content_type = value,
                _ => {}
            }
        }
        if host.is_empty() {
            host = "localhost".into();
        }
        let framed = framing(&lengths, &codings);
        debug!(request = line, host, ?framed, "HTTP request");
        let http11 = version == "HTTP/1.1";
        let framing = match framed {
            // HTTP/1.0 with a transfer coding: its framing is faulty (RFC 9112, 6.1).
            _ if !http11 && !codings.is_empty() => {
                self.output.extend(http_response(&host, 505, None));
                self.phase = Phase::Broken;
                return;
            }
            Framed::Invalid => {
                self.broken(&host, None, cx);
                return;
            }
            Framed::NotImplemented => {
                self.phase = Phase::Body(Framing::ChunkSize, Request::local(host, 501));
                return;
            }
            Framed::Body(framing) if !http11 => {
                self.phase = Phase::Body(framing, Request::local(host, 505));
                return;
            }
            Framed::Body(framing) => framing,
        };
        if continues {
            self.output.extend(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        let path = origin_form(path);
        let for_printer = method == "POST"
            && path
                .strip_prefix(ipp::GUEST_PATH)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']));
        if method == "GET"
            && let Some(url) = cx.files.url(&path)
        {
            // Within START, which parse saw the budget had.
            let Some(held) = cx.hold(url.len() + 64) else {
                self.phase = Phase::Body(framing, Request::local(host, 503));
                return;
            };
            let exchange = cx.exchanges.fetch_add(1, Ordering::Relaxed);
            info!(path, exchange, "printer file");
            cx.events.push(Event::Fetch {
                exchange,
                uri: url.to_owned(),
                held,
            });
            let mut request = Request::new(host, Stage::Discard, Some(exchange));
            request.fetch = true;
            request.sent = true;
            self.phase = Phase::Body(framing, request);
            return;
        }
        if let Some(root) = cx.escl
            && let Some(rest) = ipp::under_escl(&path)
        {
            if !matches!(method, "GET" | "POST" | "PUT" | "DELETE") {
                debug!(method, path, "eSCL request: method not relayed");
                self.phase = Phase::Body(framing, Request::local(host, 501));
                return;
            }
            if ipp::leaves_root(rest) {
                // The rest of the scanner's web server is not the guest's.
                warn!(path, "a request out of the scanner's eSCL root: refused");
                self.phase = Phase::Body(framing, Request::local(host, 404));
                return;
            }
            let (target, query) = rest.split_once('?').unwrap_or((rest, ""));
            // Within START, which parse saw the budget had, unless many bytes of the head were not
            // UTF-8: each takes three once replaced.
            let Some(held) = cx.hold(rest.len() + content_type.len() + 64) else {
                self.phase = Phase::Body(framing, Request::local(host, 503));
                return;
            };
            let body = framing != Framing::Length(0);
            let exchange = cx.exchanges.fetch_add(1, Ordering::Relaxed);
            info!(
                method,
                path,
                exchange,
                scanner = root.authority,
                "eSCL request"
            );
            cx.events.push(Event::HttpRequest {
                exchange,
                method: method.to_owned(),
                path: target.to_owned(),
                query: query.to_owned(),
                content_type: content_type.to_owned(),
                body,
                held,
            });
            let stage = if body {
                Stage::Document
            } else {
                Stage::Discard
            };
            let mut request = Request::new(host, stage, Some(exchange));
            request.escl = true;
            request.sent = true;
            self.phase = Phase::Body(framing, request);
            return;
        }
        if !for_printer {
            debug!(method, path, "HTTP request: not found");
            self.phase = Phase::Body(framing, Request::local(host, 404));
            return;
        }
        let exchange = cx.exchanges.fetch_add(1, Ordering::Relaxed);
        self.phase = Phase::Body(
            framing,
            Request::new(host, Stage::Operation, Some(exchange)),
        );
    }

    /// Read the body: the framing left and why it stopped, its end, or a framing error.
    fn body(&mut self, mut framing: Framing, request: &mut Request, cx: &mut Cx) -> BodyStop {
        loop {
            framing = match framing {
                Framing::Length(0) => return BodyStop::End,
                Framing::Length(left) | Framing::Chunk(left) => {
                    if self.input.is_empty() {
                        return BodyStop::More(framing, Stop::Input);
                    }
                    let n = left.min(self.input.len());
                    let taken = feed(request, &self.input[..n], cx);
                    self.input.take(taken);
                    let rest = left - taken;
                    let next = match framing {
                        Framing::Length(_) => Framing::Length(rest),
                        _ if rest == 0 => Framing::ChunkEnd,
                        _ => Framing::Chunk(rest),
                    };
                    if taken < n {
                        // The request takes no more for now.
                        return BodyStop::More(next, Stop::Held);
                    }
                    next
                }
                Framing::ChunkEnd => match self.input.get(..2) {
                    None => return BodyStop::More(Framing::ChunkEnd, Stop::Input),
                    Some(b"\r\n") => {
                        self.input.take(2);
                        Framing::ChunkSize
                    }
                    Some(_) => return BodyStop::Broken,
                },
                Framing::ChunkSize => {
                    let end = self.input.find(b"\r\n");
                    if end.unwrap_or(self.input.len()) > MAX_LINE {
                        return BodyStop::Broken;
                    }
                    let Some(end) = end else {
                        return BodyStop::More(Framing::ChunkSize, Stop::Input);
                    };
                    let Some(size) = chunk_size(&self.input[..end]) else {
                        return BodyStop::Broken;
                    };
                    self.input.take(end + 2);
                    if size == 0 {
                        Framing::Trailers(0)
                    } else {
                        Framing::Chunk(size)
                    }
                }
                Framing::Trailers(seen) => {
                    let end = self.input.find(b"\r\n");
                    if seen + end.unwrap_or(self.input.len()) > MAX_HEAD {
                        return BodyStop::Broken;
                    }
                    let Some(end) = end else {
                        return BodyStop::More(Framing::Trailers(seen), Stop::Input);
                    };
                    self.input.take(end + 2);
                    // The empty line ends them.
                    if end == 0 {
                        return BodyStop::End;
                    }
                    Framing::Trailers(seen + end + 2)
                }
            };
        }
    }
}

/// The request of `exchange` in `phase`, if it is the one in progress.
fn current(phase: &mut Phase, exchange: u32) -> Option<&mut Request> {
    match phase {
        Phase::Body(_, r) | Phase::Waiting(r) if r.exchange == Some(exchange) => Some(r),
        _ => None,
    }
}

/// Body bytes of `request`: how many it takes.
fn feed(request: &mut Request, bytes: &[u8], cx: &mut Cx) -> usize {
    let mut taken = 0;
    while taken < bytes.len() {
        let rest = &bytes[taken..];
        match request.stage {
            Stage::Discard => return bytes.len(),
            Stage::Operation => {
                let before = request.operation.len();
                request.operation.extend_from_slice(rest);
                match ipp::operation_length(&request.operation, &mut request.operation_seen) {
                    Some(length) => {
                        request.operation.truncate(length);
                        taken += length - before;
                        operation_read(request, cx);
                    }
                    None => {
                        if request.operation.len() > MAX_OPERATION {
                            warn!("an IPP operation over {MAX_OPERATION} bytes");
                            request.answer_ipp(TOO_LARGE);
                        }
                        return bytes.len();
                    }
                }
            }
            Stage::Deciding => {
                if !send_request(request, true, cx) {
                    return taken;
                }
                request.stage = Stage::Document;
            }
            Stage::Document => {
                let room = (u64::from(IPP_WINDOW) + request.data_acked)
                    .saturating_sub(request.data_sent) as usize;
                let id = request.exchange.unwrap_or_default();
                // The piece before goes on while it has room: an event costs more than the
                // bytes it holds of the budget, and the guest may cut its chunks to one byte.
                let filled = match cx.events.last() {
                    Some(Event::Data { exchange, data, .. })
                        if *exchange == id && data.len() < DATA_PIECE =>
                    {
                        data.len()
                    }
                    _ => 0,
                };
                let n = rest.len().min(room).min(DATA_PIECE - filled);
                if n == 0 {
                    return taken;
                }
                let Some(more) = cx.hold(n) else {
                    return taken;
                };
                match cx.events.last_mut() {
                    Some(Event::Data { data, held, .. }) if filled > 0 => {
                        data.extend_from_slice(&rest[..n]);
                        held.merge(more);
                    }
                    _ => cx.events.push(Event::Data {
                        exchange: id,
                        data: rest[..n].to_vec(),
                        held: more,
                    }),
                }
                request.data_sent += n as u64;
                taken += n;
            }
        }
    }
    taken
}

/// The operations that only read, all that is left without the right to print:
/// Get-Job-Attributes, Get-Jobs and Get-Printer-Attributes (RFC 8011, 5.4.15).
const READS: [u16; 3] = [0x0009, 0x000A, 0x000B];

/// client-error-not-authorized (RFC 8011, B.1.4.4).
const NOT_AUTHORIZED: u16 = 0x0403;

/// The operation is whole: rewritten for the printer, or answered here if it is no IPP.
fn operation_read(request: &mut Request, cx: &mut Cx) {
    match ipp::parse(&request.operation) {
        Ok(message) if !cx.printing && !READS.contains(&message.code) => {
            info!(
                operation = format!("{:#06x}", message.code),
                "IPP request refused: printing is not allowed"
            );
            request.answer_ipp(NOT_AUTHORIZED);
        }
        Ok(mut message) => {
            Names {
                real: cx.real,
                host: &request.host,
            }
            .request_to_real(&mut message);
            info!(
                operation = format!("{:#06x}", message.code),
                exchange = request.exchange,
                "IPP request"
            );
            // Grown by the rewriting, it may not fit any more.
            request.operation = match ipp::encode(&message) {
                Ok(operation) if operation.len() <= MAX_OPERATION => operation,
                Ok(_) => {
                    warn!("an IPP operation over {MAX_OPERATION} bytes");
                    request.answer_ipp(TOO_LARGE);
                    return;
                }
                Err(e) => {
                    warn!(error = %format!("{e:#}"), "an IPP request the printer cannot get");
                    request.answer_ipp(VALUE_TOO_LONG);
                    return;
                }
            };
            request.stage = Stage::Deciding;
        }
        Err(e) => {
            warn!(error = %format!("{e:#}"), "IPP request not understood");
            // client-error-bad-request (RFC 8011, B.1.4.1).
            request.answer_ipp(0x0400);
        }
    }
}

/// Send the client the request, if the budget takes it.
fn send_request(request: &mut Request, document: bool, cx: &mut Cx) -> bool {
    let Some(exchange) = request.exchange else {
        return true;
    };
    let Some(held) = cx.hold(request.operation.len() + 64) else {
        return false;
    };
    cx.events.push(Event::Request {
        exchange,
        operation: request.operation.clone(),
        document,
        held,
    });
    request.sent = true;
    true
}

/// The body ended: false if the budget could not take what it sends the client.
fn finish(request: &mut Request, cx: &mut Cx) -> bool {
    match request.stage {
        Stage::Operation => request.answer_ipp(0x0400),
        Stage::Deciding => {
            if !send_request(request, false, cx) {
                return false;
            }
            request.stage = Stage::Discard;
        }
        Stage::Document => {
            if let Some(exchange) = request.exchange {
                cx.events.push(Event::End { exchange });
            }
            request.stage = Stage::Discard;
        }
        Stage::Discard => {}
    }
    true
}

// --- the device -----------------------------------------------------------------------------

struct Device {
    identity: Identity,
    real: Uri,
    /// The printer's scanner, if it has one.
    escl: Option<EsclRoot>,
    printing: bool,
    /// The printer's files its responses named.
    files: Files,
    exchanges: Arc<AtomicU32>,
    /// The printer's bytes waiting for the client's connection hold of it (BUDGET).
    budget: Arc<Semaphore>,
    /// Bytes of the budget the parsing waits for, if it does.
    wanted: usize,
    ids64: bool,
    configuration: u8,
    /// One per interface.
    pipes: Vec<Pipe>,
    events: Vec<Event>,
    /// Packets for the guest besides the answer to the one handled.
    packets: Vec<Vec<u8>>,
}

impl Device {
    fn new(
        identity: Identity,
        real: Uri,
        escl: Option<EsclRoot>,
        printing: bool,
        exchanges: Arc<AtomicU32>,
    ) -> Self {
        let pipes = interfaces(escl.is_some())
            .iter()
            .map(|_| Pipe::new())
            .collect();
        Self {
            identity,
            real,
            escl,
            printing,
            files: Files::default(),
            exchanges,
            budget: Arc::new(Semaphore::new(BUDGET)),
            wanted: 0,
            ids64: false,
            configuration: 0,
            pipes,
            events: Vec::new(),
            packets: Vec::new(),
        }
    }

    /// Whether the guest's packets are read: not while too many bytes wait (MAX_PENDING).
    fn reads(&self) -> bool {
        self.pipes.iter().map(|p| p.pending_bytes).sum::<usize>() < MAX_PENDING
    }

    fn out(&self, kind: u32, id: u64, body: &[u8]) -> Vec<u8> {
        encode(kind, id, self.ids64, body)
    }

    fn scanner(&self) -> bool {
        self.escl.is_some()
    }

    fn describe(&self) -> Vec<Vec<u8>> {
        let mut out = self.endpoints();
        out.push(self.out(packet::DEVICE_CONNECT, 0, &device_connect()));
        out
    }

    /// The device's endpoints, then its interfaces: also what the usb-host sends after a
    /// configuration or alt setting set, before its status (usbredir 0.7,
    /// usb_redir_configuration_status and usb_redir_alt_setting_status).
    fn endpoints(&self) -> Vec<Vec<u8>> {
        vec![
            self.out(packet::EP_INFO, 0, &ep_info(self.scanner())),
            self.out(packet::INTERFACE_INFO, 0, &interface_info(self.scanner())),
        ]
    }

    fn pipe_of(&self, endpoint: u8) -> Option<usize> {
        interfaces(self.scanner())
            .iter()
            .position(|(out, inp)| *out == endpoint || *inp == endpoint)
    }

    /// Reset pipe `pipe`, or all: its transfers not read yet complete as cancelled.
    fn reset(&mut self, pipe: Option<usize>) {
        for n in 0..self.pipes.len() {
            if pipe.is_none_or(|only| only == n) {
                for id in self.pipes[n].reset(&mut self.events) {
                    let cancelled = self.bulk(INTERFACES[n].0, id, status::CANCELLED, &[]);
                    self.packets.push(cancelled);
                }
            }
        }
    }

    /// Read what pipe `n` can, and answer its waiting transfers: those IN first, as what they
    /// take may let the parsing on.
    fn pump(&mut self, n: usize) -> Vec<Vec<u8>> {
        let mut out = self.serve(n);
        let mut completed = Vec::new();
        let mut cx = Cx {
            real: &self.real,
            files: &self.files,
            escl: self.escl.as_ref(),
            printing: self.printing,
            exchanges: &self.exchanges,
            events: &mut self.events,
            budget: &self.budget,
            wanted: &mut self.wanted,
        };
        self.pipes[n].pump(&mut cx, &mut completed);
        let endpoint = INTERFACES[n].0;
        out.extend(
            completed
                .into_iter()
                .map(|(id, length)| self.bulk_written(endpoint, id, length)),
        );
        out.extend(self.serve(n));
        out
    }

    /// The budget has the bytes wanted: every pipe goes on.
    fn budget_freed(&mut self) -> Vec<Vec<u8>> {
        self.wanted = 0;
        (0..self.pipes.len()).flat_map(|n| self.pump(n)).collect()
    }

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
                self.reset(None);
                Vec::new()
            }
            packet::SET_CONFIGURATION => {
                self.reset(None);
                let ok = byte(0) <= 1;
                if ok {
                    self.configuration = byte(0);
                }
                let mut out = if ok { self.endpoints() } else { Vec::new() };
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
                let ok = usize::from(interface) < self.pipes.len() && alt == 0;
                if ok {
                    self.reset(Some(usize::from(interface)));
                }
                let mut out = if ok { self.endpoints() } else { Vec::new() };
                let status = if ok { status::SUCCESS } else { status::STALL };
                out.push(self.out(packet::ALT_SETTING_STATUS, id, &[status, interface, 0]));
                out
            }
            packet::CANCEL_DATA_PACKET => {
                let mut out = Vec::new();
                for (n, (out_ep, in_ep)) in interfaces(self.scanner()).iter().enumerate() {
                    let pipe = &mut self.pipes[n];
                    if let Some(at) = pipe.waiting.iter().position(|(w, _)| *w == id) {
                        pipe.waiting.remove(at);
                        out.push(self.bulk(*in_ep, id, status::CANCELLED, &[]));
                    } else if let Some(at) = pipe.pending.iter().position(|(p, _)| *p == id) {
                        // Not read yet: the guest takes it back.
                        if let Some((_, data)) = pipe.pending.remove(at) {
                            pipe.pending_bytes -= data.len();
                        }
                        out.push(self.bulk(*out_ep, id, status::CANCELLED, &[]));
                    }
                }
                out
            }
            packet::FILTER_REJECT => bail!("the usb-guest's filter rejected the printer"),
            packet::CONTROL_PACKET => vec![self.control(id, &body)],
            packet::BULK_PACKET => {
                if body.len() < 10 {
                    bail!("short usbredir bulk packet");
                }
                let endpoint = body[0];
                let length = usize::from(u16::from_le_bytes([body[2], body[3]]))
                    | usize::from(u16::from_le_bytes([body[8], body[9]])) << 16;
                let Some(n) = self.pipe_of(endpoint).filter(|_| self.configuration == 1) else {
                    return Ok(vec![self.bulk(endpoint, id, status::STALL, &[])]);
                };
                let pipe = &mut self.pipes[n];
                if endpoint & 0x80 == 0 {
                    let data = body[10..].to_vec();
                    pipe.pending_bytes += data.len();
                    pipe.pending.push_back((id, data));
                    self.pump(n)
                } else if pipe.waiting.len() >= MAX_REQUESTS {
                    vec![self.bulk(endpoint, id, status::STALL, &[])]
                } else {
                    pipe.waiting.push_back((id, length));
                    // What it takes may let the next request in (MAX_OUTPUT).
                    self.pump(n)
                }
            }
            other => {
                debug!(kind = other, "usbredir packet ignored");
                Vec::new()
            }
        })
    }

    /// A command of the client: the packets it makes for the guest.
    fn command(&mut self, command: Command) -> Result<Vec<Vec<u8>>> {
        let exchange = command.exchange();
        let Some(n) = self
            .pipes
            .iter_mut()
            .position(|p| p.request_mut(exchange).is_some())
        else {
            debug!(exchange, "IPP answer for no request");
            return Ok(Vec::new());
        };
        let Some(request) = self.pipes[n].request_mut(exchange) else {
            return Ok(Vec::new());
        };
        if request.escl && !matches!(command, Command::Ack { .. }) {
            self.escl_command(n, command);
            return Ok(self.pump(n));
        }
        match command {
            Command::Ack { bytes, .. } => {
                request.data_acked = (request.data_acked + u64::from(bytes)).min(request.data_sent)
            }
            _ if request.response.is_some() || request.answered => {}
            Command::Response {
                http_status,
                body,
                error,
                content_type,
                ..
            } => {
                if !error.is_empty() {
                    warn!(exchange, error, "the printer did not answer");
                    request.unavailable();
                } else if request.fetch {
                    info!(
                        exchange,
                        http_status,
                        bytes = body.len(),
                        "printer file fetched"
                    );
                    // A header value: no control characters (RFC 9110, 5.5).
                    let kind = match content_type.as_str() {
                        "" => "application/octet-stream",
                        kind if kind.chars().any(char::is_control) => "application/octet-stream",
                        kind => kind,
                    };
                    request.response = Some(http_response(
                        &request.host,
                        http_status,
                        Some((kind, &body)),
                    ));
                    request.stage = Stage::Discard;
                } else if http_status == 200 {
                    // `None`: rewritten, the response no longer fits. As it was, it would name
                    // the printer where the guest does not reach it.
                    let body = match ipp::parse(&body) {
                        Ok(mut message) => {
                            Names {
                                real: &self.real,
                                host: &request.host,
                            }
                            .response_to_guest(&mut message, &mut self.files);
                            info!(
                                exchange,
                                status = format!("{:#06x}", message.code),
                                "IPP response"
                            );
                            ipp::encode(&message)
                                .inspect_err(|e| warn!(exchange, error = %format!("{e:#}"), "an IPP response the guest cannot get"))
                                .ok()
                        }
                        Err(e) => {
                            warn!(exchange, error = %format!("{e:#}"), "IPP response not understood: given as it is");
                            Some(body)
                        }
                    };
                    match body {
                        Some(body) => {
                            request.response =
                                Some(http_response(&request.host, 200, Some((IPP_TYPE, &body))));
                            request.stage = Stage::Discard;
                        }
                        None => request.unavailable(),
                    }
                } else {
                    info!(exchange, http_status, "HTTP error of the printer");
                    request.response = Some(http_response(&request.host, http_status, None));
                    request.stage = Stage::Discard;
                }
            }
            Command::Abort { .. } => {
                info!(exchange, "IPP request aborted by the client");
                request.unavailable();
            }
            Command::ResponseHead { .. }
            | Command::ResponseData { .. }
            | Command::ResponseEnd { .. } => {
                debug!(exchange, "a scanner's response to an IPP request: dropped");
            }
        }
        Ok(self.pump(n))
    }

    /// A command of the client for the scanner's request `exchange`, the request in progress
    /// of pipe `n`.
    fn escl_command(&mut self, n: usize, command: Command) {
        let exchange = command.exchange();
        let Some(root) = self.escl.as_ref() else {
            return;
        };
        let pipe = &mut self.pipes[n];
        let Some(request) = current(&mut pipe.phase, exchange) else {
            return;
        };
        let mut stream = request.stream.take();
        let host = request.host.clone();
        let before = request.response.is_some() || request.answered;
        // The client gives up the exchange (Some(false)), or breaks it (Some(true)): then the
        // client is told it ended.
        let mut ended = None;
        match (command, stream.as_mut()) {
            (
                Command::ResponseHead {
                    http_status,
                    content_type,
                    location,
                    length,
                    ..
                },
                None,
            ) if !before => {
                info!(exchange, http_status, length, "eSCL response");
                let (head, started) =
                    escl_head(&host, root, http_status, &content_type, &location, length);
                pipe.output.extend(head);
                stream = Some(started);
            }
            (Command::ResponseData { data, .. }, Some(open)) if !open.ended => {
                if open.drop && !data.is_empty() {
                    // The guest gets none of it: acknowledged at once, so that the client
                    // gets to the end within its window.
                    self.events.push(Event::ResponseAck {
                        exchange,
                        bytes: data.len() as u32,
                    });
                }
                if !pipe.stream_data(exchange, open, &data) {
                    warn!(
                        exchange,
                        "a scanner's response past its length or the window"
                    );
                    ended = Some(true);
                }
            }
            (Command::ResponseEnd { .. }, Some(open)) if !open.ended => {
                if !pipe.stream_end(open) {
                    warn!(exchange, "a scanner's response short of its length");
                    ended = Some(false);
                }
            }
            (Command::Abort { .. }, Some(open)) if !open.ended => {
                info!(exchange, "eSCL response aborted by the client");
                ended = Some(false);
            }
            (Command::Abort { .. }, None) if !before => {
                info!(exchange, "eSCL request aborted by the client");
                ended = Some(false);
            }
            (Command::Response { .. }, None) if !before => {
                warn!(exchange, "an IPP response to an eSCL request");
                ended = Some(true);
            }
            _ => debug!(exchange, "eSCL answer out of turn: dropped"),
        }
        if ended == Some(true) {
            self.events.push(Event::Abort { exchange });
        }
        if ended.is_some() && stream.is_some() {
            // Its head gone, the guest has part of the response.
            pipe.cut(exchange);
            return;
        }
        let Some(request) = current(&mut pipe.phase, exchange) else {
            return;
        };
        match stream {
            Some(stream) => {
                request.answered = true;
                request.stage = Stage::Discard;
                request.stream = Some(stream);
            }
            // No response from the scanner: 503.
            None if ended.is_some() => request.unavailable(),
            None => {}
        }
    }

    /// Answer the waiting bulk IN requests of pipe `n` with the bytes it has to send.
    fn serve(&mut self, n: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let endpoint = INTERFACES[n].1;
        while !self.pipes[n].output.is_empty() {
            let Some((id, length)) = self.pipes[n].waiting.pop_front() else {
                break;
            };
            let take = length.min(self.pipes[n].output.len());
            let data: Vec<u8> = self.pipes[n].output.drain(..take).collect();
            self.pipes[n].read(take, &mut self.events);
            out.push(self.bulk(endpoint, id, status::SUCCESS, &data));
        }
        out
    }

    fn bulk(&self, endpoint: u8, id: u64, status: u8, data: &[u8]) -> Vec<u8> {
        let mut body = bulk_header(endpoint, status, data.len());
        body.extend_from_slice(data);
        self.out(packet::BULK_PACKET, id, &body)
    }

    /// A bulk OUT transfer read whole: its length, no data.
    fn bulk_written(&self, endpoint: u8, id: u64, length: usize) -> Vec<u8> {
        self.out(
            packet::BULK_PACKET,
            id,
            &bulk_header(endpoint, status::SUCCESS, length),
        )
    }

    fn control(&mut self, id: u64, body: &[u8]) -> Vec<u8> {
        let Some(transfer) = ControlTransfer::parse(body) else {
            return self.out(packet::CONTROL_PACKET, id, &short_control_answer(body));
        };
        let ControlTransfer {
            request_type,
            request,
            value,
            index,
            length,
            ..
        } = transfer;
        let answer: Option<Vec<u8>> = if transfer.is_in() {
            self.control_in(request_type, request, value, index)
        } else {
            self.control_out(request_type, request, index)
                .then(Vec::new)
        };
        debug!(
            request_type,
            request,
            value,
            index,
            length,
            ok = answer.is_some(),
            "control transfer"
        );
        self.out(packet::CONTROL_PACKET, id, &transfer.answer(answer))
    }

    fn control_in(&self, request_type: u8, request: u8, value: u16, index: u16) -> Option<Vec<u8>> {
        let identity = &self.identity;
        match (request_type, request) {
            (0x80, 0) => Some(vec![1, 0]), // self-powered
            (0x81 | 0x82, 0) => Some(vec![0, 0]),
            (0x80 | 0x81, 6) => {
                let [kind, which] = value.to_be_bytes();
                let descriptor = match kind {
                    1 => Some(device_descriptor(identity)),
                    2 => Some(configuration_descriptor(identity, self.scanner())),
                    3 => match which {
                        0 => Some(vec![4, 3, 0x09, 0x04]),
                        STRING_MANUFACTURER => Some(string_descriptor(&identity.manufacturer)),
                        STRING_PRODUCT => Some(string_descriptor(&identity.model)),
                        STRING_SERIAL => identity.serial.as_deref().map(string_descriptor),
                        STRING_PRINTER_UUID if !identity.uuid.is_empty() => {
                            Some(string_descriptor(&identity.uuid))
                        }
                        _ => None,
                    },
                    6 => Some(qualifier_descriptor()),
                    0x21 => Some(device_info_descriptor(identity, self.scanner())),
                    _ => None,
                };
                if descriptor.is_none() {
                    debug!(kind, which, "descriptor not given");
                }
                descriptor
            }
            // Printer class, GET_DEVICE_ID: the 1284 device id after its length, big endian,
            // the length's two bytes included. wIndex: the interface in its high byte.
            (0xA1, 0) if usize::from(index >> 8) < self.pipes.len() => {
                let id = identity.device_id.as_bytes();
                let mut d = ((id.len() + 2) as u16).to_be_bytes().to_vec();
                d.extend_from_slice(id);
                Some(d)
            }
            // GET_PORT_STATUS: selected, no error, paper not empty.
            (0xA1, 1) => Some(vec![0x18]),
            _ => None,
        }
    }

    fn control_out(&mut self, request_type: u8, request: u8, index: u16) -> bool {
        match (request_type, request) {
            // CLEAR_FEATURE, SET_FEATURE.
            (0x00..=0x02, 1 | 3) => true,
            // Printer class, SOFT_RESET: of the interface in wIndex's low byte. Recipient
            // interface (0x21), or other (0x23) as Linux's usblp sends it.
            (0x21 | 0x23, 2) => {
                let interface = usize::from(index as u8);
                if interface < self.pipes.len() {
                    self.reset(Some(interface));
                }
                true
            }
            _ => false,
        }
    }
}

/// Play the printer on a usb-redir slot's `stream` until the slot closes: what it asks of the
/// client goes to `events`, the client's answers come in `commands`. `exchanges` numbers the
/// exchanges of all the viewer's printers. Without `printing`, the guest gets the scanner alone:
/// the printer still shows, and refuses its jobs.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    mut stream: UnixStream,
    identity: Identity,
    real: Uri,
    escl: Option<EsclRoot>,
    printing: bool,
    exchanges: Arc<AtomicU32>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: impl Fn(Event),
) -> Result<()> {
    let mut device = Device::new(identity, real, escl, printing, exchanges);
    let budget = device.budget.clone();
    stream.write_all(&hello()).await?;
    let mut buffer = Vec::new();
    let mut chunk = vec![0u8; 256 * 1024];
    let ended = async {
        loop {
            let out = tokio::select! {
                read = stream.read(&mut chunk), if device.reads() => {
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
                Some(command) = commands.recv() => device.command(command)?,
                // The bytes the parsing waits for are back. The permits only tell it: they go
                // back before it takes its own, which would otherwise find too few, and wait
                // again, over and over.
                Ok(()) = async { budget.acquire_many(device.wanted as u32).await.map(drop) }, if device.wanted > 0 => {
                    device.budget_freed()
                }
                // The client went while the guest's packets wait: nothing would read them.
                else => return Ok(()),
            };
            for event in device.events.drain(..) {
                events(event);
            }
            let packets = std::mem::take(&mut device.packets);
            for packet in packets.into_iter().chain(out) {
                stream.write_all(&packet).await?;
            }
        }
    }
    .await;
    // What the client still answers is no longer awaited.
    let mut left = Vec::new();
    device.reset(None);
    left.append(&mut device.events);
    for event in left {
        events(event);
    }
    ended
}

#[cfg(test)]
mod tests {
    use super::ipp::{Attribute, Group, Message, tag};
    use super::*;

    fn request(code: u16, data: &[u8]) -> Vec<u8> {
        ipp::encode(&Message {
            version: (2, 0),
            code,
            request_id: 7,
            groups: vec![Group {
                tag: tag::OPERATION,
                attributes: vec![
                    Attribute::new(tag::CHARSET, "attributes-charset", b"utf-8"),
                    Attribute::new(tag::LANGUAGE, "attributes-natural-language", b"en"),
                    Attribute::new(tag::URI, "printer-uri", b"ipp://localhost:60000/ipp/print"),
                ],
            }],
            data: data.to_vec(),
        })
        .unwrap()
    }

    struct Test {
        pipe: Pipe,
        real: Uri,
        files: Files,
        escl: Option<EsclRoot>,
        printing: bool,
        exchanges: AtomicU32,
        events: Vec<Event>,
        completed: Vec<(u64, usize)>,
        budget: Arc<Semaphore>,
        wanted: usize,
    }

    impl Test {
        fn new() -> Self {
            Self {
                pipe: Pipe::new(),
                real: Uri::parse("ipps://printer.local:443/ipp/print").unwrap(),
                files: Files::default(),
                escl: None,
                printing: true,
                exchanges: AtomicU32::new(1),
                events: Vec::new(),
                completed: Vec::new(),
                budget: Arc::new(Semaphore::new(BUDGET)),
                wanted: 0,
            }
        }

        fn write(&mut self, id: u64, bytes: &[u8]) {
            self.pipe.pending_bytes += bytes.len();
            self.pipe.pending.push_back((id, bytes.to_vec()));
            self.pump();
        }

        fn pump(&mut self) {
            let mut cx = Cx {
                real: &self.real,
                files: &self.files,
                escl: self.escl.as_ref(),
                printing: self.printing,
                exchanges: &self.exchanges,
                events: &mut self.events,
                budget: &self.budget,
                wanted: &mut self.wanted,
            };
            self.pipe.pump(&mut cx, &mut self.completed);
        }

        fn output(&mut self) -> String {
            let out: Vec<u8> = self.pipe.output.drain(..).collect();
            String::from_utf8_lossy(&out).into_owned()
        }

        fn answer(&mut self, exchange: u32, body: Vec<u8>) {
            let request = self.pipe.request_mut(exchange).unwrap();
            request.response = Some(http_response(
                &request.host.clone(),
                200,
                Some((IPP_TYPE, &body)),
            ));
            request.stage = Stage::Discard;
            self.pump();
        }
    }

    /// A chunked request without document, after 100-continue, any split: the client gets it
    /// whole, its URIs rewritten; the response follows the 100.
    #[test]
    fn a_chunked_request_goes_whole_to_the_client() {
        let ipp = request(0x000B, b"");
        let mut wire = b"POST /ipp/print HTTP/1.1\r\nHost: localhost:60000\r\nTransfer-Encoding: chunked\r\nExpect: 100-continue\r\n\r\n".to_vec();
        for part in ipp.chunks(5) {
            wire.extend(format!("{:x}\r\n", part.len()).as_bytes());
            wire.extend(part);
            wire.extend(b"\r\n");
        }
        wire.extend(b"0\r\n\r\n");
        let mut t = Test::new();
        for (i, byte) in wire.iter().enumerate() {
            t.write(i as u64, std::slice::from_ref(byte));
        }
        assert_eq!(t.completed.len(), wire.len());
        let [
            Event::Request {
                exchange: 1,
                operation,
                document: false,
                ..
            },
        ] = t.events.as_slice()
        else {
            panic!("{:?}", t.events);
        };
        let sent = ipp::parse(operation).unwrap();
        assert_eq!(
            sent.groups[0].attributes[2].entries[0].value,
            b"ipps://printer.local:443/ipp/print"
        );
        assert_eq!(t.output(), "HTTP/1.1 100 Continue\r\n\r\n");
        t.answer(1, b"answer".to_vec());
        assert_eq!(
            t.output(),
            "HTTP/1.1 200 OK\r\nServer: localhost:60000\r\nContent-Type: application/ipp\r\nContent-Length: 6\r\n\r\nanswer"
        );
        assert!(t.pipe.input.is_empty());
    }

    /// A document goes within the window, the guest's transfers held meanwhile.
    #[test]
    fn a_document_goes_within_the_window() {
        let document = vec![0x5A; 3 * IPP_WINDOW as usize];
        let ipp = request(0x0002, &document);
        let mut wire = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            ipp.len()
        )
        .into_bytes();
        wire.extend(&ipp);
        let mut t = Test::new();
        for (i, piece) in wire.chunks(256 * 1024).enumerate() {
            t.write(i as u64, piece);
        }
        let sent = |events: &[Event]| -> usize {
            events
                .iter()
                .map(|e| match e {
                    Event::Data { data, .. } => data.len(),
                    _ => 0,
                })
                .sum()
        };
        assert!(matches!(t.events[0], Event::Request { document: true, .. }));
        assert_eq!(sent(&t.events), IPP_WINDOW as usize);
        // Not all transfers read: the guest waits.
        assert!(t.completed.len() < wire.len().div_ceil(256 * 1024));
        let mut acked = 0;
        while acked < document.len() {
            let request = t.pipe.request_mut(1).unwrap();
            request.data_acked = request.data_sent;
            acked = request.data_sent as usize;
            t.pump();
        }
        assert_eq!(sent(&t.events), document.len());
        assert_eq!(t.events.last(), Some(&Event::End { exchange: 1 }));
        assert_eq!(t.completed.len(), wire.len().div_ceil(256 * 1024));
    }

    /// A response before the document's end: the rest is read and dropped, then the response
    /// goes; the next request follows.
    #[test]
    fn an_early_response_drops_the_rest() {
        let ipp = request(0x0002, &vec![1; 2 * IPP_WINDOW as usize]);
        let mut wire = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            ipp.len()
        )
        .into_bytes();
        wire.extend(&ipp);
        wire.extend(b"GET /eSCL HTTP/1.1\r\nHost: localhost\r\n\r\n");
        wire.extend(b"POST /ipp/print HTTP/1.0\r\nContent-Length: 0\r\n\r\n");
        let mut t = Test::new();
        for (i, piece) in wire.chunks(256 * 1024).enumerate() {
            t.write(i as u64, piece);
        }
        t.answer(1, b"refused".to_vec());
        let output = t.output();
        let at = |text: &str| output.find(text).unwrap_or_else(|| panic!("{output}"));
        assert!(at("\r\n\r\nrefused") < at("HTTP/1.1 404 Not Found\r\n"));
        assert!(at("HTTP/1.1 404") < at("HTTP/1.1 505 HTTP Version Not Supported\r\n"));
        assert!(!t.events.iter().any(|e| matches!(e, Event::End { .. })));
    }

    /// A response while the guest still sends the document goes at once, the guest still
    /// writing; the rest of the body is dropped, then the next request is read.
    #[test]
    fn an_early_response_goes_before_the_body_s_end() {
        let ipp = request(0x0002, b"");
        let document = 3 * IPP_WINDOW as usize;
        let mut head = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            ipp.len() + document
        )
        .into_bytes();
        head.extend(&ipp);
        head.extend([0x5A; 1024]);
        let mut t = Test::new();
        t.write(0, &head);
        assert!(matches!(t.events[0], Event::Request { exchange: 1, .. }));
        t.answer(1, b"refused".to_vec());
        assert!(t.output().ends_with("\r\n\r\nrefused"));
        assert_eq!(t.pipe.in_progress(), None);
        // The rest of the document, and the next request.
        let mut rest = vec![0x5A; document - 1024];
        rest.extend(b"GET /x HTTP/1.1\r\nHost: localhost\r\n\r\n");
        for (i, piece) in rest.chunks(256 * 1024).enumerate() {
            t.write(i as u64 + 1, piece);
        }
        assert!(t.output().starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert!(!t.events.iter().any(|e| matches!(e, Event::End { .. })));
        // The client answering late changes nothing.
        assert!(t.pipe.request_mut(1).is_none());
    }

    /// A guest that sends requests without reading the responses is read no further past
    /// MAX_OUTPUT of them; reading them lets it on.
    #[test]
    fn unread_responses_hold_the_guest_back() {
        let get = b"GET /x HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let count = 2 * MAX_OUTPUT / 64;
        let wire: Vec<u8> = get
            .iter()
            .copied()
            .cycle()
            .take(get.len() * count)
            .collect();
        let mut t = Test::new();
        for (i, piece) in wire.chunks(16 * 1024).enumerate() {
            t.write(i as u64, piece);
        }
        let held = t.pipe.output.len();
        assert!(held > MAX_OUTPUT && held < MAX_OUTPUT + 1024, "{held}");
        assert!(t.completed.len() < wire.len().div_ceil(16 * 1024));
        let mut answered = 0;
        while answered < count {
            answered += t.output().matches("404 Not Found").count();
            t.pump();
            assert!(t.pipe.output.len() <= MAX_OUTPUT + 1024);
            if t.pipe.output.is_empty() {
                break;
            }
        }
        assert_eq!(answered, count);
        assert_eq!(t.completed.len(), wire.len().div_ceil(16 * 1024));
    }

    #[test]
    fn framings() {
        use Framed::*;
        assert_eq!(framing(&[], &[]), Body(Framing::Length(0)));
        assert_eq!(framing(&["12"], &[]), Body(Framing::Length(12)));
        assert_eq!(framing(&["12, 12", "12"], &[]), Body(Framing::Length(12)));
        for lengths in [
            &["12", "13"][..],
            &["12, 13"],
            &["-1"],
            &["+1"],
            &["1 2"],
            &[""],
            &["0x10"],
        ] {
            assert_eq!(framing(lengths, &[]), Invalid, "{lengths:?}");
        }
        assert_eq!(framing(&["99999999999999999999999"], &[]), Invalid);
        assert_eq!(framing(&[], &["Chunked"]), Body(Framing::ChunkSize));
        assert_eq!(framing(&[], &["gzip", "chunked"]), NotImplemented);
        assert_eq!(framing(&[], &["chunked, gzip"]), Invalid);
        assert_eq!(framing(&[], &["chunked, chunked"]), Invalid);
        assert_eq!(framing(&[], &["gzip"]), Invalid);
        assert_eq!(framing(&["5"], &["chunked"]), Invalid);
        assert_eq!(chunk_size(b"1a"), Some(26));
        assert_eq!(chunk_size(b"1A ; name=\"v\""), Some(26));
        for line in [
            &b""[..],
            b"x",
            b"1 a",
            b" 1",
            b"1x",
            b"fffffffffffffffffffff",
        ] {
            assert_eq!(chunk_size(line), None, "{line:?}");
        }
    }

    /// A request whose framing cannot be read is answered 400, and what follows is dropped,
    /// the transfers completed, until the guest resets the interface.
    #[test]
    fn a_framing_error_waits_for_a_reset() {
        let cases: [&[u8]; 4] = [
            b"POST /ipp/print HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\n",
            b"POST /ipp/print HTTP/1.1\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"POST /ipp/print HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nabcdeXY",
            b"POST /ipp/print HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
        ];
        for case in cases {
            let mut t = Test::new();
            t.write(0, case);
            t.write(1, b"GET /x HTTP/1.1\r\n\r\n");
            let out = t.output();
            assert!(
                out.starts_with("HTTP/1.1 400 Bad Request\r\n")
                    && out.contains("Connection: close"),
                "{out}"
            );
            assert_eq!(out.matches("HTTP/1.1").count(), 1, "{out}");
            assert_eq!(t.completed.len(), 2);
            let _ = t.pipe.reset(&mut t.events);
            t.write(2, b"GET /x HTTP/1.1\r\n\r\n");
            assert!(t.output().starts_with("HTTP/1.1 404"));
        }
    }

    /// A document cut by a framing error: the client's exchange ends.
    #[test]
    fn a_framing_error_aborts_the_exchange() {
        let ipp = request(0x0002, &[0x5A; 64]);
        let mut wire = b"POST /ipp/print HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        wire.extend(format!("{:x}\r\n", ipp.len()).as_bytes());
        wire.extend(&ipp);
        wire.extend(b"!!");
        let mut t = Test::new();
        t.write(0, &wire);
        assert!(matches!(t.events[0], Event::Request { document: true, .. }));
        assert_eq!(t.events.last(), Some(&Event::Abort { exchange: 1 }));
        assert!(t.output().starts_with("HTTP/1.1 400"));
    }

    /// Other transfer codings than chunked are not implemented: 501, the body read through.
    #[test]
    fn a_transfer_coding_is_not_implemented() {
        let mut t = Test::new();
        t.write(
            0,
            b"POST /ipp/print HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\n\r\n3\r\nabc\r\n0\r\nX-T: 1\r\n\r\nGET /x HTTP/1.1\r\n\r\n",
        );
        let out = t.output();
        assert!(out.starts_with("HTTP/1.1 501 Not Implemented\r\n"), "{out}");
        assert!(out.contains("HTTP/1.1 404"), "{out}");
        assert!(t.events.is_empty());
    }

    /// Lines are bounded whether they come whole or in pieces; up to the bound, a head comes
    /// in any number of transfers.
    #[test]
    fn lines_are_bounded() {
        let mut long = b"GET /x HTTP/1.1\r\nX: ".to_vec();
        long.resize(MAX_HEAD - 8, b'a');
        long.extend(b"\r\n\r\n");
        let mut t = Test::new();
        for (i, piece) in long.chunks(1000).enumerate() {
            t.write(i as u64, piece);
        }
        assert!(t.output().starts_with("HTTP/1.1 404"));

        let mut over = b"GET /x HTTP/1.1\r\nX: ".to_vec();
        over.resize(MAX_HEAD + 8, b'a');
        over.extend(b"\r\n\r\n");
        let mut t = Test::new();
        t.write(0, &over);
        assert!(t.output().starts_with("HTTP/1.1 400"));

        let mut chunk =
            b"POST /ipp/print HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1;".to_vec();
        chunk.resize(chunk.len() + MAX_LINE, b'a');
        let mut t = Test::new();
        for (i, piece) in chunk.chunks(1000).enumerate() {
            t.write(i as u64, piece);
        }
        assert!(t.output().starts_with("HTTP/1.1 400"));
        assert_eq!(t.completed.len(), chunk.len().div_ceil(1000));
    }

    /// The guest resets the interface while the client answers: the client is told.
    #[test]
    fn a_reset_aborts_the_exchange() {
        let ipp = request(0x000B, b"");
        let mut wire = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            ipp.len()
        )
        .into_bytes();
        wire.extend(&ipp);
        let mut t = Test::new();
        t.write(0, &wire);
        let _ = t.pipe.reset(&mut t.events);
        assert_eq!(t.events.last(), Some(&Event::Abort { exchange: 1 }));
    }

    /// A file the printer names in a response: the guest gets its URL at its host, fetches
    /// it there (in absolute form too), and the client is asked for the real URL. Other paths
    /// stay unknown.
    #[test]
    fn the_printer_s_files_are_fetched() {
        let identity = Identity::new("MFG:Brother;MDL:DCP;", "").unwrap();
        let real = Uri::parse("ipps://10.0.0.5:443/ipp/print").unwrap();
        let mut device = Device::new(identity, real, None, true, Arc::new(AtomicU32::new(1)));
        device.configuration = 1;
        let send = |device: &mut Device, wire: &[u8]| {
            device.pipes[0].pending.push_back((0, wire.to_vec()));
            device.pipes[0].pending_bytes += wire.len();
            device.pump(0);
        };
        let ipp = request(0x000B, b"");
        let mut wire = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: localhost:60000\r\nContent-Length: {}\r\n\r\n",
            ipp.len()
        )
        .into_bytes();
        wire.extend(&ipp);
        send(&mut device, &wire);
        let response = ipp::encode(&Message {
            version: (2, 0),
            code: 0,
            request_id: 7,
            groups: vec![Group {
                tag: tag::PRINTER,
                attributes: vec![Attribute::new(
                    tag::URI,
                    "printer-strings-uri",
                    b"https://10.0.0.5/ipp/strings/fr.txt",
                )],
            }],
            data: Vec::new(),
        })
        .unwrap();
        device
            .command(Command::Response {
                exchange: 1,
                http_status: 200,
                body: response,
                error: String::new(),
                content_type: String::new(),
            })
            .unwrap();
        let out: Vec<u8> = device.pipes[0].output.drain(..).collect();
        let answer =
            ipp::parse(&out[out.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4..]).unwrap();
        assert_eq!(
            answer.groups[0].attributes[0].entries[0].value,
            b"http://localhost:60000/ipp/strings/fr.txt"
        );

        send(
            &mut device,
            b"GET http://localhost:60000/ipp/strings/fr.txt HTTP/1.1\r\nHost: localhost:60000\r\n\r\n",
        );
        assert_eq!(
            device.events.last(),
            Some(&Event::Fetch {
                exchange: 2,
                uri: "https://10.0.0.5/ipp/strings/fr.txt".into(),
                held: Held::default(),
            })
        );
        device
            .command(Command::Response {
                exchange: 2,
                http_status: 200,
                body: b"\"a\" = \"b\";".to_vec(),
                error: String::new(),
                content_type: "text/strings\r\nX: y".into(),
            })
            .unwrap();
        let out: Vec<u8> = device.pipes[0].output.drain(..).collect();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "HTTP/1.1 200 OK\r\nServer: localhost:60000\r\nContent-Type: application/octet-stream\r\nContent-Length: 10\r\n\r\n\"a\" = \"b\";"
        );

        send(
            &mut device,
            b"GET /ipp/strings/en.txt HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        let out: Vec<u8> = device.pipes[0].output.drain(..).collect();
        assert!(out.starts_with(b"HTTP/1.1 404 Not Found\r\n"));
        assert_eq!(device.events.len(), 2);
    }

    /// A guest sending more than the client takes is no longer read, instead of losing its
    /// printer; it is read again as the client takes the document.
    #[test]
    fn a_slow_client_holds_the_guest_back() {
        let identity = Identity::new("MFG:HP;MDL:X;", "").unwrap();
        let real = Uri::parse("ipp://printer.local/ipp/print").unwrap();
        let mut device = Device::new(identity, real, None, true, Arc::new(AtomicU32::new(1)));
        device.configuration = 1;
        let document = 40usize << 20;
        let ipp = request(0x0002, b"");
        let mut head = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            ipp.len() + document
        )
        .into_bytes();
        head.extend(&ipp);
        let mut transfers = vec![head];
        transfers.extend((0..40).map(|_| vec![0x5A; 1 << 20]));
        for (id, data) in transfers.into_iter().enumerate() {
            device.pipes[0].pending_bytes += data.len();
            device.pipes[0].pending.push_back((id as u64, data));
            device.pump(0);
        }
        assert!(!device.reads(), "over MAX_PENDING waiting");
        let mut acks = 0;
        while !device.reads() {
            // The client's connection takes what was sent.
            device.events.clear();
            device
                .command(Command::Ack {
                    exchange: 1,
                    bytes: IPP_WINDOW,
                })
                .unwrap();
            acks += 1;
            assert!(acks < 40);
        }
        assert!(device.pipes[0].pending_bytes < MAX_PENDING);
    }

    /// The requests the client's connection did not take yet hold the budget: past it, the
    /// guest is read no further, whatever the client acknowledged, even across resets; taken,
    /// it goes on.
    #[test]
    fn a_slow_connection_holds_the_guest_back() {
        let identity = Identity::new("MFG:HP;MDL:X;", "").unwrap();
        let real = Uri::parse("ipp://printer.local/ipp/print").unwrap();
        let mut device = Device::new(identity, real, None, true, Arc::new(AtomicU32::new(1)));
        device.configuration = 1;
        let sent = |device: &Device| -> usize {
            device
                .events
                .iter()
                .map(|e| match e {
                    Event::Data { data, .. } => data.len(),
                    Event::Request { operation, .. } => operation.len(),
                    _ => 0,
                })
                .sum()
        };
        let ipp = request(0x0002, b"");
        let mut head = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            ipp.len() + (8 << 20)
        )
        .into_bytes();
        head.extend(&ipp);
        // Each round: a document, acknowledged by the client as it comes, then a reset.
        for round in 0..4 {
            device.pipes[0].pending_bytes += head.len();
            device.pipes[0].pending.push_back((0, head.clone()));
            device.pump(0);
            for id in 1..=8 {
                device.pipes[0].pending_bytes += 1 << 20;
                device.pipes[0].pending.push_back((id, vec![0x5A; 1 << 20]));
                device.pump(0);
                let exchange = round + 1;
                device
                    .command(Command::Ack {
                        exchange,
                        bytes: IPP_WINDOW,
                    })
                    .unwrap();
            }
            device.reset(Some(0));
            device.packets.clear();
        }
        assert!(sent(&device) <= BUDGET, "{} bytes held", sent(&device));
        assert!(device.wanted > 0);
        assert!(device.budget.available_permits() < device.wanted);
        // The connection takes them: the guest is read on.
        device.events.clear();
        let mut wire = head.clone();
        wire.extend([0x5A; 1024]);
        device.pipes[0].pending_bytes += wire.len();
        device.pipes[0].pending.push_back((0, wire));
        device.budget_freed();
        assert!(matches!(device.events[0], Event::Request { .. }));
        assert!(matches!(device.events[1], Event::Data { .. }));
    }

    /// A request that waits for more than half of the budget goes once the connection took the
    /// one before.
    #[tokio::test]
    async fn a_large_request_waits_for_its_turn() {
        // An operation of 3 MiB: more than half of BUDGET.
        let mut operation = request(0x000B, b"");
        operation.pop();
        while operation.len() < 3 << 20 {
            operation.extend([tag::KEYWORD, 0, 1, b'x', 0xF0, 0]);
            operation.extend([b'y'; 0xF000]);
        }
        operation.push(tag::END);
        let head = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            operation.len()
        );
        let wire = [head.as_bytes(), &operation].concat();

        let (ours, mut guest) = UnixStream::pair().unwrap();
        let (events_tx, mut events) = mpsc::unbounded_channel();
        let (_commands, commands_rx) = mpsc::unbounded_channel();
        let printer = tokio::spawn(run(
            ours,
            Identity::new("MFG:HP;MDL:X;", "").unwrap(),
            Uri::parse("ipp://printer.local/ipp/print").unwrap(),
            None,
            true,
            Arc::new(AtomicU32::new(1)),
            commands_rx,
            move |event| {
                let _ = events_tx.send(event);
            },
        ));
        let (mut from_printer, mut to_printer) = guest.split();
        let writes = async {
            let configuration = encode(packet::SET_CONFIGURATION, 0, false, &[1]);
            to_printer.write_all(&configuration).await.unwrap();
            for (endpoint, _) in [INTERFACES[0], INTERFACES[1]] {
                let mut body = bulk_header(endpoint, status::SUCCESS, wire.len());
                body.extend_from_slice(&wire);
                let bulk = encode(packet::BULK_PACKET, 1, false, &body);
                to_printer.write_all(&bulk).await.unwrap();
            }
        };
        let reads = async {
            let mut answers = vec![0; 4096];
            while from_printer.read(&mut answers).await.unwrap() > 0 {}
        };
        let requests = async {
            let first = events.recv().await.unwrap();
            assert!(matches!(first, Event::Request { .. }), "{first:?}");
            let early =
                tokio::time::timeout(std::time::Duration::from_millis(200), events.recv()).await;
            assert!(early.is_err(), "over the budget: {early:?}");
            // The connection took it.
            drop(first);
            let second =
                tokio::time::timeout(std::time::Duration::from_secs(10), events.recv()).await;
            assert!(
                matches!(second, Ok(Some(Event::Request { .. }))),
                "{second:?}"
            );
        };
        tokio::select! {
            ((), ()) = async { tokio::join!(writes, requests) } => {}
            () = reads => panic!("the printer went away"),
        }
        printer.abort();
    }

    /// Bytes taken from the front, and searches as more come, whatever the pieces.
    #[test]
    fn the_input_in_pieces() {
        let mut input = Input::default();
        for byte in b"ab\r\ncd\r" {
            input.extend(&[*byte]);
            assert_eq!(input.find(b"\r\n\r\n"), None);
        }
        // Another search looks from the start.
        assert_eq!(input.find(b"\r\n"), Some(2));
        input.extend(b"\n\r\nrest");
        assert_eq!(input.find(b"\r\n\r\n"), Some(6));
        input.take(4);
        assert_eq!(&input[..], b"cd\r\n\r\nrest");
        assert_eq!(input.find(b"\r\n\r\n"), Some(2));
        input.take(6);
        assert_eq!(&input[..], b"rest");
        input.take(4);
        assert!(input.is_empty() && input.bytes.is_empty());
    }

    /// The parsing takes a time in proportion to the bytes: a guest that cuts its requests
    /// small does not hold the server's thread.
    #[test]
    fn small_pieces_are_parsed_in_linear_time() {
        let started = std::time::Instant::now();
        // An operation of 1 MiB, of the smallest attributes, in chunks of one byte, in one
        // transfer.
        let mut operation = request(0x000B, b"");
        operation.pop();
        while operation.len() < 1 << 20 {
            operation.extend([tag::KEYWORD, 0, 1, b'x', 0, 0]);
        }
        operation.push(tag::END);
        let mut wire =
            b"POST /ipp/print HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n"
                .to_vec();
        for byte in &operation {
            wire.extend(b"1\r\n");
            wire.push(*byte);
            wire.extend(b"\r\n");
        }
        wire.extend(b"0\r\n\r\n");
        let mut t = Test::new();
        t.write(0, &wire);
        assert!(matches!(
            t.events[0],
            Event::Request {
                document: false,
                ..
            }
        ));
        // A head of 60 KiB, a byte per transfer.
        let mut t = Test::new();
        let head = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "x".repeat(60 * 1024));
        for byte in head.as_bytes() {
            t.write(0, std::slice::from_ref(byte));
        }
        assert!(!t.output().is_empty());
        // Tens of seconds at least otherwise, in a debug build.
        let elapsed = started.elapsed();
        assert!(elapsed < std::time::Duration::from_secs(10), "{elapsed:?}");
    }

    /// A document in chunks of one byte goes in whole pieces, which hold all their bytes.
    #[test]
    fn a_document_in_small_chunks_goes_in_pieces() {
        let operation = request(0x0002, b"");
        let document: Vec<u8> = (0..DATA_PIECE + 1000).map(|i| i as u8).collect();
        let mut wire =
            b"POST /ipp/print HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n"
                .to_vec();
        wire.extend(format!("{:x}\r\n", operation.len()).as_bytes());
        wire.extend(&operation);
        wire.extend(b"\r\n");
        for byte in &document {
            wire.extend([b'1', b'\r', b'\n', *byte, b'\r', b'\n']);
        }
        wire.extend(b"0\r\n\r\n");
        let mut t = Test::new();
        t.write(0, &wire);
        let pieces: Vec<(&[u8], usize)> = t
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Data { data, held, .. } => {
                    Some((&data[..], held.0.as_ref().unwrap().num_permits()))
                }
                _ => None,
            })
            .collect();
        let expected = [
            (&document[..DATA_PIECE], DATA_PIECE),
            (&document[DATA_PIECE..], 1000),
        ];
        assert!(pieces == expected, "{} pieces", pieces.len());
        assert!(matches!(t.events.last(), Some(Event::End { .. })));
    }

    /// Each document piece goes in one data channel message, whatever its exchange.
    #[test]
    fn a_document_piece_is_one_message() {
        use qdw_protocol::v1::{IppRequestData, ipp_message};
        let message = qdw_protocol::v1::IppMessage {
            message: Some(ipp_message::Message::RequestData(IppRequestData {
                exchange: u32::MAX,
                data: vec![0; DATA_PIECE],
            })),
        };
        assert_eq!(qdw_protocol::fragment::encode(&message).len(), 1);
    }

    /// Without the right to print, the guest reads what the printer is, and every other
    /// operation is refused here: the client gets none of it.
    #[test]
    fn no_job_goes_without_the_right_to_print() {
        for code in (0..=0x0040).chain([0x4001, 0x4002, 0x401B]) {
            let mut test = Test::new();
            test.printing = false;
            let body = request(code, b"%PDF");
            let mut wire = format!(
                "POST /ipp/print HTTP/1.1\r\nHost: localhost:60000\r\n\
                 Content-Type: application/ipp\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .into_bytes();
            wire.extend(body);
            test.write(1, &wire);
            if [0x0009, 0x000A, 0x000B].contains(&code) {
                assert!(
                    matches!(test.events[0], Event::Request { .. }),
                    "{code:#06x}"
                );
            } else {
                assert!(test.events.is_empty(), "{code:#06x}: {:?}", test.events);
                let out: Vec<u8> = test.pipe.output.drain(..).collect();
                let at = find(&out, b"\r\n\r\n").unwrap() + 4;
                assert_eq!(ipp::parse(&out[at..]).unwrap().code, NOT_AUTHORIZED);
            }
        }
    }

    /// An operation the client could not take is answered here, too large.
    #[test]
    fn a_too_large_operation_is_answered_here() {
        let mut attributes = vec![
            Attribute::new(tag::CHARSET, "attributes-charset", b"utf-8"),
            Attribute::new(tag::LANGUAGE, "attributes-natural-language", b"en"),
        ];
        let value = vec![b'x'; 60_000];
        while (attributes.len() - 2) * value.len() <= MAX_OPERATION {
            attributes.push(Attribute::new(0x41, "job-name", &value));
        }
        let ipp = ipp::encode(&Message {
            version: (2, 0),
            code: 0x0002,
            request_id: 9,
            groups: vec![Group {
                tag: tag::OPERATION,
                attributes,
            }],
            data: Vec::new(),
        })
        .unwrap();
        let mut wire = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            ipp.len()
        )
        .into_bytes();
        wire.extend(&ipp);
        let mut t = Test::new();
        for (i, piece) in wire.chunks(1 << 20).enumerate() {
            t.write(i as u64, piece);
        }
        assert!(t.events.is_empty());
        let out = t.output();
        let body = &out.as_bytes()[out.find("\r\n\r\n").unwrap() + 4..];
        let answer = ipp::parse(body).unwrap();
        assert_eq!((answer.code, answer.request_id), (TOO_LARGE, 9));
    }

    /// A value that no longer fits its length once rewritten: the request is answered here, its
    /// document dropped, and the next request of the pipe goes to the client.
    #[test]
    fn a_value_grown_too_long_is_answered_here() {
        let post = |ipp: &[u8]| {
            let mut wire = format!(
                "POST /ipp/print HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
                ipp.len()
            )
            .into_bytes();
            wire.extend(ipp);
            wire
        };
        // Its real URI is longer than the guest's.
        let uri = format!("{:a<65535}", "ipp://a/ipp/print/");
        let ipp = ipp::encode(&Message {
            version: (2, 0),
            code: 0x0002,
            request_id: 9,
            groups: vec![Group {
                tag: tag::OPERATION,
                attributes: vec![Attribute::new(tag::URI, "printer-uri", uri.as_bytes())],
            }],
            data: vec![0x5A; 100_000],
        })
        .unwrap();
        let mut t = Test::new();
        t.write(0, &post(&ipp));
        assert!(t.events.is_empty());
        let out = t.output();
        let body = &out.as_bytes()[out.find("\r\n\r\n").unwrap() + 4..];
        let answer = ipp::parse(body).unwrap();
        assert_eq!((answer.code, answer.request_id), (VALUE_TOO_LONG, 9));

        t.write(1, &post(&request(0x000B, b"")));
        // The refused one had its number.
        assert!(
            matches!(t.events.as_slice(), [Event::Request { exchange: 2, .. }]),
            "{:?}",
            t.events
        );
    }

    /// A response whose value no longer fits once rewritten: the guest is told the printer is
    /// unavailable, and its next request goes to the client.
    #[test]
    fn a_response_grown_too_long_is_not_given() {
        let identity = Identity::new("MFG:HP;MDL:X;", "").unwrap();
        let real = Uri::parse("ipp://p/ipp/print").unwrap();
        let mut device = Device::new(identity, real, None, true, Arc::new(AtomicU32::new(1)));
        device.configuration = 1;
        let ipp = request(0x000B, b"");
        let mut wire = format!(
            "POST /ipp/print HTTP/1.1\r\nHost: localhost:60000\r\nContent-Length: {}\r\n\r\n",
            ipp.len()
        )
        .into_bytes();
        wire.extend(&ipp);
        send(&mut device, 0, &wire);
        let uri = format!("{:a<65535}", "ipp://p/ipp/print/");
        let body = ipp::encode(&Message {
            version: (2, 0),
            code: 0,
            request_id: 7,
            groups: vec![Group {
                tag: tag::PRINTER,
                attributes: vec![Attribute::new(
                    tag::URI,
                    "printer-more-info",
                    uri.as_bytes(),
                )],
            }],
            data: Vec::new(),
        })
        .unwrap();
        device
            .command(Command::Response {
                exchange: 1,
                http_status: 200,
                body,
                error: String::new(),
                content_type: String::new(),
            })
            .unwrap();
        let out: Vec<u8> = device.pipes[0].output.drain(..).collect();
        let head = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let answer = ipp::parse(&out[head + 4..]).unwrap();
        assert_eq!(
            (answer.code, answer.request_id),
            (ipp::SERVICE_UNAVAILABLE, 7)
        );

        send(&mut device, 0, &wire);
        assert!(matches!(
            device.events.last(),
            Some(Event::Request { exchange: 2, .. })
        ));
    }

    #[test]
    fn origin_forms() {
        assert_eq!(origin_form("/ipp/print"), "/ipp/print");
        assert_eq!(origin_form("http://localhost:60000/a?b"), "/a?b");
        assert_eq!(origin_form("http://localhost?b"), "/?b");
        assert_eq!(origin_form("http://localhost"), "/");
        assert_eq!(origin_form("/x?y=http://z"), "/x?y=http://z");
    }

    #[test]
    fn identities() {
        let id = Identity::new(
            "MFG:HP;MDL:OfficeJet Pro 9010 series;SN:TH1;",
            "urn:uuid:4f8b5e1a-1c2d-4e3f-8a9b-0c1d2e3f4a5b",
        )
        .unwrap();
        assert_eq!(
            id.serial.as_deref(),
            Some("4F8B5E1A1C2D4E3F8A9B0C1D2E3F4A5B")
        );
        assert_eq!(id.device_id, "MFG:HP;MDL:OfficeJet Pro 9010 series;");
        assert_eq!(Identity::new("MFG:HP;MDL:X;", "").unwrap().serial, None);
        assert!(Identity::new("MDL:X;", "").is_err());
    }

    /// A printer with a scanner, configured.
    fn scanner() -> Device {
        let identity = Identity::new("MFG:HP;MDL:OfficeJet Pro 9010;", "").unwrap();
        let real = Uri::parse("ipp://10.0.0.5/ipp/print").unwrap();
        let escl = EsclRoot::parse("http://10.0.0.5:80/eSCL").unwrap();
        let mut device = Device::new(
            identity,
            real,
            Some(escl),
            true,
            Arc::new(AtomicU32::new(1)),
        );
        device.configuration = 1;
        device
    }

    /// The guest writes `wire` on interface `n`.
    fn send(device: &mut Device, n: usize, wire: &[u8]) {
        device.pipes[n].pending.push_back((0, wire.to_vec()));
        device.pipes[n].pending_bytes += wire.len();
        device.pump(n);
    }

    /// The guest reads up to `length` bytes on interface `n`, as a bulk IN transfer.
    fn receive(device: &mut Device, n: usize, length: usize) -> String {
        device.pipes[n].waiting.push_back((9, length));
        let packets = device.pump(n);
        let mut out = String::new();
        for packet in packets {
            // The usbredir header (16 bytes, 64-bit ids off: 12), then the bulk header (10).
            out.push_str(&String::from_utf8_lossy(&packet[12 + 10..]));
        }
        out
    }

    fn head(
        exchange: u32,
        status: u32,
        kind: &str,
        location: &str,
        length: Option<u64>,
    ) -> Command {
        Command::ResponseHead {
            exchange,
            http_status: status,
            content_type: kind.into(),
            location: location.into(),
            length,
        }
    }

    fn data(exchange: u32, bytes: &[u8]) -> Command {
        Command::ResponseData {
            exchange,
            data: bytes.to_vec(),
        }
    }

    /// The scanner shows in the descriptors: Scan besides Print, three interfaces; a printer
    /// alone keeps Print and two.
    #[test]
    fn a_scanner_shows_in_the_descriptors() {
        let identity = Identity::new("MFG:HP;MDL:X;", "").unwrap();
        assert_eq!(device_info_descriptor(&identity, true)[6..8], [0x03, 0x00]);
        assert_eq!(device_info_descriptor(&identity, false)[6..8], [0x01, 0x00]);
        let with = configuration_descriptor(&identity, true);
        let without = configuration_descriptor(&identity, false);
        assert_eq!((with[4], without[4]), (3, 2));
        assert_eq!(
            usize::from(u16::from_le_bytes([with[2], with[3]])),
            with.len()
        );
        assert_eq!(with.len(), 9 + 3 * (9 + 10 + 2 * 7));
        assert_eq!(interface_info(true)[0], 3);
        assert_eq!(scanner().pipes.len(), 3);
    }

    /// A GET under /eSCL goes to the client; the response streams to the guest, its Location
    /// at the guest's host, and is acknowledged as the guest reads it.
    #[test]
    fn a_scan_request_goes_to_the_scanner() {
        let mut device = scanner();
        send(
            &mut device,
            2,
            b"GET /eSCL/ScanJobs/a1/NextDocument?x=1 HTTP/1.1\r\nHost: localhost:60000\r\n\r\n",
        );
        assert_eq!(
            std::mem::take(&mut device.events),
            [Event::HttpRequest {
                exchange: 1,
                method: "GET".into(),
                path: "/ScanJobs/a1/NextDocument".into(),
                query: "x=1".into(),
                content_type: String::new(),
                body: false,
                held: Held::default(),
            }]
        );
        device
            .command(head(
                1,
                201,
                "image/jpeg",
                "http://10.0.0.5:80/eSCL/ScanJobs/a1",
                Some(6),
            ))
            .unwrap();
        device.command(data(1, b"abc")).unwrap();
        assert_eq!(
            receive(&mut device, 2, 4096),
            "HTTP/1.1 201 Created\r\nServer: localhost:60000\r\nContent-Type: image/jpeg\r\nLocation: http://localhost:60000/eSCL/ScanJobs/a1\r\nContent-Length: 6\r\n\r\nabc"
        );
        assert_eq!(
            std::mem::take(&mut device.events),
            [Event::ResponseAck {
                exchange: 1,
                bytes: 3
            }]
        );
        device.command(data(1, b"def")).unwrap();
        device
            .command(Command::ResponseEnd { exchange: 1 })
            .unwrap();
        // Read in part: acknowledged once read whole.
        assert_eq!(receive(&mut device, 2, 2), "de");
        assert!(device.events.is_empty());
        assert_eq!(receive(&mut device, 2, 2), "f");
        assert_eq!(
            std::mem::take(&mut device.events),
            [Event::ResponseAck {
                exchange: 1,
                bytes: 3
            }]
        );
        assert!(matches!(device.pipes[2].phase, Phase::Head));
    }

    /// A POST's body goes within the window; a response without length goes chunked; the next
    /// request waits for its end.
    #[test]
    fn a_scan_job_is_posted() {
        let mut device = scanner();
        let settings = "<scan:ScanSettings/>";
        let mut wire = format!(
            "POST /eSCL/ScanJobs HTTP/1.1\r\nHost: localhost\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\r\n{settings}",
            settings.len()
        )
        .into_bytes();
        wire.extend(b"GET /eSCL/ScannerStatus HTTP/1.1\r\nHost: localhost\r\n\r\n");
        send(&mut device, 0, &wire);
        let events = std::mem::take(&mut device.events);
        assert_eq!(
            events,
            [
                Event::HttpRequest {
                    exchange: 1,
                    method: "POST".into(),
                    path: "/ScanJobs".into(),
                    query: String::new(),
                    content_type: "text/xml".into(),
                    body: true,
                    held: Held::default(),
                },
                Event::Data {
                    exchange: 1,
                    data: settings.as_bytes().to_vec(),
                    held: Held::default(),
                },
                Event::End { exchange: 1 },
            ]
        );
        device.command(head(1, 200, "text/xml", "", None)).unwrap();
        device.command(data(1, b"<a/>")).unwrap();
        // The next request is not read yet.
        assert!(device.events.is_empty());
        device
            .command(Command::ResponseEnd { exchange: 1 })
            .unwrap();
        assert!(matches!(
            device.events.as_slice(),
            [Event::HttpRequest { exchange: 2, .. }]
        ));
        assert_eq!(
            receive(&mut device, 0, 4096),
            "HTTP/1.1 200 OK\r\nServer: localhost\r\nContent-Type: text/xml\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n<a/>\r\n0\r\n\r\n"
        );
    }

    /// The client's header values cannot end their line; a status out of range is 502.
    #[test]
    fn a_scanner_s_head_is_checked() {
        let root = EsclRoot::parse("http://scanner/eSCL").unwrap();
        let (head, stream) = escl_head(
            "localhost",
            &root,
            200,
            "text/xml\r\nX: y",
            "/eSCL/1\r\nX: y",
            Some(0),
        );
        assert_eq!(
            String::from_utf8(head).unwrap(),
            "HTTP/1.1 200 OK\r\nServer: localhost\r\nContent-Length: 0\r\n\r\n"
        );
        assert_eq!(stream.left, Some(0));
        for status in [100, 600, 0] {
            let (head, stream) = escl_head("localhost", &root, status, "", "", Some(5));
            assert!(head.starts_with(b"HTTP/1.1 502 Bad Gateway\r\n"));
            assert!(stream.drop);
        }
        let (head, stream) = escl_head("localhost", &root, 204, "", "", None);
        assert_eq!(
            String::from_utf8(head).unwrap(),
            "HTTP/1.1 204 No Content\r\nServer: localhost\r\n\r\n"
        );
        assert!(stream.drop);
    }

    /// The client gives up before the head: 503; past the window or the length: the client is
    /// told, and the guest's interface is cut until it resets.
    #[test]
    fn a_scanner_s_response_ends_early() {
        let mut device = scanner();
        let get = b"GET /eSCL/ScannerStatus HTTP/1.1\r\nHost: localhost\r\n\r\n";
        send(&mut device, 0, get);
        device.command(Command::Abort { exchange: 1 }).unwrap();
        assert!(receive(&mut device, 0, 4096).starts_with("HTTP/1.1 503 Service Unavailable\r\n"));
        device.events.clear();

        send(&mut device, 0, get);
        device.events.clear();
        device.command(head(2, 200, "", "", Some(4))).unwrap();
        device.command(data(2, b"12345")).unwrap();
        assert_eq!(device.events, [Event::Abort { exchange: 2 }]);
        assert!(matches!(device.pipes[0].phase, Phase::Broken));
        device.reset(Some(0));
        device.events.clear();

        send(&mut device, 0, get);
        device.events.clear();
        device.command(head(3, 200, "", "", None)).unwrap();
        let piece = vec![0; MAX_CHUNK];
        let pieces = IPP_WINDOW as usize / MAX_CHUNK;
        for _ in 0..pieces {
            device.command(data(3, &piece)).unwrap();
        }
        assert!(device.events.is_empty());
        device.command(data(3, &piece)).unwrap();
        assert_eq!(device.events, [Event::Abort { exchange: 3 }]);
        device.reset(Some(0));
        device.events.clear();

        // Short of its length: the client ended it, nothing to tell it.
        send(&mut device, 0, get);
        device.events.clear();
        device.command(head(4, 200, "", "", Some(4))).unwrap();
        device
            .command(Command::ResponseEnd { exchange: 4 })
            .unwrap();
        assert!(device.events.is_empty());
        assert!(matches!(device.pipes[0].phase, Phase::Broken));
    }

    /// A response without body to the guest: what the client sends of one is dropped.
    #[test]
    fn a_bodiless_response_drops_its_body() {
        let mut device = scanner();
        send(
            &mut device,
            0,
            b"DELETE /eSCL/ScanJobs/a1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        device.events.clear();
        device
            .command(head(1, 100, "", "", Some(2 * u64::from(IPP_WINDOW))))
            .unwrap();
        // Past the window: acknowledged as it comes, the guest reading nothing of it.
        let piece = vec![0; MAX_CHUNK];
        let pieces = 2 * IPP_WINDOW as usize / MAX_CHUNK;
        for _ in 0..pieces {
            device.command(data(1, &piece)).unwrap();
        }
        device
            .command(Command::ResponseEnd { exchange: 1 })
            .unwrap();
        assert_eq!(device.events.len(), pieces);
        assert!(device.events.iter().all(|event| *event
            == Event::ResponseAck {
                exchange: 1,
                bytes: MAX_CHUNK as u32
            }));
        assert_eq!(
            receive(&mut device, 0, 4096),
            "HTTP/1.1 502 Bad Gateway\r\nServer: localhost\r\nContent-Length: 0\r\n\r\n"
        );
        assert!(matches!(device.pipes[0].phase, Phase::Head));
    }

    /// The guest resets its interface during a response: the client is told.
    #[test]
    fn a_reset_ends_a_scanner_s_response() {
        let mut device = scanner();
        send(
            &mut device,
            1,
            b"GET /eSCL/ScannerStatus HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        device.command(head(1, 200, "", "", None)).unwrap();
        device.events.clear();
        device.reset(Some(1));
        assert_eq!(device.events, [Event::Abort { exchange: 1 }]);
    }

    /// No scanner: /eSCL is not found; a method eSCL has not: 501.
    #[test]
    fn escl_requests_without_scanner_or_method() {
        let identity = Identity::new("MFG:HP;MDL:X;", "").unwrap();
        let real = Uri::parse("ipp://10.0.0.5/ipp/print").unwrap();
        let mut device = Device::new(identity, real, None, true, Arc::new(AtomicU32::new(1)));
        device.configuration = 1;
        send(
            &mut device,
            0,
            b"GET /eSCL/ScannerStatus HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(receive(&mut device, 0, 4096).starts_with("HTTP/1.1 404 Not Found\r\n"));
        let mut device = scanner();
        send(
            &mut device,
            0,
            b"PATCH /eSCL/ScanJobs/1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(receive(&mut device, 0, 4096).starts_with("HTTP/1.1 501 Not Implemented\r\n"));
        // Out of the scanner's root.
        for path in ["/eSCL/../admin", "/eSCL/%2e%2e/admin?x=1"] {
            let request = format!("DELETE {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            send(&mut device, 0, request.as_bytes());
            assert!(receive(&mut device, 0, 4096).starts_with("HTTP/1.1 404 Not Found\r\n"));
        }
        assert!(device.events.is_empty());
        // Its body is read too: the next request goes.
        for body in [
            "Content-Length: 5\r\n\r\nhello",
            "Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        ] {
            let request = format!("POST /eSCL/.\t./admin HTTP/1.1\r\nHost: localhost\r\n{body}");
            send(&mut device, 0, request.as_bytes());
            assert!(receive(&mut device, 0, 4096).starts_with("HTTP/1.1 404 Not Found\r\n"));
        }
        assert!(device.events.is_empty());
        send(
            &mut device,
            0,
            b"GET /eSCL/ScannerStatus HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(matches!(device.events[..], [Event::HttpRequest { .. }]));
    }

    /// A configuration or alt setting set gives the endpoints and interfaces before its status
    /// (usbredir 0.7); one refused, its status only.
    #[test]
    fn a_set_gives_the_endpoints_first() {
        let mut device = scanner();
        let kinds = |device: &mut Device, kind, body: Vec<u8>| -> Vec<u32> {
            device
                .packet(Packet { kind, id: 1, body })
                .unwrap()
                .iter()
                .map(|p| u32::from_le_bytes(p[..4].try_into().unwrap()))
                .collect()
        };
        let set = |status| vec![packet::EP_INFO, packet::INTERFACE_INFO, status];
        assert_eq!(
            kinds(&mut device, packet::SET_CONFIGURATION, vec![1]),
            set(packet::CONFIGURATION_STATUS)
        );
        assert_eq!(
            kinds(&mut device, packet::SET_ALT_SETTING, vec![2, 0]),
            set(packet::ALT_SETTING_STATUS)
        );
        assert_eq!(
            kinds(&mut device, packet::SET_CONFIGURATION, vec![2]),
            [packet::CONFIGURATION_STATUS]
        );
        assert_eq!(
            kinds(&mut device, packet::SET_ALT_SETTING, vec![3, 0]),
            [packet::ALT_SETTING_STATUS]
        );
    }

    /// The answers to the packets every device handles alike, byte for byte: a change of the
    /// shared framing in usbredir shows here.
    #[test]
    fn common_packets_answer_byte_for_byte() {
        let mut device = scanner();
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
            "0800000002000000000000000001",
            "0b0000000300000001000000000100",
            "0e00000002000000020000000281",
            "1100000002000000030000000282",
            "140000000900000004000000010203040000000002",
            "140000000900000005000000000000000000000002",
            "640000000a0000000600000000060002000000000000",
            "640000001200000007000000000680000001000008001201000200000040",
            "640000000e000000080000000006800000030000040004030904",
            "640000000a0000000900000000068004007700000000",
            "640000000a0000000a00000000010000000000000300",
            "640000000a0000000b00000000094004000000000000",
            "650000000a0000000c00000005040000000000000000",
        ];
        assert_eq!(answers, expected);
    }
}
