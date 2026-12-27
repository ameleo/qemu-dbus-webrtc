// SPDX-License-Identifier: MPL-2.0

//! "Security keys only": what a client sends for a USB device is followed as it goes to QEMU,
//! to stop a device whose interfaces are not a security key's or a smart card reader's. The
//! usb-host must send the device's interfaces before the device itself, and again when its
//! configuration or an alternate setting changes (usbredir's usb-redirection-protocol.md,
//! version 0.7, `usb_redir_device_connect` and `usb_redir_interface_info`).
//!
//! The interfaces are the client's word: this stops a USB stick shared from the ordinary client,
//! not a modified client that lies about its device.

use super::usbredir::{cap, packet};

/// Human interface devices (USB-IF class codes).
const HID: u8 = 0x03;
/// Smart card devices (USB-IF class codes).
const SMART_CARD: u8 = 0x0B;

/// `usb_redir_hello`: the version, then the capabilities.
const VERSION: usize = 64;
/// More capabilities than any usbredir has: 32 words of them.
const MAX_HELLO: usize = VERSION + 32 * 4;
/// `usb_redir_interface_info`: a count, then four arrays of [`MAX_INTERFACES`].
const INTERFACE_INFO: usize = 4 + 4 * MAX_INTERFACES;
const MAX_INTERFACES: usize = 32;
/// `usb_redir_device_disconnect`, which no device the server plays sends.
const DEVICE_DISCONNECT: u32 = 2;

/// Why a device is stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    /// Its interfaces are not those of a security key.
    NotAKey,
    /// It does not follow usbredir: what it is cannot be told.
    Malformed(&'static str),
}

/// One way of a usbredir stream, from its start: the packets looked at are kept until whole,
/// the others skipped as they go.
#[derive(Default)]
struct Reader {
    /// The start of a packet: its header, and its body if it is looked at.
    kept: Vec<u8>,
    /// Bytes of the packet under way still to skip.
    skip: usize,
    /// The capabilities of the hello, once it came.
    hello: Option<u32>,
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

impl Reader {
    /// Move bytes of `bytes` to `kept` until it has `length`: whether it does.
    fn keep(&mut self, bytes: &mut &[u8], length: usize) -> bool {
        let missing = length.saturating_sub(self.kept.len()).min(bytes.len());
        let (taken, rest) = bytes.split_at(missing);
        self.kept.extend_from_slice(taken);
        *bytes = rest;
        self.kept.len() >= length
    }

    /// Read the hello, the first packet of each side, its header always with a 32-bit id: whether
    /// it came whole.
    fn read_hello(&mut self, bytes: &mut &[u8]) -> Result<bool, Stop> {
        if self.hello.is_some() {
            return Ok(true);
        }
        if !self.keep(bytes, 12) {
            return Ok(false);
        }
        if word(&self.kept, 0) != packet::HELLO {
            return Err(Stop::Malformed("no hello first"));
        }
        let length = word(&self.kept, 4) as usize;
        if !(VERSION..=MAX_HELLO).contains(&length) {
            return Err(Stop::Malformed("a hello of a wrong length"));
        }
        if !self.keep(bytes, 12 + length) {
            return Ok(false);
        }
        self.hello = Some(if length >= VERSION + 4 {
            word(&self.kept, 12 + VERSION)
        } else {
            0
        });
        self.kept.clear();
        Ok(true)
    }
}

/// Both ways of a device's stream, from its attachment.
#[derive(Default)]
pub struct KeysOnly {
    client: Reader,
    qemu: Reader,
    /// The device's interfaces came, and are a security key's.
    accepted: bool,
}

impl KeysOnly {
    /// What QEMU sends, before the client gets it: only its hello matters.
    pub fn qemu_sent(&mut self, mut bytes: &[u8]) -> Result<(), Stop> {
        self.qemu.read_hello(&mut bytes).map(drop)
    }

