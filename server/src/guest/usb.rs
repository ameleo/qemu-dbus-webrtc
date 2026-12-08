// SPDX-License-Identifier: MPL-2.0

//! Client USB devices, attached to the guest through the VM's usb-redir slots
//! ([`qdw_qemu::usbredir`]).
//!
//! The user's client offers a device on the "usb" data channel; the server opens a free slot
//! and relays the usbredir stream between the channel and the slot as it comes, both ways,
//! reading none of it: the client speaks usbredir with QEMU, which decides what the guest takes.
//! Closing the slot's stream takes the device out of the guest: when the client takes it back,
//! when its session ends, or when another client takes the session over. A slot that closes on
//! QEMU's side (the VM stopped, usb-redir dropped the device) is told to the client.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use qdw_protocol::v1::{
    UsbAttach, UsbAttached, UsbClientMessage, UsbData, UsbDetached, UsbRefused, UsbServerMessage,
    usb_client_message, usb_server_message,
};
use qdw_protocol::{MAX_CHUNK, Message as _};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::host::audit;

/// The VM's usb-redir slots, those this server holds among them.
pub struct Usb {
    vm: zbus::Connection,
    /// The slots of the VM a viewer's device holds, by id: not offered to another.
    taken: Mutex<HashSet<String>>,
}

impl Usb {
    pub fn new(vm: zbus::Connection) -> Arc<Self> {
        Arc::new(Self {
            vm,
            taken: Mutex::default(),
        })
    }

    /// How many slots the VM has, taken or not: as many devices as a client may attach at once.
    /// None if they cannot be looked up.
    pub async fn slots(&self) -> u32 {
        match qdw_qemu::usbredir::slots(&self.vm).await {
            Ok(slots) => u32::try_from(slots.len()).unwrap_or(u32::MAX),
            Err(e) => {
                warn!(error = %format!("{e:#}"), "the VM's usb-redir slots not found");
                0
            }
        }
    }

    /// The devices of a viewer: none unless it may attach some (`allowed`: the user, not a
    /// shadow client). Its events, its devices' bytes and closings, come in [`UsbFollow`].
    pub fn viewer(
        self: &Arc<Self>,
        allowed: bool,
        audit: audit::Devices,
    ) -> (ViewerUsb, UsbFollow) {
        let (events_tx, events) = mpsc::unbounded_channel();
        let viewer = ViewerUsb {
            usb: self.clone(),
            allowed,
            audit,
            devices: HashMap::new(),
            next_serial: 0,
            events: events_tx,
        };
        (viewer, UsbFollow { events })
    }

    /// Take a free slot and open it, under the id of the slot. A slot is free when no viewer of
    /// this server holds it and QEMU takes a stream on it: another program may hold one.
    async fn plug(self: &Arc<Self>) -> Result<Option<(Taken, UnixStream)>> {
        for slot in qdw_qemu::usbredir::slots(&self.vm).await? {
            let id = slot.id();
            if !self.taken.lock().unwrap().insert(id.clone()) {
                continue;
            }
            // Released if the slot does not open.
            let taken = Taken {
                usb: self.clone(),
                id,
            };
            match slot.plug().await {
                Ok(stream) => return Ok(Some((taken, stream))),
                Err(e) => debug!(slot = taken.id, error = %format!("{e:#}"), "usb-redir slot busy"),
            }
        }
        Ok(None)
    }
}

/// A slot a viewer's device holds, until dropped.
struct Taken {
    usb: Arc<Usb>,
    id: String,
}

impl Drop for Taken {
    fn drop(&mut self) {
        self.usb.taken.lock().unwrap().remove(&self.id);
    }
}

/// What a viewer's devices bring, for its loop.
pub struct UsbFollow {
    pub events: mpsc::UnboundedReceiver<Event>,
}

