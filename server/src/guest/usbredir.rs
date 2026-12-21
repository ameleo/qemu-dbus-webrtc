// SPDX-License-Identifier: MPL-2.0

//! The usb-host side of usbredir, for the devices the server plays itself on a usb-redir slot
//! (a camera, a printer): the packet framing, the hellos, and the answers that do not depend
//! on the device. It follows the protocol description, version 0.7 (usbredir's
//! usb-redirection-protocol.md).

use anyhow::{Result, bail};

pub mod packet {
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

pub mod status {
    pub const SUCCESS: u8 = 0;
    pub const CANCELLED: u8 = 1;
    pub const INVAL: u8 = 2;
    pub const STALL: u8 = 4;
}

/// Capabilities, as bit numbers. QEMU attaches a device to an xHCI controller only if the
/// usb-host has the last three.
pub mod cap {
    pub const CONNECT_DEVICE_VERSION: u32 = 1;
    pub const EP_INFO_MAX_PACKET_SIZE: u32 = 4;
    pub const IDS_64BITS: u32 = 5;
    pub const BULK_LENGTH_32BITS: u32 = 6;
}

pub const OUR_CAPS: u32 = 1 << cap::CONNECT_DEVICE_VERSION
    | 1 << cap::EP_INFO_MAX_PACKET_SIZE
    | 1 << cap::IDS_64BITS
    | 1 << cap::BULK_LENGTH_32BITS;

/// A packet of the usb-guest.
#[derive(Debug, PartialEq)]
pub struct Packet {
    pub kind: u32,
    pub id: u64,
    pub body: Vec<u8>,
}

/// The largest packet a camera takes from the usb-guest: it sends control transfers (at most
/// 64 KiB) and requests, never bulk data, to a device that only streams.
pub const MAX_PACKET: usize = 70_000;

/// The packets in `buffer`, taken out of it as they are whole. `ids64`: whether the header has
/// a 64-bit id, which both sides agree on in their hellos; until then, 32 bits. A packet longer
/// than `max` bytes is an error.
pub fn take_packets(
    buffer: &mut Vec<u8>,
    ids64: &mut bool,
    ours: u32,
    max: usize,
) -> Result<Vec<Packet>> {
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
        if length > max {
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
pub fn encode(kind: u32, id: u64, ids64: bool, body: &[u8]) -> Vec<u8> {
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

pub fn hello() -> Vec<u8> {
    let mut body = vec![0u8; 64];
    let version = concat!("qemu-dbus-webrtc ", env!("CARGO_PKG_VERSION"));
    body[..version.len()].copy_from_slice(version.as_bytes());
    body.extend_from_slice(&OUR_CAPS.to_le_bytes());
    encode(packet::HELLO, 0, false, &body)
}

/// The answer to a packet that every device here answers alike, if `kind` is one, as the kind
/// and body to encode: the configuration and alt setting queries (each interface has alt
/// setting 0 only), and refusals of iso streams, interrupt receiving and bulk streams, which
/// the devices do not have.
pub fn common_answer(kind: u32, body: &[u8], configuration: u8) -> Option<(u32, Vec<u8>)> {
    let byte = |i: usize| body.get(i).copied().unwrap_or(0);
    Some(match kind {
        packet::GET_CONFIGURATION => (
            packet::CONFIGURATION_STATUS,
            vec![status::SUCCESS, configuration],
        ),
        packet::GET_ALT_SETTING => (
            packet::ALT_SETTING_STATUS,
            vec![status::SUCCESS, byte(0), 0],
        ),
        packet::START_ISO_STREAM | packet::STOP_ISO_STREAM => {
            (packet::ISO_STREAM_STATUS, vec![status::INVAL, byte(0)])
        }
        packet::START_INTERRUPT_RECEIVING | packet::STOP_INTERRUPT_RECEIVING => (
            packet::INTERRUPT_RECEIVING_STATUS,
            vec![status::INVAL, byte(0)],
        ),
        // The endpoints asked, no stream.
        packet::ALLOC_BULK_STREAMS | packet::FREE_BULK_STREAMS => {
            let mut answer = body.get(..4).unwrap_or(&[0; 4]).to_vec();
            answer.extend_from_slice(&[0, 0, 0, 0, status::INVAL]);
            (packet::BULK_STREAMS_STATUS, answer)
        }
        _ => return None,
    })
}

/// The header of a bulk packet (usb_redir_bulk_packet_header): no stream, and the length's
/// high 16 bits last, as the usb-guest has the bulk_length_32bits capability (take_packets
/// checks).
pub fn bulk_header(endpoint: u8, status: u8, length: usize) -> Vec<u8> {
    let length = length as u32;
    let mut header = vec![endpoint, status];
    header.extend_from_slice(&(length as u16).to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    header.extend_from_slice(&((length >> 16) as u16).to_le_bytes());
    header
}

/// A control transfer of the usb-guest: a control packet's body, its header
/// (usb_redir_control_packet_header) then, for an OUT transfer, the data written.
pub struct ControlTransfer<'a> {
    header: &'a [u8],
    pub request: u8,
    pub request_type: u8,
    pub value: u16,
    pub index: u16,
    /// The bytes the usb-guest reads at most, for an IN transfer.
    pub length: usize,
    /// The bytes written, for an OUT transfer.
    pub data: &'a [u8],
}

impl<'a> ControlTransfer<'a> {
    /// The transfer in control packet `body`; `None` if it is shorter than its header.
    pub fn parse(body: &'a [u8]) -> Option<Self> {
        let (header, data) = body.split_at_checked(10)?;
        Some(Self {
            header,
            request: header[1],
            request_type: header[2],
            value: u16::from_le_bytes([header[4], header[5]]),
            index: u16::from_le_bytes([header[6], header[7]]),
            length: usize::from(u16::from_le_bytes([header[8], header[9]])),
            data,
        })
    }

    /// Whether the usb-guest reads (device to host).
    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }

    /// The answer's body: the transfer's header with its status and the length done, then for
    /// an IN transfer the bytes `read`, cut to the length asked. `None`: the device stalls.
    pub fn answer(&self, read: Option<Vec<u8>>) -> Vec<u8> {
        let mut answer = self.header.to_vec();
        let done = match &read {
            Some(read) if self.is_in() => read.len().min(self.length),
            Some(_) => self.data.len(),
            None => 0,
        };
        answer[3] = if read.is_some() {
            status::SUCCESS
        } else {
            status::STALL
        };
        answer[8..10].copy_from_slice(&(done as u16).to_le_bytes());
        if let Some(read) = read.filter(|_| self.is_in()) {
            answer.extend_from_slice(&read[..done]);
        }
        answer
    }
}

/// The answer to control packet `body` shorter than its header: the header filled with zeros,
/// INVAL.
pub fn short_control_answer(body: &[u8]) -> Vec<u8> {
    let mut answer = body.to_vec();
    answer.resize(10, 0);
    answer[3] = status::INVAL;
    answer
}

/// A USB string descriptor (USB 2.0, 9.6.7): UTF-16LE, at most 126 code units.
pub fn string_descriptor(text: &str) -> Vec<u8> {
    let units: Vec<u16> = text.encode_utf16().take(126).collect();
    let mut d = vec![(2 + units.len() * 2) as u8, 3];
    for unit in units {
        d.extend_from_slice(&unit.to_le_bytes());
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_come_whole() {
        let mut ids64 = false;
        let mut hello_body = vec![0u8; 64];
        hello_body.extend_from_slice(&OUR_CAPS.to_le_bytes());
        let mut wire = encode(packet::HELLO, 0, false, &hello_body);
        wire.extend(encode(packet::GET_CONFIGURATION, 7, true, &[]));
        let mut buffer = wire[..20].to_vec();
        assert!(
            take_packets(&mut buffer, &mut ids64, OUR_CAPS, MAX_PACKET)
                .unwrap()
                .is_empty()
        );
        buffer.extend_from_slice(&wire[20..]);
        let packets = take_packets(&mut buffer, &mut ids64, OUR_CAPS, MAX_PACKET).unwrap();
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
}
