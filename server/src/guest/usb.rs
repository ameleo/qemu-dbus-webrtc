// SPDX-License-Identifier: MPL-2.0

//! Client USB devices, attached to the guest through the VM's usb-redir slots
//! ([`qdw_qemu::usbredir`]).
//!
//! The user's client offers a device on the "usb" data channel; the server opens a free slot
//! and relays the usbredir stream between the channel and the slot as it comes, both ways,
//! reading none of it, except in a session that may attach security keys only ([`KeysOnly`]): the
//! client speaks usbredir with QEMU, which decides what the guest takes.
//! Closing the slot's stream takes the device out of the guest: when the client takes it back,
//! when its session ends, or when another client takes the session over. A slot that closes on
//! QEMU's side (the VM stopped, usb-redir dropped the device) is told to the client.
//!
//! Neither way keeps more than a budget of a device's bytes, and none is dropped, which would
//! break the stream. What QEMU writes waits for the client's connection to take it: the relay
//! stops reading the slot while [`TO_CLIENT_BUDGET`] bytes wait, and QEMU then waits as well.
//! What the client sends cannot wait without holding up its other channels: a device of which
//! more than [`TO_QEMU_LIMIT`] bytes wait for QEMU (the guest stopped taking them, or the client
//! sends what nobody asked for) is taken out.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use qdw_protocol::v1::guest_device::Device as Kind;
use qdw_protocol::v1::{
    DeviceMap, GuestCamera, GuestDevice, GuestPrinter, GuestUsbDevice, IppAbort, IppFetch,
    IppHttpRequest, IppMessage, IppPrinterAdded, IppPrinterAnnounce, IppRequest, IppRequestData,
    IppRequestEnd, IppResponseAck, UsbAttach, UsbAttached, UsbClientMessage, UsbData, UsbDetached,
    UsbRefused, UsbServerMessage, ipp_message, usb_client_message, usb_server_message,
};
use qdw_protocol::{MAX_CHUNK, Message as _};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tracing::{debug, info, warn};

use super::ippusb;
use super::usbkeys::{KeysOnly, Stop};
use crate::host::audit;
use crate::host::exchanges::{Exchanges, Usb as Devices};

/// The most bytes of a device QEMU wrote that wait for the client's connection to take them.
/// Above what a fast link holds in flight (100 Mbit/s over 50 ms is 625 KB): the budget does not
/// slow a device down below what the link carries.
pub const TO_CLIENT_BUDGET: usize = 1024 * 1024;

/// The most bytes of a device the client sent that wait for QEMU to read them. usbredir sends
/// what the other side asked for: a guest asks for a few transfers at a time, of 64 KiB to
/// 1 MiB for a disk, which QEMU reads as they come.
pub const TO_QEMU_LIMIT: usize = 4 * 1024 * 1024;

/// The VM's usb-redir slots, those this server holds among them.
pub struct Usb {
    vm: zbus::Connection,
    /// The slots of the VM a viewer's device holds, by id: not offered to another.
    taken: Mutex<HashSet<String>>,
    /// The cameras of viewers that left, still in the guest for
    /// [`CAMERA_KEPT`], by account and camera name: the account's next viewer that announces
    /// the same camera takes them back.
    parked: Mutex<HashMap<(String, String), Parked>>,
    /// The generation of the next camera parked, so that an expiry removes only its own.
    parkings: AtomicU64,
    /// Counts the changes of the slots: taken or freed, a camera parked or taken back, a
    /// camera started or stopped; the viewers send their device map again.
    changes: watch::Sender<u64>,
}

/// How long a camera stays in the guest after its viewer left (the client closed, the link
/// broke): an application that uses it sees a pause, not a camera unplugged, if the client
/// comes back within it.
const CAMERA_KEPT: Duration = Duration::from_secs(30);

/// A camera whose viewer left, until it is taken back or [`CAMERA_KEPT`] ends.
struct Parked {
    camera: UvcCamera,
    /// The task that unplugs it when the time is up.
    expiry: tokio::task::AbortHandle,
    /// Told apart from a camera parked later under the same key: an expiry past its sleep
    /// is not stopped by `abort`, and must not remove its successor.
    generation: u64,
}

/// Whether the client's camera `id` is in the guest already: one whose task ended (its slot
/// closed, its decoder stopped) is not, and goes, so that the client can announce it again.
fn announced(cameras: &mut HashMap<u32, UvcCamera>, id: u32) -> bool {
    match cameras.get(&id) {
        Some(camera) if camera.task.is_finished() => {
            cameras.remove(&id);
            false
        }
        Some(_) => true,
        None => false,
    }
}

/// Give camera `id`, which the guest opened in `format`, the track the client is to stream it on:
/// its own if it streams already, else the first of `mids` no other camera uses. None if all are
/// used: the camera waits for one, after those that wait already.
fn start(
    cameras: &mut HashMap<u32, UvcCamera>,
    id: u32,
    format: u32,
    mids: &[String],
) -> Option<String> {
    let used = |mid: &String| cameras.values().any(|c| c.mid.as_ref() == Some(mid));
    let free = mids.iter().find(|mid| !used(mid)).cloned();
    let last = cameras
        .values()
        .filter_map(|c| c.waiting)
        .map(|w| w.0)
        .max();
    let camera = cameras.get_mut(&id)?;
    if camera.mid.is_none() {
        camera.mid = free;
    }
    camera.waiting = match (&camera.mid, camera.waiting) {
        (Some(_), _) => None,
        (None, Some((turn, _))) => Some((turn, format)),
        (None, None) => Some((last.map_or(0, |last| last + 1), format)),
    };
    camera.mid.clone()
}

/// Give a track of `mids` to the camera that waited the longest for one, if one is free: its id,
/// the format the guest takes, and the track.
fn start_waiting(
    cameras: &mut HashMap<u32, UvcCamera>,
    mids: &[String],
) -> Option<(u32, u32, String)> {
    let (_, format, id) = cameras
        .iter()
        .filter_map(|(&id, c)| c.waiting.map(|(turn, format)| (turn, format, id)))
        .min()?;
    Some((id, format, start(cameras, id, format, mids)?))
}

/// A camera in the guest, in the audit trail: recorded as attached when made, and as taken out
/// when dropped, with the task that plays it, whatever ends it. That may be after its session:
/// the guest keeps the camera a while for its client to come back.
struct AuditedCamera {
    audit: audit::Devices,
    described: String,
    slot: String,
}

impl AuditedCamera {
    fn new(audit: audit::Devices, described: String, slot: String) -> Self {
        audit.usb(true, &described, Some(&slot), true);
        Self {
            audit,
            described,
            slot,
        }
    }
}

impl Drop for AuditedCamera {
    fn drop(&mut self) {
        self.audit
            .usb(false, &self.described, Some(&self.slot), true);
    }
}

/// Whether a camera's controls are those of a camera parked before, whatever their modes and
/// values, in the same order.
fn same_controls(parked: &[super::uvc::Control], announced: &[super::uvc::Control]) -> bool {
    parked.len() == announced.len() && parked.iter().zip(announced).all(|(a, b)| a.same_as(b))
}