/// What comes from a device's slot. `serial` tells which attachment of the device it is: an
/// event of an earlier one, which the client took back, is dropped.
#[derive(Debug)]
pub enum Event {
    /// Bytes QEMU wrote, for the client.
    Data {
        device: u32,
        serial: u64,
        bytes: Vec<u8>,
    },
    /// The slot closed on QEMU's side.
    Closed { device: u32, serial: u64 },
}

/// A device of the client in a slot.
struct Attached {
    serial: u64,
    /// The bytes for QEMU, to the relay. Unbounded, as the bytes from QEMU are: usbredir is
    /// driven by the guest, and what each side sends answers the other's requests, or is the
    /// device's own interrupt and isochronous data, which come at the device's pace.
    to_qemu: mpsc::UnboundedSender<Vec<u8>>,
    /// The relay, which holds the slot and its stream: aborted when the device goes, which
    /// closes the stream and frees the slot.
    relay: tokio::task::AbortHandle,
    /// The device as the client describes it, and the slot, for the audit trail.
    described: String,
    slot: String,
    _counted: crate::metrics::Held,
}

/// The devices of one viewer.
pub struct ViewerUsb {
    usb: Arc<Usb>,
    allowed: bool,
    audit: audit::Devices,
    /// By the client's id of the device.
    devices: HashMap<u32, Attached>,
    next_serial: u64,
    events: mpsc::UnboundedSender<Event>,
}

fn encode(message: usb_server_message::Message) -> Vec<u8> {
    UsbServerMessage {
        message: Some(message),
    }
    .encode_to_vec()
}

fn refused(device: u32, reason: &str) -> Vec<u8> {
    encode(usb_server_message::Message::Refused(UsbRefused {
        device,
        reason: reason.to_owned(),
    }))
}

/// The device as the client describes it, for the audit trail and the logs: its vendor and
/// product ids, its name.
fn described(attach: &UsbAttach) -> String {
    format!(
        "{:04x}:{:04x} {}",
        attach.vendor_id, attach.product_id, attach.name
    )
}

impl ViewerUsb {
    /// A message of the client: the messages to answer it with.
    pub async fn message(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
        let message = UsbClientMessage::decode(bytes)?;
        Ok(match message.message {
            Some(usb_client_message::Message::Attach(attach)) => {
                vec![self.attach(attach).await]
            }
            Some(usb_client_message::Message::Data(UsbData { device, bytes })) => {
                match self.devices.get(&device) {
                    // The relay gone, the device is already on its way out.
                    Some(attached) => {
                        let _ = attached.to_qemu.send(bytes);
                    }
                    None => debug!(device, "usbredir bytes for no device"),
                }
                Vec::new()
            }
            Some(usb_client_message::Message::Detach(detach)) => {
                self.detach(detach.device);
                Vec::new()
            }
            None => Vec::new(),
        })
    }

    async fn attach(&mut self, attach: UsbAttach) -> Vec<u8> {
        let device = attach.device;
        let described = described(&attach);
        if !self.allowed {
            info!(device = described, "USB device refused: a shadow client");
            self.audit.usb(true, &described, None, false);
            return refused(device, "a shadow client attaches no USB device");
        }
        if self.devices.contains_key(&device) {
            return refused(device, "a device of this id is attached already");
        }
        let (taken, stream) = match self.usb.plug().await {
            Ok(Some(plugged)) => plugged,
            Ok(None) => {
                info!(device = described, "USB device refused: no free slot");
                self.audit.usb(true, &described, None, false);
                return refused(device, "no free USB slot in the VM");
            }
            Err(e) => {
                warn!(device = described, error = %format!("{e:#}"), "USB device not attached");
                self.audit.usb(true, &described, None, false);
                return refused(device, "the VM's USB slots cannot be reached");
            }
        };
        let serial = self.next_serial;
        self.next_serial += 1;
        let slot = taken.id.clone();
        let (to_qemu, from_client) = mpsc::unbounded_channel();
        let relay = tokio::spawn(relay(
            stream,
            from_client,
            self.events.clone(),
            device,
            serial,
            taken,
        ))
        .abort_handle();
        info!(device = described, slot, "USB device attached");
        self.audit.usb(true, &described, Some(&slot), true);
        self.devices.insert(
            device,
            Attached {
                serial,
                to_qemu,
                relay,
                described,
                slot,
                _counted: crate::metrics::usb_device(),
            },
        );
        encode(usb_server_message::Message::Attached(UsbAttached {
            device,
        }))
    }