    /// What the client sends, before QEMU gets it: on an error, none of it may go.
    pub fn client_sent(&mut self, mut bytes: &[u8]) -> Result<(), Stop> {
        if !self.client.read_hello(&mut bytes)? {
            return Ok(());
        }
        while !bytes.is_empty() {
            if self.client.skip > 0 {
                let skipped = self.client.skip.min(bytes.len());
                self.client.skip -= skipped;
                bytes = &bytes[skipped..];
                continue;
            }
            // The header's id has 64 bits if both sides can: the client knows once it has
            // QEMU's hello, which it needs to send anything but its own.
            let (Some(client), Some(qemu)) = (self.client.hello, self.qemu.hello) else {
                return Err(Stop::Malformed("a packet before QEMU's hello"));
            };
            let header = match client & qemu & (1 << cap::IDS_64BITS) {
                0 => 12,
                _ => 16,
            };
            if !self.client.keep(&mut bytes, header) {
                break;
            }
            let kind = word(&self.client.kept, 0);
            let length = word(&self.client.kept, 4) as usize;
            match kind {
                packet::INTERFACE_INFO => {
                    if length != INTERFACE_INFO {
                        return Err(Stop::Malformed("interfaces of a wrong length"));
                    }
                    if !self.client.keep(&mut bytes, header + length) {
                        break;
                    }
                    if !is_key(&self.client.kept[header..])? {
                        return Err(Stop::NotAKey);
                    }
                    self.accepted = true;
                }
                packet::DEVICE_CONNECT if !self.accepted => {
                    return Err(Stop::Malformed("a device before its interfaces"));
                }
                // The next device on the stream says its own interfaces.
                DEVICE_DISCONNECT => {
                    self.accepted = false;
                    self.client.skip = length;
                }
                _ => self.client.skip = length,
            }
            self.client.kept.clear();
        }
        Ok(())
    }
}

/// Whether the interfaces in an `usb_redir_interface_info` are a security key's or a smart card
/// reader's: HID and smart card only, at least one of them a smart card or FIDO's HID interface,
/// which has no subclass nor protocol (CTAP 2.1, 11.2.8.1): a key that types one-time passwords
/// has a keyboard's too. A keyboard or mouse alone, of the boot subclass, is refused; one with
/// such a HID interface besides is taken for a key.
fn is_key(info: &[u8]) -> Result<bool, Stop> {
    let count = word(info, 0) as usize;
    if !(1..=MAX_INTERFACES).contains(&count) {
        return Err(Stop::Malformed("a wrong number of interfaces"));
    }
    // After the interfaces' numbers: their classes, subclasses and protocols.
    let array = |n: usize| &info[4 + n * MAX_INTERFACES..][..count];
    let (classes, subclasses, protocols) = (array(1), array(2), array(3));
    let known = classes
        .iter()
        .all(|&class| matches!(class, HID | SMART_CARD));
    let key = (0..count).any(|i| {
        classes[i] == SMART_CARD || (classes[i] == HID && subclasses[i] == 0 && protocols[i] == 0)
    });
    Ok(known && key)
}

#[cfg(test)]
mod tests {
    use super::super::usbredir::{encode, hello};
    use super::*;

    const FIDO: (u8, u8, u8) = (HID, 0, 0);
    const KEYBOARD: (u8, u8, u8) = (HID, 1, 1);
    const CCID: (u8, u8, u8) = (SMART_CARD, 0, 0);
    const STORAGE: (u8, u8, u8) = (0x08, 6, 0x50);

    fn interfaces(interfaces: &[(u8, u8, u8)]) -> Vec<u8> {
        let mut body = vec![0; INTERFACE_INFO];
        body[..4].copy_from_slice(&(interfaces.len() as u32).to_le_bytes());
        for (i, &(class, subclass, protocol)) in interfaces.iter().enumerate() {
            body[4 + i] = i as u8;
            body[4 + 32 + i] = class;
            body[4 + 64 + i] = subclass;
            body[4 + 96 + i] = protocol;
        }
        body
    }

    /// A hello with `caps`, or without any.
    fn hello_with(caps: Option<u32>) -> Vec<u8> {
        let mut body = vec![0; VERSION];
        body.extend(caps.iter().flat_map(|caps| caps.to_le_bytes()));
        encode(packet::HELLO, 0, false, &body)
    }

    /// A device's stream: its hello, endpoints, interfaces, itself, then a bulk transfer.
    fn device(of: &[(u8, u8, u8)], ids64: bool) -> Vec<u8> {
        let mut wire = Vec::new();
        wire.extend(encode(packet::EP_INFO, 0, ids64, &[0xFF; 288]));
        wire.extend(encode(packet::INTERFACE_INFO, 0, ids64, &interfaces(of)));
        wire.extend(encode(packet::DEVICE_CONNECT, 0, ids64, &[0; 10]));
        wire.extend(encode(packet::BULK_PACKET, 9, ids64, &[4; 70_000]));
        wire
    }