/// Remove the entry of `key` if it is still the one of `generation`.
fn expire<T>(
    parked: &mut HashMap<(String, String), T>,
    key: &(String, String),
    generation: u64,
    generation_of: impl Fn(&T) -> u64,
) -> Option<T> {
    if generation_of(parked.get(key)?) == generation {
        parked.remove(key)
    } else {
        None
    }
}

impl Usb {
    pub fn new(vm: zbus::Connection) -> Arc<Self> {
        Arc::new(Self {
            vm,
            taken: Mutex::default(),
            parked: Mutex::default(),
            parkings: AtomicU64::new(0),
            changes: watch::Sender::new(0),
        })
    }

    /// The slots changed: the viewers' device maps are to be sent again.
    fn changed(&self) {
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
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

    /// The devices of a viewer. A shadow client brings none: its messages about devices never
    /// come here (`session::viewer`). Its events, its devices' bytes and closings, come in
    /// [`UsbFollow`]. `account`: the viewer's user, whose cameras it may take back. `exchanges`:
    /// which devices it may bring.
    pub fn viewer(
        self: &Arc<Self>,
        account: String,
        audit: audit::Devices,
        exchanges: Exchanges,
    ) -> (ViewerUsb, UsbFollow) {
        let (events_tx, events) = mpsc::unbounded_channel();
        let (camera_calls_tx, camera_calls) = mpsc::unbounded_channel();
        let (ipp_events_tx, ipp_events) = mpsc::unbounded_channel();
        let viewer = ViewerUsb {
            usb: self.clone(),
            account,
            audit,
            allowed: exchanges,
            devices: HashMap::new(),
            next_serial: 0,
            events: events_tx,
            cameras: HashMap::new(),
            camera_calls: camera_calls_tx,
            printers: HashMap::new(),
            exchanges: Arc::new(AtomicU32::new(1)),
            routes: HashMap::new(),
            ipp_events: ipp_events_tx,
        };
        (
            viewer,
            UsbFollow {
                events,
                camera_calls,
                ipp_events,
                changes: self.changes.subscribe(),
            },
        )
    }

    /// Whether a camera of a viewer that left waits for its client in the guest.
    pub fn keeps_cameras(&self) -> bool {
        !self.parked.lock().unwrap().is_empty()
    }

    /// Keep a camera whose viewer left in the guest for [`CAMERA_KEPT`], for the
    /// account's next viewer; then unplug it. One of the same name parked already is
    /// unplugged.
    fn park(self: &Arc<Self>, account: &str, mut camera: UvcCamera) {
        *camera.calls_to.lock().unwrap() = None;
        camera.mid = None;
        camera.waiting = None;
        let key = (account.to_owned(), camera.name.clone());
        let usb = self.clone();
        let expired = key.clone();
        let generation = self.parkings.fetch_add(1, Ordering::Relaxed);
        let expiry = tokio::spawn(async move {
            tokio::time::sleep(CAMERA_KEPT).await;
            let gone = expire(&mut usb.parked.lock().unwrap(), &expired, generation, |p| {
                p.generation
            });
            if let Some(parked) = gone {
                info!(
                    camera = expired.1,
                    "UVC camera unplugged: its client did not come back"
                );
                parked.camera.task.abort();
                usb.changed();
            }
        });
        info!(
            camera = camera.name,
            "UVC camera kept for its client to come back"
        );
        let replaced = self.parked.lock().unwrap().insert(
            key,
            Parked {
                camera,
                expiry: expiry.abort_handle(),
                generation,
            },
        );
        if let Some(replaced) = replaced {
            replaced.expiry.abort();
            replaced.camera.task.abort();
        }
        self.changed();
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
                Ok(stream) => {
                    self.changed();
                    return Ok(Some((taken, stream)));
                }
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
        self.usb.changed();
    }
}

/// What a viewer's devices bring, for its loop.
pub struct UsbFollow {
    pub events: mpsc::UnboundedReceiver<Event>,
    /// What the guest asks of the client's cameras played as UVC devices.
    pub camera_calls: mpsc::UnboundedReceiver<CameraCall>,
    /// What the client's IPP printers ask of it.
    pub ipp_events: mpsc::UnboundedReceiver<IppEvent>,
    /// The slots changed: the device map is to be sent again.
    pub changes: watch::Receiver<u64>,
}

/// What comes from a printer's device: `serial` tells which announcement of the printer it is.
#[derive(Debug)]
pub struct IppEvent {
    printer: u32,
    serial: u64,
    event: Option<ippusb::Event>,
}

/// What comes from a device's slot. `serial` tells which attachment of the device it is: an
/// event of an earlier one, which the client took back, is dropped.
#[derive(Debug)]
pub enum Event {
    /// Bytes QEMU wrote, for the client: they hold as much of the device's budget
    /// ([`TO_CLIENT_BUDGET`]) until the client's connection takes them.
    Data {
        device: u32,
        serial: u64,
        bytes: Vec<u8>,
        held: OwnedSemaphorePermit,
    },
    /// The slot closed on QEMU's side.
    Closed { device: u32, serial: u64 },
}

/// A device of the client in a slot.
struct Attached {
    serial: u64,
    /// The bytes for QEMU, to the relay.
    to_qemu: ToQemu,
    /// The relay, which holds the slot and its stream: aborted when the device goes, which
    /// closes the stream and frees the slot.
    relay: tokio::task::AbortHandle,
    /// The device as the client describes it, and the slot, for the audit trail.
    described: String,
    slot: String,
    /// The client's description, for its device map.
    attach: UsbAttach,
    /// In a session that may attach security keys only: whether it is one.
    keys_only: Option<KeysOnly>,
    _counted: crate::metrics::Held,
}

/// The devices of one viewer.
pub struct ViewerUsb {
    usb: Arc<Usb>,
    account: String,
    audit: audit::Devices,
    /// The devices it may bring.
    allowed: Exchanges,
    /// By the client's id of the device.
    devices: HashMap<u32, Attached>,
    next_serial: u64,
    events: mpsc::UnboundedSender<Event>,
    /// The client's cameras played as UVC devices, by the client's id of the
    /// camera.
    cameras: HashMap<u32, UvcCamera>,
    camera_calls: mpsc::UnboundedSender<CameraCall>,
    /// The client's IPP printers played as IPP-over-USB printers, by the client's id.
    printers: HashMap<u32, IppPrinter>,
    /// The number of the next exchange of any of its printers.
    exchanges: Arc<AtomicU32>,
    /// The printer of each exchange the client answers.
    routes: HashMap<u32, u32>,
    ipp_events: mpsc::UnboundedSender<IppEvent>,
}

/// A client's IPP printer in a slot.
struct IppPrinter {
    serial: u64,
    /// Aborted when the printer goes, which frees its slot.
    task: tokio::task::AbortHandle,
    commands: mpsc::UnboundedSender<ippusb::Command>,
    /// As the audit trail names it, and its slot.
    described: String,
    slot: String,
    /// As the client announced it, for its device map.
    name: String,
    uuid: String,
    _counted: crate::metrics::Held,
}

fn ipp(message: ipp_message::Message) -> IppMessage {
    IppMessage {
        message: Some(message),
    }
}

fn ipp_added(id: u32, error: &str) -> IppMessage {
    ipp(ipp_message::Message::Added(IppPrinterAdded {
        id,
        error: error.to_owned(),
    }))
}

/// What the guest asks of the client's camera `id`. `serial` tells which announcement of it
/// (see [`ViewerUsb::camera_current`]).
#[derive(Debug)]
pub struct CameraCall {
    pub id: u32,
    pub serial: u64,
    pub call: super::uvc::Call,
}

/// Where a camera's calls go: the client's id of the camera, the serial of its announcement and
/// its viewer's channel.
type CallsTo = Arc<Mutex<Option<(u32, u64, mpsc::UnboundedSender<CameraCall>)>>>;

/// A client's camera played as a UVC device.
struct UvcCamera {
    /// Of its last announcement.
    serial: u64,
    /// Aborted when the camera goes, which frees its slot.
    task: tokio::task::AbortHandle,
    /// The client's access units, for the device.
    units: super::uvc::UnitSender,
    /// The client's controls' values, and its coming back, for the device.
    changes: mpsc::UnboundedSender<super::uvc::Change>,
    /// Where what the guest asks of the camera goes: the client's id of the camera and its
    /// viewer's channel; none while the camera waits for its viewer to come back.
    calls_to: CallsTo,
    /// Its name, sizes and controls as the client announced them.
    name: String,
    sizes: Vec<super::uvc::FrameSize>,
    controls: Vec<super::uvc::Control>,
    /// The camera track the client streams it on, while it does.
    mid: Option<String>,
    /// While the guest has it open and every track is used: its turn, the lowest first, and the
    /// format the guest takes.
    waiting: Option<(u64, u32)>,
    /// Its slot.
    slot: String,
}

/// The bytes of a device for QEMU, to its relay, counted until written: at most
/// [`TO_QEMU_LIMIT`] of them wait.
struct ToQemu {
    sender: mpsc::UnboundedSender<Vec<u8>>,
    waiting: Arc<AtomicUsize>,
}

/// More bytes wait for QEMU than [`TO_QEMU_LIMIT`].
#[derive(Debug, PartialEq)]
struct Overloaded;

impl ToQemu {
    /// The sending side, and the relay's.
    fn new() -> (Self, FromClient) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let from_client = FromClient {
            receiver,
            waiting: waiting.clone(),
        };
        (Self { sender, waiting }, from_client)
    }