    /// Take the device out of the guest: its slot's stream closes.
    fn detach(&mut self, device: u32) {
        if let Some(attached) = self.devices.remove(&device) {
            attached.relay.abort();
            info!(
                device = attached.described,
                slot = attached.slot,
                "USB device detached"
            );
            self.audit
                .usb(false, &attached.described, Some(&attached.slot), true);
        }
    }

    /// An event of a device's slot: the messages it makes for the client.
    pub fn event(&mut self, event: Event) -> Vec<Vec<u8>> {
        let current = |devices: &HashMap<u32, Attached>, device: u32, serial: u64| -> bool {
            devices.get(&device).is_some_and(|a| a.serial == serial)
        };
        match event {
            Event::Data {
                device,
                serial,
                bytes,
            } if current(&self.devices, device, serial) => {
                vec![encode(usb_server_message::Message::Data(UsbData {
                    device,
                    bytes,
                }))]
            }
            Event::Closed { device, serial } if current(&self.devices, device, serial) => {
                if let Some(attached) = self.devices.remove(&device) {
                    info!(
                        device = attached.described,
                        slot = attached.slot,
                        "USB slot closed"
                    );
                    self.audit
                        .usb(false, &attached.described, Some(&attached.slot), true);
                }
                vec![encode(usb_server_message::Message::Detached(UsbDetached {
                    device,
                }))]
            }
            // An earlier attachment's.
            _ => Vec::new(),
        }
    }

    /// The session ends: every device leaves the guest.
    pub fn release(&mut self) {
        let devices: Vec<u32> = self.devices.keys().copied().collect();
        for device in devices {
            self.detach(device);
        }
    }
}

impl Drop for ViewerUsb {
    fn drop(&mut self) {
        self.release();
    }
}

/// Relay a device's usbredir stream between its slot (`stream`) and the client: what the client
/// sends comes in `from_client`, what QEMU writes goes out as events, in pieces of at most
/// [`MAX_CHUNK`] bytes, each one data channel message. Holds the slot (`_taken`) until it ends:
/// when the slot closes on QEMU's side (told as [`Event::Closed`]), or when aborted.
async fn relay(
    stream: UnixStream,
    mut from_client: mpsc::UnboundedReceiver<Vec<u8>>,
    events: mpsc::UnboundedSender<Event>,
    device: u32,
    serial: u64,
    _taken: Taken,
) {
    let (mut from_qemu, mut to_qemu) = stream.into_split();
    let reading = async {
        let mut buffer = vec![0; MAX_CHUNK];
        loop {
            match from_qemu.read(&mut buffer).await {
                Ok(0) => break,
                Ok(n) => {
                    let event = Event::Data {
                        device,
                        serial,
                        bytes: buffer[..n].to_vec(),
                    };
                    if events.send(event).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    debug!(device, error = %e, "usb-redir slot read");
                    break;
                }
            }
        }
    };
    let writing = async {
        while let Some(bytes) = from_client.recv().await {
            if let Err(e) = to_qemu.write_all(&bytes).await {
                debug!(device, error = %e, "usb-redir slot write");
                return;
            }
        }
        // The viewer dropped the device: the relay is aborted next.
        std::future::pending::<()>().await;
    };
    tokio::select! {
        () = reading => {}
        () = writing => {}
    }
    let _ = events.send(Event::Closed { device, serial });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_as_described() {
        let attach = UsbAttach {
            device: 1,
            vendor_id: 0x1050,
            product_id: 0x407,
            name: "YubiKey OTP+FIDO+CCID".into(),
        };
        assert_eq!(described(&attach), "1050:0407 YubiKey OTP+FIDO+CCID");
    }
}