    fn check(of: &[(u8, u8, u8)]) -> Result<(), Stop> {
        let mut keys = KeysOnly::default();
        keys.client_sent(&hello()).unwrap();
        keys.qemu_sent(&hello()).unwrap();
        keys.client_sent(&device(of, true))
    }

    #[test]
    fn security_keys_and_readers_go() {
        for of in [
            &[FIDO][..],
            &[CCID],
            &[KEYBOARD, FIDO],
            &[KEYBOARD, FIDO, CCID],
        ] {
            assert_eq!(check(of), Ok(()), "{of:?}");
        }
    }

    #[test]
    fn other_devices_are_stopped() {
        for of in [
            &[STORAGE][..],
            &[KEYBOARD],
            &[FIDO, STORAGE],
            &[STORAGE, CCID],
            &[(0xFF, 0, 0)],
        ] {
            assert_eq!(check(of), Err(Stop::NotAKey), "{of:?}");
        }
        assert!(matches!(check(&[]), Err(Stop::Malformed(_))));
    }

    /// However the stream is cut, with either size of ids.
    #[test]
    fn the_stream_in_pieces() {
        for (caps, ids64) in [
            (Some(1 << cap::IDS_64BITS), true),
            (Some(0), false),
            (None, false),
        ] {
            for size in [1, 7, 12, 13, 150, 60_000] {
                for (of, expected) in [(FIDO, Ok(())), (STORAGE, Err(Stop::NotAKey))] {
                    let mut keys = KeysOnly::default();
                    for piece in hello_with(caps).chunks(size) {
                        keys.client_sent(piece).unwrap();
                    }
                    let mut from_qemu = hello();
                    // What follows QEMU's hello is not looked at.
                    from_qemu.extend([0xFF; 40]);
                    for piece in from_qemu.chunks(size) {
                        keys.qemu_sent(piece).unwrap();
                    }
                    let wire = device(&[of], ids64);
                    let result = wire.chunks(size).try_for_each(|p| keys.client_sent(p));
                    assert_eq!(result, expected, "pieces of {size}, 64-bit ids: {ids64}");
                }
            }
        }
    }

    /// The device changes to interfaces that are not a key's, or another takes its place.
    #[test]
    fn a_device_that_changes_is_looked_at_again() {
        let started = || {
            let mut keys = KeysOnly::default();
            keys.client_sent(&hello()).unwrap();
            keys.qemu_sent(&hello()).unwrap();
            keys.client_sent(&device(&[FIDO], true)).unwrap();
            keys
        };
        let changed = encode(packet::INTERFACE_INFO, 0, true, &interfaces(&[STORAGE]));
        assert_eq!(started().client_sent(&changed), Err(Stop::NotAKey));
        let mut keys = started();
        keys.client_sent(&encode(DEVICE_DISCONNECT, 0, true, &[]))
            .unwrap();
        let connect = encode(packet::DEVICE_CONNECT, 0, true, &[0; 10]);
        assert!(matches!(
            keys.client_sent(&connect),
            Err(Stop::Malformed(_))
        ));
    }

    /// A stream that does not say what the device is does not go.
    #[test]
    fn a_malformed_stream_is_stopped() {
        let connect = encode(packet::DEVICE_CONNECT, 0, false, &[0; 10]);
        let malformed = |result| assert!(matches!(result, Err(Stop::Malformed(_))));
        malformed(KeysOnly::default().client_sent(&connect));
        // QEMU's hello has not come: the size of the headers is not known.
        let mut keys = KeysOnly::default();
        keys.client_sent(&hello()).unwrap();
        malformed(keys.client_sent(&connect));
        keys.qemu_sent(&hello()).unwrap();
        let short = encode(packet::INTERFACE_INFO, 0, true, &[0; 8]);
        malformed(keys.client_sent(&short));
        let long = encode(packet::HELLO, 0, false, &[0; 1024]);
        malformed(KeysOnly::default().client_sent(&long));
    }
}