    /// Give the relay `bytes`, unless that makes too many wait. Only the viewer's loop adds
    /// to the count, so the check holds.
    fn send(&self, bytes: Vec<u8>) -> Result<(), Overloaded> {
        let waiting = self.waiting.load(Ordering::Acquire);
        if waiting.saturating_add(bytes.len()) > TO_QEMU_LIMIT {
            return Err(Overloaded);
        }
        self.waiting.fetch_add(bytes.len(), Ordering::AcqRel);
        // The relay gone, the device is already on its way out.
        let _ = self.sender.send(bytes);
        Ok(())
    }
}

/// The relay's side of [`ToQemu`].
struct FromClient {
    receiver: mpsc::UnboundedReceiver<Vec<u8>>,
    waiting: Arc<AtomicUsize>,
}

impl FromClient {
    async fn recv(&mut self) -> Option<Vec<u8>> {
        self.receiver.recv().await
    }

    /// `bytes` written to QEMU: they no longer wait.
    fn written(&self, bytes: usize) {
        self.waiting.fetch_sub(bytes, Ordering::AcqRel);
    }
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

/// The device map: the devices of a viewer (`mine`) and those kept from earlier connections
/// (`kept`), and the slots `taken` none of them holds, as held by a device the viewer does not
/// know; in the order of the slots' names.
fn device_map(
    usb_slots: u32,
    mine: Vec<GuestDevice>,
    kept: Vec<GuestDevice>,
    taken: impl IntoIterator<Item = String>,
) -> DeviceMap {
    let mut devices = mine;
    devices.extend(kept);
    let known: HashSet<String> = devices.iter().map(|d| d.slot.clone()).collect();
    devices.extend(
        taken
            .into_iter()
            .filter(|slot| !known.contains(slot))
            .map(|slot| GuestDevice {
                slot,
                kept: true,
                device: None,
            }),
    );
    devices.sort_by(|a, b| a.slot.cmp(&b.slot));
    DeviceMap { usb_slots, devices }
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
    /// The VM's `usb_slots` slots and what holds them, for the viewer's client. Its cameras kept
    /// from an earlier connection of its account are named; those of another account are not.
    pub fn device_map(&self, usb_slots: u32) -> DeviceMap {
        let mine = |slot: &str, device: Kind| GuestDevice {
            slot: slot.to_owned(),
            kept: false,
            device: Some(device),
        };
        let mut devices: Vec<GuestDevice> = Vec::new();
        for (&id, attached) in self.devices.iter().filter(|(_, a)| !a.relay.is_finished()) {
            devices.push(mine(
                &attached.slot,
                Kind::Usb(GuestUsbDevice {
                    device: id,
                    vendor_id: attached.attach.vendor_id,
                    product_id: attached.attach.product_id,
                    name: attached.attach.name.clone(),
                }),
            ));
        }
        for (&id, camera) in self.cameras.iter().filter(|(_, c)| !c.task.is_finished()) {
            devices.push(mine(
                &camera.slot,
                Kind::Camera(GuestCamera {
                    id,
                    name: camera.name.clone(),
                    in_use: camera.mid.is_some(),
                }),
            ));
        }
        for (&id, printer) in self.printers.iter().filter(|(_, p)| !p.task.is_finished()) {
            devices.push(mine(
                &printer.slot,
                Kind::Printer(GuestPrinter {
                    id,
                    name: printer.name.clone(),
                    uuid: printer.uuid.clone(),
                }),
            ));
        }
        let kept = self
            .usb
            .parked
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| !p.camera.task.is_finished())
            .map(|((account, name), p)| GuestDevice {
                slot: p.camera.slot.clone(),
                kept: true,
                device: (*account == self.account).then(|| {
                    Kind::Camera(GuestCamera {
                        id: 0,
                        name: name.clone(),
                        in_use: false,
                    })
                }),
            })
            .collect();
        let taken: Vec<String> = self.usb.taken.lock().unwrap().iter().cloned().collect();
        device_map(usb_slots, devices, kept, taken)
    }

    /// A message of the client: the messages to answer it with.
    pub async fn message(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
        let message = UsbClientMessage::decode(bytes)?;
        Ok(match message.message {
            Some(usb_client_message::Message::Attach(attach)) => {
                vec![self.attach(attach).await]
            }
            Some(usb_client_message::Message::Data(UsbData { device, bytes })) => {
                let Some(attached) = self.devices.get_mut(&device) else {
                    debug!(device, "usbredir bytes for no device");
                    return Ok(Vec::new());
                };
                if let Some(keys) = &mut attached.keys_only
                    && let Err(stop) = keys.client_sent(&bytes)
                {
                    return Ok(vec![self.not_a_key(device, stop)]);
                }
                match attached.to_qemu.send(bytes) {
                    Ok(()) => Vec::new(),
                    Err(Overloaded) => {
                        warn!(
                            device = attached.described,
                            limit = TO_QEMU_LIMIT,
                            "USB device taken out: too many of its bytes wait for QEMU"
                        );
                        self.detach(device);
                        vec![encode(usb_server_message::Message::Detached(UsbDetached {
                            device,
                        }))]
                    }
                }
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
        if self.devices.contains_key(&device) {
            return refused(device, "a device of this id is attached already");
        }
        let keys_only = match self.allowed.usb {
            Devices::All => None,
            Devices::SecurityKeys => Some(KeysOnly::default()),
            Devices::None => {
                info!(device = described, "USB device refused: not allowed");
                self.audit.usb(true, &described, None, false);
                return refused(device, "USB devices are not allowed in this session");
            }
        };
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
        let (to_qemu, from_client) = ToQemu::new();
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
                attach,
                keys_only,
                _counted: crate::metrics::usb_device(),
            },
        );
        encode(usb_server_message::Message::Attached(UsbAttached {
            device,
        }))
    }

    /// The device is not a security key, all the session may attach, or does not say what it is:
    /// it leaves before the guest sees it. The message that tells the client.
    fn not_a_key(&mut self, device: u32, stop: Stop) -> Vec<u8> {
        if let Some(described) = self.devices.get(&device).map(|a| a.described.clone()) {
            warn!(
                device = described,
                ?stop,
                "USB device refused: only security keys are allowed"
            );
            self.audit.usb(true, &described, None, false);
        }
        self.detach(device);
        encode(usb_server_message::Message::Detached(UsbDetached {
            device,
        }))
    }

    /// Unplug the cameras this account's last session left in the guest, if this one may bring
    /// none.
    pub fn unplug_refused(&self) {
        if self.allowed.camera {
            return;
        }
        let mut gone = false;
        self.usb
            .parked
            .lock()
            .unwrap()
            .retain(|(account, name), parked| {
                let keep = *account != self.account;
                if !keep {
                    info!(camera = name, "UVC camera unplugged: not allowed any more");
                    parked.expiry.abort();
                    parked.camera.task.abort();
                    gone = true;
                }
                keep
            });
        if gone {
            self.usb.changed();
        }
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

    /// An event of a device's slot: the messages it makes for the client, each with what it
    /// holds of the device's budget until sent.
    pub fn event(&mut self, event: Event) -> Vec<(Vec<u8>, Option<OwnedSemaphorePermit>)> {
        let current = |devices: &HashMap<u32, Attached>, device: u32, serial: u64| -> bool {
            devices.get(&device).is_some_and(|a| a.serial == serial)
        };
        match event {
            Event::Data {
                device,
                serial,
                bytes,
                held,
            } if current(&self.devices, device, serial) => {
                if let Some(keys) = self
                    .devices
                    .get_mut(&device)
                    .and_then(|a| a.keys_only.as_mut())
                    && let Err(stop) = keys.qemu_sent(&bytes)
                {
                    return vec![(self.not_a_key(device, stop), None)];
                }
                vec![(
                    encode(usb_server_message::Message::Data(UsbData { device, bytes })),
                    Some(held),
                )]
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
                vec![(
                    encode(usb_server_message::Message::Detached(UsbDetached {
                        device,
                    })),
                    None,
                )]
            }
            // An earlier attachment's.
            _ => Vec::new(),
        }
    }

    /// Show the client's camera `id` in the guest as a UVC camera, in a free slot;
    /// or, if this account's last viewer left it in the guest with the same sizes and
    /// controls, take that one back: the guest read its descriptors already.
    pub async fn camera(
        &mut self,
        id: u32,
        name: String,
        sizes: Vec<super::uvc::FrameSize>,
        controls: Vec<super::uvc::Control>,
    ) -> Result<(), String> {
        if sizes.is_empty() {
            return Err(
                "no format the guest takes (even sizes up to 1920x1080, 1 to 120 frames a second)"
                    .into(),
            );
        }
        if announced(&mut self.cameras, id) {
            return Err("this camera id is announced already".into());
        }
        if !self.allowed.camera {
            info!(camera = name, "UVC camera refused: not allowed");
            let described = format!("{name} (UVC camera)");
            self.audit.usb(true, &described, None, false);
            return Err("cameras are not allowed in this session".into());
        }
        let key = (self.account.clone(), name.clone());
        let parked = self.usb.parked.lock().unwrap().remove(&key);
        // Not one whose slot closed meanwhile (the VM stopped).
        let parked = parked.and_then(|p| {
            let same = p.camera.sizes == sizes
                && same_controls(&p.camera.controls, &controls)
                && !p.camera.task.is_finished();
            if !same {
                // Another camera now under that name: the guest's one goes, this one comes.
                info!(
                    camera = name,
                    "UVC camera unplugged: its client came back changed"
                );
                p.expiry.abort();
                p.camera.task.abort();
            }
            same.then_some(p)
        });
        let serial = self.next_serial;
        self.next_serial += 1;
        if let Some(mut parked) = parked {
            parked.expiry.abort();
            info!(camera = name, "UVC camera taken back");
            parked.camera.serial = serial;
            *parked.camera.calls_to.lock().unwrap() = Some((id, serial, self.camera_calls.clone()));
            let _ = parked
                .camera
                .changes
                .send(super::uvc::Change::Back(controls));
            self.cameras.insert(id, parked.camera);
            self.usb.changed();
            return Ok(());
        }
        let described = format!(
            "{:04x}:{:04x} {name} (UVC camera)",
            super::uvc::VENDOR_ID,
            super::uvc::PRODUCT_ID
        );
        let (taken, stream) = match self.usb.plug().await {
            Ok(Some(plugged)) => plugged,
            Ok(None) => {
                self.audit.usb(true, &described, None, false);
                info!(camera = name, "UVC camera not shown: no free USB slot");
                return Err("no free USB slot in the VM".into());
            }
            Err(e) => {
                let e = format!("{e:#}");
                warn!(camera = name, error = e, "UVC camera not shown");
                self.audit.usb(true, &described, None, false);
                return Err(e);
            }
        };
        info!(
            camera = name,
            slot = taken.id,
            sizes = sizes.len(),
            "UVC camera plugged"
        );
        let slot = taken.id.clone();
        let audited = AuditedCamera::new(self.audit.clone(), described, slot.clone());
        let serial_number = format!("QDW{id:04}");
        let shown = name.clone();
        let (units_tx, units) = super::uvc::units();
        let (changes_tx, changes) = mpsc::unbounded_channel();
        let (calls_tx, mut calls) = mpsc::unbounded_channel();
        let calls_to: CallsTo = Arc::new(Mutex::new(Some((id, serial, self.camera_calls.clone()))));
        let forward_to = calls_to.clone();
        let device_sizes = sizes.clone();
        let kept_sizes = sizes;
        let kept_controls = controls.clone();
        let task = tokio::spawn(async move {
            let forward = async {
                while let Some(call) = calls.recv().await {
                    if let Some((id, serial, to)) = &*forward_to.lock().unwrap() {
                        let (id, serial) = (*id, *serial);
                        let _ = to.send(CameraCall { id, serial, call });
                    }
                }
            };
            tokio::join!(
                super::uvc::run(
                    stream,
                    shown,
                    serial_number,
                    device_sizes,
                    controls,
                    units,
                    changes,
                    calls_tx
                ),
                forward
            );
            drop(audited);
            drop(taken);
        });
        self.cameras.insert(
            id,
            UvcCamera {
                serial,
                task: task.abort_handle(),
                units: units_tx,
                changes: changes_tx,
                calls_to,
                name,
                sizes: kept_sizes,
                controls: kept_controls,
                mid: None,
                waiting: None,
                slot,
            },
        );
        Ok(())
    }

    /// The client's camera `id` leaves the guest.
    pub fn camera_removed(&mut self, id: u32) {
        if let Some(camera) = self.cameras.remove(&id) {
            camera.task.abort();
        }
    }

    /// Whether camera `id` is still the one announced under `serial`: a call of an earlier one,
    /// removed or announced again meanwhile, is not for it.
    pub fn camera_current(&self, id: u32, serial: u64) -> bool {
        self.cameras.get(&id).is_some_and(|c| c.serial == serial)
    }

    /// The guest opened camera `id`, in `format`: the track of `mids` the client is to stream it
    /// on (see [`start`]); none while other cameras use them all.
    pub fn camera_start(&mut self, id: u32, format: u32, mids: &[String]) -> Option<String> {
        let mid = start(&mut self.cameras, id, format, mids)?;
        self.usb.changed();
        Some(mid)
    }

    /// The camera that waited the longest for a track, if one of `mids` is free now: its id, the
    /// format the guest takes, and its track.
    pub fn camera_next(&mut self, mids: &[String]) -> Option<(u32, u32, String)> {
        let next = start_waiting(&mut self.cameras, mids)?;
        self.usb.changed();
        Some(next)
    }

    /// The guest closed camera `id`: its track is free, or it waits for none any more.
    pub fn camera_stopped(&mut self, id: u32) {
        if let Some(camera) = self.cameras.get_mut(&id) {
            camera.mid = None;
            camera.waiting = None;
            self.usb.changed();
        }
    }

    /// The client says the mode and value of one of camera `id`'s controls.
    pub fn camera_control(&self, id: u32, value: super::uvc::ControlSet) {
        if let Some(camera) = self.cameras.get(&id) {
            let _ = camera.changes.send(super::uvc::Change::Control(value));
        }
    }

    /// The track camera `id` streams on.
    pub fn camera_mid(&self, id: u32) -> Option<String> {
        self.cameras.get(&id).and_then(|c| c.mid.clone())
    }

    /// An access unit came on the camera track of `mid`: to the UVC device it feeds,
    /// if one does. Dropped if the device is behind: it asks for a keyframe.
    pub fn camera_unit(&self, mid: &str, unit: &[u8]) {
        if let Some(camera) = self
            .cameras
            .values()
            .find(|c| c.mid.as_deref() == Some(mid))
        {
            camera.units.send(unit);
        }
    }

    /// A message of the client on the "ipp" channel: the messages to answer it with.
    pub async fn ipp_message(&mut self, message: IppMessage) -> Vec<IppMessage> {
        use ippusb::Command;
        let command = match message.message {
            Some(ipp_message::Message::Announce(announce)) => {
                let id = announce.id;
                // A printer of this id whose slot closed, its end not handled yet: it ends now,
                // before the new one takes its place.
                let mut out = if self.printers.get(&id).is_some_and(|p| p.task.is_finished()) {
                    self.ipp_printer_ended(id)
                } else {
                    Vec::new()
                };
                let error = self.ipp_printer(announce).await.err().unwrap_or_default();
                out.push(ipp_added(id, &error));
                return out;
            }
            Some(ipp_message::Message::Remove(remove)) => {
                self.ipp_printer_removed(remove.id);
                return Vec::new();
            }
            Some(ipp_message::Message::Response(r)) => {
                self.routes.get(&r.exchange).copied().map(|printer| {
                    self.routes.remove(&r.exchange);
                    let command = Command::Response {
                        exchange: r.exchange,
                        http_status: r.http_status,
                        body: r.body,
                        error: r.error,
                        content_type: r.content_type,
                    };
                    (printer, command)
                })
            }
            Some(ipp_message::Message::Ack(a)) => self.routes.get(&a.exchange).map(|&printer| {
                let command = Command::Ack {
                    exchange: a.exchange,
                    bytes: a.bytes,
                };
                (printer, command)
            }),
            Some(ipp_message::Message::ResponseHead(h)) => {
                self.routes.get(&h.exchange).map(|&printer| {
                    let command = Command::ResponseHead {
                        exchange: h.exchange,
                        http_status: h.http_status,
                        content_type: h.content_type,
                        location: h.location,
                        length: h.length,
                    };
                    (printer, command)
                })
            }
            Some(ipp_message::Message::ResponseData(d)) => {
                self.routes.get(&d.exchange).map(|&printer| {
                    let command = Command::ResponseData {
                        exchange: d.exchange,
                        data: d.data,
                    };
                    (printer, command)
                })
            }
            Some(ipp_message::Message::ResponseEnd(e)) => {
                self.routes.remove(&e.exchange).map(|printer| {
                    (
                        printer,
                        Command::ResponseEnd {
                            exchange: e.exchange,
                        },
                    )
                })
            }
            Some(ipp_message::Message::Abort(a)) => {
                self.routes.remove(&a.exchange).map(|printer| {
                    (
                        printer,
                        Command::Abort {
                            exchange: a.exchange,
                        },
                    )
                })
            }
            // Server to client only, put together already, or empty.
            _ => None,
        };
        match command {
            Some((printer, command)) => {
                if let Some(printer) = self.printers.get(&printer) {
                    let _ = printer.commands.send(command);
                }
            }
            None => debug!("IPP message for no exchange"),
        }
        Vec::new()
    }

    /// Show the client's printer in the guest as an IPP-over-USB printer, in a free slot.
    /// Without the right to scan, it comes without its scanner; without the right to print, the
    /// scanner alone works.
    async fn ipp_printer(&mut self, mut announce: IppPrinterAnnounce) -> Result<(), String> {
        let id = announce.id;
        let printing = self.allowed.printing;
        if !self.allowed.scanning && !announce.escl.is_empty() {
            info!(printer = announce.name, "its scanner left out: not allowed");
            announce.escl.clear();
        }
        let kind = if announce.escl.is_empty() {
            "IPP printer"
        } else {
            "IPP printer and scanner"
        };
        let described = format!(
            "{:04x}:{:04x} {} ({kind})",
            ippusb::VENDOR,
            ippusb::PRODUCT,
            announce.name
        );
        if self
            .printers
            .get(&id)
            .is_some_and(|p| !p.task.is_finished())
        {
            return Err("a printer of this id is announced already".into());
        }
        if !printing && announce.escl.is_empty() {
            info!(printer = described, "IPP printer refused: not allowed");
            self.audit.usb(true, &described, None, false);
            return Err("printing is not allowed in this session".into());
        }
        let real = super::ipp::Uri::parse(&announce.uri)
            .ok_or("the printer's URI is no ipp:// or ipps:// URI")?;
        let escl = match announce.escl.as_str() {
            "" => None,
            root => Some(
                super::ipp::EsclRoot::parse(root)
                    .ok_or("the scanner's eSCL root is no http:// or https:// URL")?,
            ),
        };
        let identity = ippusb::Identity::new(&announce.device_id, &announce.uuid)?;
        let (taken, stream) = match self.usb.plug().await {
            Ok(Some(plugged)) => plugged,
            Ok(None) => {
                info!(printer = described, "IPP printer refused: no free slot");
                self.audit.usb(true, &described, None, false);
                return Err("no free USB slot in the VM".into());
            }
            Err(e) => {
                warn!(printer = described, error = %format!("{e:#}"), "IPP printer not plugged");
                self.audit.usb(true, &described, None, false);
                return Err("the VM's USB slots cannot be reached".into());
            }
        };
        let serial = self.next_serial;
        self.next_serial += 1;
        let slot = taken.id.clone();
        info!(
            printer = described,
            slot,
            uri = announce.uri,
            escl = announce.escl,
            make = identity.manufacturer,
            model = identity.model,
            "IPP printer plugged"
        );
        self.audit.usb(true, &described, Some(&slot), true);
        let (commands, commands_rx) = mpsc::unbounded_channel();
        let events = self.ipp_events.clone();
        let exchanges = self.exchanges.clone();
        let task = tokio::spawn(async move {
            let emit = |event| {
                let _ = events.send(IppEvent {
                    printer: id,
                    serial,
                    event: Some(event),
                });
            };
            if let Err(e) = ippusb::run(
                stream,
                identity,
                real,
                escl,
                printing,
                exchanges,
                commands_rx,
                emit,
            )
            .await
            {
                warn!(printer = id, error = %format!("{e:#}"), "IPP printer stopped");
            }
            drop(taken);
            let _ = events.send(IppEvent {
                printer: id,
                serial,
                event: None,
            });
        });
        self.printers.insert(
            id,
            IppPrinter {
                serial,
                task: task.abort_handle(),
                commands,
                described,
                slot,
                name: announce.name,
                uuid: announce.uuid,
                _counted: crate::metrics::ipp_printer(),
            },
        );
        Ok(())
    }

    /// The client's printer `id` leaves the guest.
    fn ipp_printer_removed(&mut self, id: u32) {
        if let Some(printer) = self.printers.remove(&id) {
            printer.task.abort();
            self.routes.retain(|_, p| *p != id);
            info!(
                printer = printer.described,
                slot = printer.slot,
                "IPP printer unplugged"
            );
            self.audit
                .usb(false, &printer.described, Some(&printer.slot), true);
        }
    }

    /// Printer `printer`'s slot closed: it goes, and the client's exchanges with it end.
    fn ipp_printer_ended(&mut self, printer: u32) -> Vec<IppMessage> {
        let mut out = Vec::new();
        self.routes.retain(|&exchange, &mut p| {
            if p == printer {
                out.push(ipp(ipp_message::Message::Abort(IppAbort { exchange })));
            }
            p != printer
        });
        if let Some(gone) = self.printers.remove(&printer) {
            info!(
                printer = gone.described,
                slot = gone.slot,
                "IPP printer's slot closed"
            );
            self.audit
                .usb(false, &gone.described, Some(&gone.slot), true);
        }
        out
    }

    /// What a printer's device asks of the client: the messages for it, each with what it holds
    /// of the printer's budget until the client's connection takes it.
    pub fn ipp_event(
        &mut self,
        event: IppEvent,
    ) -> Vec<(IppMessage, Option<OwnedSemaphorePermit>)> {
        use ippusb::Event;
        let IppEvent {
            printer,
            serial,
            event,
        } = event;
        if self
            .printers
            .get(&printer)
            .is_none_or(|p| p.serial != serial)
        {
            // An earlier announcement's.
            return Vec::new();
        }
        let Some(event) = event else {
            let mut out = self.ipp_printer_ended(printer);
            out.push(ipp_added(printer, "the printer left the VM"));
            return out.into_iter().map(|m| (m, None)).collect();
        };
        let (message, held) = match event {
            Event::Request {
                exchange,
                operation,
                document,
                held,
            } => {
                self.routes.insert(exchange, printer);
                let request = IppRequest {
                    exchange,
                    printer_id: printer,
                    operation,
                    document,
                };
                (ipp_message::Message::Request(request), held.into_permit())
            }
            Event::Data {
                exchange,
                data,
                held,
            } => (
                ipp_message::Message::RequestData(IppRequestData { exchange, data }),
                held.into_permit(),
            ),
            Event::End { exchange } => (
                ipp_message::Message::RequestEnd(IppRequestEnd { exchange }),
                None,
            ),
            Event::Abort { exchange } => {
                self.routes.remove(&exchange);
                (ipp_message::Message::Abort(IppAbort { exchange }), None)
            }
            Event::Fetch {
                exchange,
                uri,
                held,
            } => {
                self.routes.insert(exchange, printer);
                let fetch = IppFetch {
                    exchange,
                    printer_id: printer,
                    uri,
                };
                (ipp_message::Message::Fetch(fetch), held.into_permit())
            }
            Event::HttpRequest {
                exchange,
                method,
                path,
                query,
                content_type,
                body,
                held,
            } => {
                self.routes.insert(exchange, printer);
                let request = IppHttpRequest {
                    exchange,
                    printer_id: printer,
                    method,
                    path,
                    query,
                    content_type,
                    body,
                };
                (
                    ipp_message::Message::HttpRequest(request),
                    held.into_permit(),
                )
            }
            Event::ResponseAck { exchange, bytes } => (
                ipp_message::Message::ResponseAck(IppResponseAck { exchange, bytes }),
                None,
            ),
        };
        vec![(ipp(message), held)]
    }

    /// The session ends: every device leaves the guest.
    pub fn release(&mut self) {
        let printers: Vec<u32> = self.printers.keys().copied().collect();
        for printer in printers {
            self.ipp_printer_removed(printer);
        }
        for (_, camera) in self.cameras.drain() {
            self.usb.park(&self.account, camera);
        }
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
/// [`MAX_CHUNK`] bytes, each one data channel message, within [`TO_CLIENT_BUDGET`]. Holds the
/// slot (`_taken`) until it ends: when the slot closes on QEMU's side (told as
/// [`Event::Closed`]), or when aborted.
async fn relay<T>(
    stream: UnixStream,
    mut from_client: FromClient,
    events: mpsc::UnboundedSender<Event>,
    device: u32,
    serial: u64,
    _taken: T,
) {
    let (mut from_qemu, mut to_qemu) = stream.into_split();
    // What QEMU wrote and the client's connection did not take yet: each piece holds as many
    // permits as it has bytes. The events then hold at most the budget, and one piece.
    let budget = Arc::new(Semaphore::new(TO_CLIENT_BUDGET));
    let reading = async {
        let mut buffer = vec![0; MAX_CHUNK];
        loop {
            match from_qemu.read(&mut buffer).await {
                Ok(0) => break,
                Ok(n) => {
                    // Not read further until there is room: QEMU waits too. MAX_CHUNK fits
                    // in u32, and the semaphore is never closed.
                    let Ok(held) = budget.clone().acquire_many_owned(n as u32).await else {
                        break;
                    };
                    let event = Event::Data {
                        device,
                        serial,
                        bytes: buffer[..n].to_vec(),
                        held,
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
            from_client.written(bytes.len());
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

    /// A camera of the guest, running `task`, for the tests.
    fn uvc_camera(task: tokio::task::JoinHandle<()>) -> UvcCamera {
        UvcCamera {
            serial: 0,
            task: task.abort_handle(),
            units: super::super::uvc::units().0,
            changes: mpsc::unbounded_channel().0,
            calls_to: Arc::new(Mutex::new(None)),
            name: "Camera".into(),
            sizes: Vec::new(),
            controls: Vec::new(),
            mid: None,
            waiting: None,
            slot: "charredir0".into(),
        }
    }

    /// The device map: the viewer's devices, the kept ones, and the other slots taken, in the
    /// order of the slots' names.
    #[test]
    fn a_device_map_names_every_slot_taken() {
        let device = |slot: &str, kept: bool, name: &str| GuestDevice {
            slot: slot.into(),
            kept,
            device: Some(Kind::Camera(GuestCamera {
                id: 0,
                name: name.into(),
                in_use: false,
            })),
        };
        let map = device_map(
            4,
            vec![device("charredir2", false, "mine")],
            vec![device("charredir0", true, "kept")],
            ["charredir0", "charredir1", "charredir2"].map(String::from),
        );
        assert_eq!(map.usb_slots, 4);
        assert_eq!(
            map.devices,
            [
                device("charredir0", true, "kept"),
                GuestDevice {
                    slot: "charredir1".into(),
                    kept: true,
                    device: None,
                },
                device("charredir2", false, "mine"),
            ]
        );
    }

    /// A camera announced again while it runs is refused; one whose task ended is replaced.
    #[tokio::test]
    async fn an_ended_camera_can_be_announced_again() {
        let mut cameras = HashMap::new();
        cameras.insert(1, uvc_camera(tokio::spawn(std::future::pending())));
        assert!(announced(&mut cameras, 1));
        assert!(!announced(&mut cameras, 2));
        let ended = tokio::spawn(async {});
        tokio::task::yield_now().await;
        while !ended.is_finished() {
            tokio::task::yield_now().await;
        }
        cameras.insert(1, uvc_camera(ended));
        assert!(!announced(&mut cameras, 1));
        assert!(cameras.is_empty());
    }

    /// A camera past the last track waits for one, in turn, and takes the first that is free.
    #[tokio::test]
    async fn cameras_wait_for_a_track() {
        let mids = ["a", "b"].map(String::from);
        let mut cameras: HashMap<u32, UvcCamera> = (1..=4)
            .map(|id| (id, uvc_camera(tokio::spawn(async {}))))
            .collect();
        assert_eq!(start(&mut cameras, 1, 0, &mids).as_deref(), Some("a"));
        assert_eq!(start(&mut cameras, 2, 0, &mids).as_deref(), Some("b"));
        // Another format on the same track.
        assert_eq!(start(&mut cameras, 1, 1, &mids).as_deref(), Some("a"));
        assert_eq!(start(&mut cameras, 4, 0, &mids), None);
        assert_eq!(start(&mut cameras, 3, 5, &mids), None);
        // Another format while it waits: its turn stays.
        assert_eq!(start(&mut cameras, 4, 7, &mids), None);
        assert_eq!(start_waiting(&mut cameras, &mids), None);
        cameras.get_mut(&2).unwrap().mid = None;
        let next = start_waiting(&mut cameras, &mids);
        assert_eq!(next, Some((4, 7, "b".into())));
        assert_eq!(start_waiting(&mut cameras, &mids), None);
        cameras.remove(&1);
        let next = start_waiting(&mut cameras, &mids);
        assert_eq!(next, Some((3, 5, "a".into())));
        cameras.remove(&3);
        assert_eq!(start_waiting(&mut cameras, &mids), None, "none waits");
        assert_eq!(start(&mut cameras, 9, 0, &mids), None, "no such camera");
    }

    /// An expiry removes the camera it was started for, not one parked after it under the
    /// same key.
    #[test]
    fn an_expiry_removes_only_its_own() {
        let key = ("user".to_string(), "Camera".to_string());
        let mut parked = HashMap::from([(key.clone(), 2u64)]);
        assert_eq!(expire(&mut parked, &key, 1, |&g| g), None);
        assert_eq!(parked.get(&key), Some(&2));
        assert_eq!(expire(&mut parked, &key, 2, |&g| g), Some(2));
        assert!(parked.is_empty());
        assert_eq!(expire(&mut parked, &key, 2, |&g| g), None);
    }

    /// The devices of a viewer allowed `exchanges`, and the VM's end of its bus.
    async fn viewer(exchanges: Exchanges) -> (Arc<Usb>, ViewerUsb, zbus::Connection) {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let (vm, connection) = tokio::try_join!(
            zbus::connection::Builder::unix_stream(theirs)
                .server(zbus::Guid::generate())
                .p2p()
                .build(),
            zbus::connection::Builder::unix_stream(ours).p2p().build(),
        )
        .unwrap();
        let usb = Usb::new(connection);
        let audit = audit::Client::new("alice", "vm", None).session(false);
        let (viewer, _) = usb.viewer("alice".into(), audit.devices(), exchanges);
        (usb, viewer, vm)
    }

    /// What the client is answered to a USB device, a camera, a printer, and a printer with its
    /// scanner: whether each is refused as not allowed. The VM's bus is closed: what is allowed
    /// fails there, with another reason.
    async fn refusals(exchanges: Exchanges) -> [bool; 4] {
        let (_usb, mut viewer, vm) = viewer(exchanges).await;
        vm.close().await.unwrap();
        let attach = UsbClientMessage {
            message: Some(usb_client_message::Message::Attach(UsbAttach::default())),
        };
        let answer = viewer.message(&attach.encode_to_vec()).await.unwrap();
        let answer = UsbServerMessage::decode(&answer[0][..]).unwrap().message;
        let Some(usb_server_message::Message::Refused(usb)) = answer else {
            panic!("{answer:?}");
        };
        let size = super::super::uvc::FrameSize::new(0, 640, 480, 30, 1).unwrap();
        let camera = viewer.camera(1, "Camera".into(), vec![size], Vec::new());
        let camera = camera.await.unwrap_err();
        let mut printer = async |id, escl: &str| {
            let announce = IppPrinterAnnounce {
                id,
                uri: "ipp://10.0.0.5/ipp/print".into(),
                device_id: "MFG:HP;MDL:X;".into(),
                name: "Printer".into(),
                escl: escl.into(),
                ..Default::default()
            };
            viewer.ipp_printer(announce).await.unwrap_err()
        };
        let alone = printer(1, "").await;
        let scanner = printer(2, "http://10.0.0.5/eSCL").await;
        [usb.reason, camera, alone, scanner].map(|e| e.contains("not allowed"))
    }

    /// Each device is refused without its own right, and by that right alone.
    #[tokio::test]
    async fn devices_not_allowed_are_refused() {
        assert_eq!(refusals(Exchanges::ALL).await, [false; 4]);
        assert_eq!(refusals(Exchanges::default()).await, [true; 4]);
        let with = |change: fn(&mut Exchanges)| {
            let mut exchanges = Exchanges::default();
            change(&mut exchanges);
            refusals(exchanges)
        };
        let usb = with(|e| e.usb = Devices::All).await;
        assert_eq!(usb, [false, true, true, true]);
        let keys = with(|e| e.usb = Devices::SecurityKeys).await;
        assert_eq!(keys, [false, true, true, true]);
        let camera = with(|e| e.camera = true).await;
        assert_eq!(camera, [true, false, true, true]);
        let printing = with(|e| e.printing = true).await;
        assert_eq!(printing, [true, true, false, false]);
        // A printer's scanner alone.
        let scanning = with(|e| e.scanning = true).await;
        assert_eq!(scanning, [true, true, true, false]);
    }

    /// A device attached in a session for security keys only: one that is not leaves before
    /// QEMU gets what it is.
    #[tokio::test]
    async fn a_device_that_is_no_key_leaves() {
        use super::super::usbredir::{encode as packet, hello, packet as kind};
        let keys = Exchanges {
            usb: Devices::SecurityKeys,
            ..Default::default()
        };
        let (_usb, mut viewer, _vm) = viewer(keys).await;
        let (to_qemu, mut from_client) = ToQemu::new();
        viewer.devices.insert(
            1,
            Attached {
                serial: 0,
                to_qemu,
                relay: tokio::spawn(std::future::pending::<()>()).abort_handle(),
                described: "0781:5567 Stick".into(),
                slot: "charredir0".into(),
                attach: UsbAttach::default(),
                keys_only: Some(KeysOnly::default()),
                _counted: crate::metrics::usb_device(),
            },
        );
        let held = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        let from_qemu = viewer.event(Event::Data {
            device: 1,
            serial: 0,
            bytes: hello(),
            held,
        });
        assert_eq!(from_qemu.len(), 1);
        let data = |bytes| {
            UsbClientMessage {
                message: Some(usb_client_message::Message::Data(UsbData {
                    device: 1,
                    bytes,
                })),
            }
            .encode_to_vec()
        };
        assert!(viewer.message(&data(hello())).await.unwrap().is_empty());
        assert_eq!(from_client.recv().await.unwrap(), hello());
        // One interface, of mass storage.
        let mut info = vec![0; 132];
        info[0] = 1;
        info[4 + 32] = 0x08;
        let stick = data(packet(kind::INTERFACE_INFO, 0, true, &info));
        let told = viewer.message(&stick).await.unwrap();
        let told = UsbServerMessage::decode(&told[0][..]).unwrap().message;
        assert!(matches!(
            told,
            Some(usb_server_message::Message::Detached(UsbDetached {
                device: 1
            }))
        ));
        assert!(viewer.devices.is_empty());
        assert_eq!(from_client.recv().await, None, "QEMU got the interfaces");
    }

    /// A camera the account's last session left in the guest goes when this one may bring none;
    /// another account's stays.
    #[tokio::test]
    async fn a_camera_not_allowed_any_more_is_unplugged() {
        let (usb, allowed, _vm) = viewer(Exchanges::ALL).await;
        for account in ["alice", "bob"] {
            usb.park(account, uvc_camera(tokio::spawn(std::future::pending())));
        }
        allowed.unplug_refused();
        assert_eq!(usb.parked.lock().unwrap().len(), 2);
        let audit = audit::Client::new("alice", "vm", None).session(false);
        let (refused, _) = usb.viewer("alice".into(), audit.devices(), Exchanges::default());
        refused.unplug_refused();
        let left: Vec<String> = usb
            .parked
            .lock()
            .unwrap()
            .keys()
            .map(|(account, _)| account.clone())
            .collect();
        assert_eq!(left, ["bob"]);
    }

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

    #[test]
    fn bytes_for_qemu_wait_within_the_limit() {
        let (to_qemu, from_client) = ToQemu::new();
        let chunk = vec![0; MAX_CHUNK];
        let fit = TO_QEMU_LIMIT / MAX_CHUNK;
        for _ in 0..fit {
            assert_eq!(to_qemu.send(chunk.clone()), Ok(()));
        }
        assert_eq!(to_qemu.send(chunk.clone()), Err(Overloaded));
        // QEMU took one: there is room for one more.
        from_client.written(MAX_CHUNK);
        assert_eq!(to_qemu.send(chunk.clone()), Ok(()));
        assert_eq!(to_qemu.send(chunk), Err(Overloaded));
    }

    /// What QEMU writes stops being read while the client's connection holds the budget, and
    /// comes whole and in order once it takes it.
    #[tokio::test]
    async fn qemu_waits_for_the_client() {
        let (ours, mut qemu) = UnixStream::pair().unwrap();
        let (_to_qemu, from_client) = ToQemu::new();
        let (events_tx, mut events) = mpsc::unbounded_channel();
        tokio::spawn(relay(ours, from_client, events_tx, 1, 0, ()));
        let sent: Vec<u8> = (0..3 * TO_CLIENT_BUDGET).map(|i| i as u8).collect();
        let writer = {
            let sent = sent.clone();
            tokio::spawn(async move { qemu.write_all(&sent).await.map(|()| qemu) })
        };

        // Nothing taken: the events stop at the budget.
        let mut held = Vec::new();
        let mut received = Vec::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(200), events.recv()).await
        {
            let Event::Data { bytes, held: h, .. } = event else {
                panic!("the slot closed");
            };
            received.extend_from_slice(&bytes);
            held.push(h);
        }
        assert!(received.len() <= TO_CLIENT_BUDGET, "{}", received.len());
        assert!(
            received.len() > TO_CLIENT_BUDGET - MAX_CHUNK,
            "{}",
            received.len()
        );

        // Taken as it comes: the rest follows.
        drop(held);
        while received.len() < sent.len() {
            match events.recv().await.unwrap() {
                Event::Data { bytes, .. } => received.extend_from_slice(&bytes),
                Event::Closed { .. } => panic!("the slot closed"),
            }
        }
        assert!(received == sent);
        writer.await.unwrap().unwrap();
    }

    /// What the client sends reaches QEMU, and no longer counts once written.
    #[tokio::test]
    async fn the_client_s_bytes_reach_qemu() {
        let (ours, mut qemu) = UnixStream::pair().unwrap();
        let (to_qemu, from_client) = ToQemu::new();
        let (events_tx, _events) = mpsc::unbounded_channel();
        tokio::spawn(relay(ours, from_client, events_tx, 1, 0, ()));
        to_qemu.send(b"hello".to_vec()).unwrap();
        let mut got = [0; 5];
        qemu.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while to_qemu.waiting.load(Ordering::Acquire) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the written bytes still counted");
    }
}
