// SPDX-License-Identifier: MPL-2.0

//! The clipboard between the guest (through the guest agent) and the viewers.
//!
//! Whoever copied last owns the clipboard and announces the types it holds; the data move only
//! when someone pastes. When the guest copies, every viewer is told; when a viewer copies, the
//! guest is told, and asks that viewer for the data when an application pastes.
//!
//! Files and directories go as RDP sends them: the owner gives the file list, then the contents
//! of each file piece by piece, on request; a long paste locks the content while it reads. The
//! agent speaks the Windows format of the list (CLIPRDR_FILELIST), the viewers our
//! ClipboardFileList: the server translates.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::host::exchanges::Exchanges;
use anyhow::{Result, bail};
use futures_util::StreamExt;
use qdw_protocol::v1::{
    ClipboardData, ClipboardFile, ClipboardFileData, ClipboardFileList, ClipboardFileRequest,
    ClipboardGrab, ClipboardLock, ClipboardMessage, ClipboardRelease, ClipboardRequest,
    ClipboardUnlock, clipboard_message::Message,
};
use qdw_protocol::{FILE_LIST_MIME, MAX_CHUNK, MAX_CLIPBOARD, MAX_FILE_PIECE, Message as _};
use qdw_qemu::agent::{self, ClipboardProxy, FileClipboardProxy, file_contents, mime};
use qdw_qemu::files::{self, File};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tracing::{debug, warn};

/// How long the guest waits for a viewer's data before giving up on a paste.
const PASTE_TIMEOUT: Duration = Duration::from_secs(10);

/// The types that go between the guest and the viewers: the agent's name, ours.
const SHARED: [(&str, &str); 3] = [
    (mime::TEXT, mime::TEXT),
    (mime::PNG, mime::PNG),
    (mime::FILE_LIST, FILE_LIST_MIME),
];

/// Those of `mimes`, named either way, that may pass: text and images if `data`, file lists if
/// `files`.
fn allowed(mut mimes: Vec<String>, data: bool, files: bool) -> Vec<String> {
    mimes.retain(|mime| {
        if mime == mime::FILE_LIST || mime == FILE_LIST_MIME {
            files
        } else {
            data
        }
    });
    mimes
}

/// The agent's types, as the viewers know them.
fn from_agent(mimes: &[String]) -> Vec<String> {
    known(mimes, SHARED)
}

/// The viewers' types, as the agent knows them.
fn to_agent(mimes: &[String]) -> Vec<String> {
    known(mimes, SHARED.map(|(agent, ours)| (ours, agent)))
}

/// Those of `mimes` that `types` knows, as it translates them: in their order, each once, so
/// that a list is never longer than ours.
fn known(mimes: &[String], types: [(&str, &str); 3]) -> Vec<String> {
    let mut known: Vec<String> = Vec::new();
    for mime in mimes {
        if let Some((_, to)) = types.iter().find(|(from, _)| from == mime)
            && !known.iter().any(|k| k == to)
        {
            known.push(to.to_string());
        }
    }
    known
}

/// The guest agent's clipboard interfaces, while it is connected.
#[derive(Clone)]
struct Agent {
    clipboard: ClipboardProxy<'static>,
    files: FileClipboardProxy<'static>,
}

/// Clipboard data and its type (the agent's), or nothing when the owner had nothing to give.
type DataReply = oneshot::Sender<Option<(String, Vec<u8>)>>;

/// A file's size (8 bytes, little endian, as the agent returns it) or piece, or nothing.
type FileReply = oneshot::Sender<Option<Vec<u8>>>;

/// What the guest asks of the viewer that owns the clipboard.
pub enum HostCall {
    /// The data, in the first of these types (the agent's) the viewer has.
    Data {
        mimes: Vec<String>,
        reply: DataReply,
    },
    /// The size or a piece of a file of the list.
    File {
        request: FilePiece,
        reply: FileReply,
    },
    Lock(u32),
    Unlock(u32),
}

/// A file request, as the agent and RDP make it.
pub struct FilePiece {
    index: u32,
    size: bool,
    offset: u64,
    length: u32,
    clip_data_id: Option<u32>,
}

/// The bytes of the guest's clipboard one viewer's reads may hold, from the read until the data
/// channel takes the answer: two whole clipboards. A request beyond is answered at once with
/// nothing, rather than read: a few bytes of request must not leave megabytes waiting on a
/// client that does not take them.
const READ_BUDGET: usize = 2 * MAX_CLIPBOARD;

/// The requests to one viewer the guest may have waiting at once, and the bytes their answers
/// may hold together: a request beyond is answered at once with nothing, and an answer that
/// would go beyond is refused.
const MAX_WAITING: usize = 16;
const WAITING_BUDGET: usize = 2 * MAX_CLIPBOARD;

/// For each file of a list the guest got, its index in the viewer's.
type FileIndex = Vec<u32>;

/// The viewer that copied last.
struct Owner {
    viewer: u64,
    serial: u32,
    calls: mpsc::UnboundedSender<HostCall>,
}

impl Owner {
    /// Ask the owner, and wait for the answer.
    async fn ask<T>(
        calls: mpsc::UnboundedSender<HostCall>,
        call: impl FnOnce(oneshot::Sender<Option<T>>) -> HostCall,
    ) -> Option<T> {
        let (reply, answer) = oneshot::channel();
        if calls.send(call(reply)).is_err() {
            warn!("the viewer that owns the clipboard is gone");
            return None;
        }
        match tokio::time::timeout(PASTE_TIMEOUT, answer).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => {
                warn!("the request to the viewer was dropped");
                None
            }
            Err(_) => {
                warn!("the viewer did not answer in time");
                None
            }
        }
    }
}

/// What the viewers tell the agent, whose answer brings nothing.
#[derive(Debug, PartialEq)]
enum Told {
    /// A viewer copied: its serial, and the types (the agent's).
    Grab(u32, Vec<String>),
    Release,
    Lock(u32),
    Unlock(u32),
    /// What was here no longer matters: its number alone counts.
    Nothing,
}

/// The most locks and unlocks waiting for the agent: past it, it no longer answers.
const MAX_TOLD: usize = 64;

/// What the viewers tell the agent, in order, waiting for it: a frozen guest holds up what
/// follows here, not the sessions.
struct Telling {
    waiting: Mutex<Queue>,
    more: Notify,
    /// The number of the last one the agent answered.
    done: watch::Sender<u64>,
}

#[derive(Default)]
struct Queue {
    told: VecDeque<(u64, Told)>,
    /// The number of the last one queued.
    last: u64,
    /// An agent is followed: nothing is queued otherwise.
    followed: bool,
}

impl Telling {
    fn new() -> Self {
        Self {
            waiting: Mutex::default(),
            more: Notify::new(),
            done: watch::Sender::new(0),
        }
    }

    fn tell(&self, told: Told) {
        {
            let mut queue = self.waiting.lock().unwrap();
            if !queue.followed {
                return;
            }
            if let Told::Unlock(id) = told
                && let Some((_, lock)) = queue.told.iter_mut().find(|(_, t)| *t == Told::Lock(id))
            {
                *lock = Told::Nothing;
                return;
            }
            if matches!(told, Told::Grab(..) | Told::Release) {
                // The last one alone counts.
                queue
                    .told
                    .retain(|(_, t)| !matches!(t, Told::Grab(..) | Told::Release));
            } else if queue.told.len() >= MAX_TOLD {
                warn!(?told, "the guest agent does not answer: not told");
                return;
            }
            queue.last += 1;
            let number = queue.last;
            queue.told.push_back((number, told));
        }
        self.more.notify_one();
    }

    /// The guest copied: it owns the clipboard, and what waits to take it back is outdated.
    fn guest_copied(&self) {
        let mut queue = self.waiting.lock().unwrap();
        for (_, told) in &mut queue.told {
            if matches!(told, Told::Grab(..) | Told::Release) {
                *told = Told::Nothing;
            }
        }
    }

    /// The next one and its number, once there is one.
    async fn next(&self) -> (u64, Told) {
        loop {
            if let Some(next) = self.waiting.lock().unwrap().told.pop_front() {
                return next;
            }
            self.more.notified().await;
        }
    }

    /// Ends once the agent answered all that is queued now: what reads the guest's clipboard
    /// comes after the lock it cites.
    fn before(&self) -> impl Future<Output = ()> + Send + use<> {
        let last = self.waiting.lock().unwrap().last;
        let mut done = self.done.subscribe();
        async move {
            let _ = done.wait_for(|&done| done >= last).await;
        }
    }

    /// An agent is followed from now on, or went away: nothing waits for the former.
    fn follow(&self, followed: bool) {
        let mut queue = self.waiting.lock().unwrap();
        queue.followed = followed;
        queue.told.clear();
        self.done.send_replace(queue.last);
    }
}

/// The clipboard state shared by the agent and the viewers.
pub struct Clipboard {
    agent: Mutex<Option<Agent>>,
    telling: Telling,
    /// What the guest clipboard holds, as the viewers name the types: empty for nothing.
    guest: watch::Sender<Vec<String>>,
    owner: Mutex<Option<Owner>>,
    /// The viewer each lock of the guest was taken on, by clip data id: locked file data stays
    /// readable after the clipboard changes owner (MS-RDPECLIP 2.2.4.1), the guest's own copy
    /// included.
    locks: Mutex<HashMap<u32, mpsc::UnboundedSender<HostCall>>>,
    serial: AtomicU32,
    viewers: AtomicU64,
}

impl Clipboard {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            agent: Mutex::new(None),
            telling: Telling::new(),
            guest: watch::Sender::new(Vec::new()),
            owner: Mutex::new(None),
            locks: Mutex::new(HashMap::new()),
            serial: AtomicU32::new(0),
            viewers: AtomicU64::new(0),
        })
    }

    fn agent(&self) -> Option<Agent> {
        self.agent.lock().unwrap().clone()
    }

    /// The calls channel of the viewer that owns the clipboard under `serial` (any serial when
    /// `None`).
    fn owner_calls(&self, serial: Option<u32>) -> Option<mpsc::UnboundedSender<HostCall>> {
        match &*self.owner.lock().unwrap() {
            Some(owner) if serial.is_none_or(|s| s == owner.serial) => Some(owner.calls.clone()),
            _ => None,
        }
    }

    /// The calls channel for a guest request citing `clip_data_id`: the viewer the guest locked
    /// it on, whoever owns the clipboard now; the current owner for a request citing no lock.
    fn calls_for(&self, clip_data_id: Option<u32>) -> Option<mpsc::UnboundedSender<HostCall>> {
        clip_data_id
            .and_then(|id| self.locks.lock().unwrap().get(&id).cloned())
            .or_else(|| self.owner_calls(None))
    }

    /// The guest locks the file data of the clipboard's owner under `clip_data_id`.
    fn lock(&self, clip_data_id: u32) -> Option<mpsc::UnboundedSender<HostCall>> {
        let calls = self.owner_calls(None)?;
        self.locks
            .lock()
            .unwrap()
            .insert(clip_data_id, calls.clone());
        Some(calls)
    }

    /// The guest unlocks `clip_data_id`: the viewer it was locked on.
    fn unlock(&self, clip_data_id: u32) -> Option<mpsc::UnboundedSender<HostCall>> {
        self.locks.lock().unwrap().remove(&clip_data_id)
    }

    /// Add the interfaces the guest calls back for the clipboard to an agent connection.
    pub fn serve(
        self: &Arc<Self>,
        builder: zbus::connection::Builder<'static>,
    ) -> zbus::connection::Builder<'static> {
        builder
            .serve_at(
                agent::HOST_PATH,
                HostClipboard {
                    clipboard: self.clone(),
                },
            )
            .serve_at(
                agent::HOST_PATH,
                HostFileClipboard {
                    clipboard: self.clone(),
                },
            )
    }

    /// The agent went away: no guest clipboard until it comes back.
    pub fn detach(&self) {
        *self.agent.lock().unwrap() = None;
        self.telling.follow(false);
        self.guest.send_replace(Vec::new());
    }

    /// Follow the guest clipboard through the agent connection, until it closes.
    pub async fn follow(&self, connection: &zbus::Connection) -> Result<()> {
        let clipboard = ClipboardProxy::new(connection).await?;
        let files = FileClipboardProxy::new(connection).await?;
        let mut grabbed = clipboard.receive_grabbed().await?;
        let mut released = clipboard.receive_released().await?;
        let agent = Agent { clipboard, files };
        self.telling.follow(true);
        *self.agent.lock().unwrap() = Some(agent.clone());
        let signals = async {
            loop {
                tokio::select! {
                    signal = grabbed.next() => {
                        let Some(signal) = signal else { return Ok(()) };
                        // A malformed signal is the agent's fault: skipped, the clipboard still
                        // followed.
                        let mimes = match signal.args() {
                            Ok(args) => from_agent(&args.mimes),
                            Err(e) => {
                                warn!(error = %e, "malformed clipboard grab from the agent");
                                continue;
                            }
                        };
                        debug!(?mimes, "guest copied");
                        // The guest owns the clipboard now, not a viewer.
                        {
                                let mut owner = self.owner.lock().unwrap();
                                *owner = None;
                                self.telling.guest_copied();
                            }
                        self.guest.send_replace(mimes);
                    }
                    signal = released.next() => {
                        if signal.is_none() {
                            return Ok(());
                        }
                        self.guest.send_replace(Vec::new());
                    }
                }
            }
        };
        tokio::select! {
            result = signals => result,
            () = self.tell_agent(&agent) => Ok(()),
        }
    }

    /// Tell the agent what the viewers have for it, one after the other, for as long as it is
    /// followed.
    async fn tell_agent(&self, agent: &Agent) {
        loop {
            let (number, told) = self.telling.next().await;
            let result = match &told {
                Told::Grab(serial, mimes) => agent.clipboard.grab(*serial, mimes.clone()).await,
                Told::Release => agent.clipboard.release().await,
                Told::Lock(id) => agent.files.lock_clip_data(*id).await,
                Told::Unlock(id) => agent.files.unlock_clip_data(*id).await,
                Told::Nothing => Ok(()),
            };
            if let Err(e) = result {
                warn!(?told, error = %e, "the guest agent did not take it");
            }
            self.telling.done.send_replace(number);
        }
    }

    /// A viewer's side of the clipboard, with what its loop follows.
    /// `exchanges`: what may pass, each way.
    pub fn viewer(self: &Arc<Self>, exchanges: Exchanges) -> (ViewerClipboard, ViewerFollow) {
        let (calls_tx, calls) = mpsc::unbounded_channel();
        let (outgoing_tx, outgoing) = mpsc::unbounded_channel();
        let viewer = ViewerClipboard {
            clipboard: self.clone(),
            exchanges,
            id: self.viewers.fetch_add(1, Ordering::Relaxed),
            calls_tx,
            outgoing: outgoing_tx,
            budget: Arc::new(Semaphore::new(READ_BUDGET)),
            reads: JoinSet::new(),
            data: HashMap::new(),
            files: HashMap::new(),
            waiting_bytes: 0,
            copies: 0,
            lists: HashMap::new(),
            listed: None,
            locks: HashMap::new(),
            next_request: 0,
            open: false,
        };
        (
            viewer,
            ViewerFollow {
                guest: self.guest.subscribe(),
                calls,
                outgoing,
            },
        )
    }
}

/// What a viewer's loop follows for the clipboard.
pub struct ViewerFollow {
    /// What the guest clipboard holds.
    pub guest: watch::Receiver<Vec<String>>,
    /// What the guest asks of this viewer, when it owns the clipboard.
    pub calls: mpsc::UnboundedReceiver<HostCall>,
    /// Messages to send to the client, from work done apart, with what they hold of the
    /// viewer's read budget.
    pub outgoing: mpsc::UnboundedReceiver<Held>,
}

fn no_data() -> zbus::fdo::Error {
    zbus::fdo::Error::Failed("no clipboard data".into())
}

/// `fr.ameleo.Host.Clipboard1`: the guest asks for the data of the clipboard a viewer owns.
struct HostClipboard {
    clipboard: Arc<Clipboard>,
}

#[zbus::interface(name = "fr.ameleo.Host.Clipboard1")]
impl HostClipboard {
    async fn request(
        &self,
        serial: u32,
        mimes: Vec<String>,
    ) -> zbus::fdo::Result<(String, Vec<u8>)> {
        debug!(serial, ?mimes, "guest pastes");
        let Some(calls) = self.clipboard.owner_calls(Some(serial)) else {
            debug!(serial, "guest pastes from no viewer's clipboard");
            return Err(no_data());
        };
        let data = Owner::ask(calls, |reply| HostCall::Data { mimes, reply }).await;
        match &data {
            Some((mime, data)) => debug!(
                serial,
                mime,
                bytes = data.len(),
                "viewer gave the guest its data"
            ),
            None => warn!(
                serial,
                "the viewer gave the guest no data (none, refused, or too late)"
            ),
        }
        data.ok_or_else(no_data)
    }
}

/// `fr.ameleo.Host.FileClipboard1`: the guest reads the files a viewer copied.
struct HostFileClipboard {
    clipboard: Arc<Clipboard>,
}

#[zbus::interface(name = "fr.ameleo.Host.FileClipboard1")]
impl HostFileClipboard {
    async fn lock_clip_data(&self, clip_data_id: u32) -> zbus::fdo::Result<()> {
        debug!(clip_data_id, "guest locks the viewer's clipboard");
        if let Some(calls) = self.clipboard.lock(clip_data_id) {
            let _ = calls.send(HostCall::Lock(clip_data_id));
        }
        Ok(())
    }

    async fn unlock_clip_data(&self, clip_data_id: u32) -> zbus::fdo::Result<()> {
        debug!(clip_data_id, "guest unlocks the viewer's clipboard");
        if let Some(calls) = self.clipboard.unlock(clip_data_id) {
            let _ = calls.send(HostCall::Unlock(clip_data_id));
        }
        Ok(())
    }

    async fn file_contents(
        &self,
        lindex: i32,
        flags: u32,
        position: u64,
        requested: u32,
        clip_data_id: u32,
        has_clip_data_id: bool,
    ) -> zbus::fdo::Result<Vec<u8>> {
        debug!(
            lindex,
            flags,
            position,
            requested,
            clip_data_id,
            has_clip_data_id,
            "guest reads a viewer's file"
        );
        let Some(calls) = self
            .clipboard
            .calls_for(has_clip_data_id.then_some(clip_data_id))
        else {
            warn!(
                lindex,
                "guest reads a file, but no viewer owns the clipboard nor locked it"
            );
            return Err(no_data());
        };
        let request = FilePiece {
            index: u32::try_from(lindex).map_err(|_| no_data())?,
            size: flags & file_contents::SIZE != 0,
            offset: position,
            length: requested.min(MAX_FILE_PIECE),
            clip_data_id: has_clip_data_id.then_some(clip_data_id),
        };
        let piece = Owner::ask(calls, |reply| HostCall::File { request, reply }).await;
        match &piece {
            Some(piece) => debug!(
                lindex,
                bytes = piece.len(),
                "viewer gave the guest its file"
            ),
            None => warn!(
                lindex,
                position, "the viewer gave no file contents (failed, or too late)"
            ),
        }
        piece.ok_or_else(no_data)
    }
}

/// A request to the client, waiting for its answer, with what came so far.
struct Waiting<R> {
    reply: R,
    received: Vec<u8>,
    /// For a file request: whether it asked for the size.
    size: bool,
    /// For a paste: the copy of the viewer it asked for.
    copy: u64,
    /// The most it may give: a range answer is at most the length asked (MS-RDPECLIP 2.2.5.3,
    /// cbRequested), a size answer carries none.
    most: usize,
}

/// A piece of the viewer's answer to a request.
struct Piece<'a> {
    id: u32,
    data: &'a [u8],
    last: bool,
    /// The viewer could not answer: what came is dropped.
    failed: bool,
}

/// What a piece of an answer did to its request.
enum Received<R> {
    /// No such request: none was made, or the guest gave it up.
    Unknown,
    /// More is to come.
    Partial,
    /// Refused, and answered with nothing: the viewer failed, gave more than asked, or its
    /// answers would take more than `WAITING_BUDGET`.
    Refused,
    /// The request, answered whole, taken out of the requests waiting.
    Whole(Waiting<R>),
}

/// Take `piece` for its request among `requests`, counting what it adds to `waiting_bytes`:
/// a request that ends, answered whole or refused, leaves the requests waiting and gives back
/// the bytes it held. `what` the request is, for the logs.
fn receive<T>(
    requests: &mut HashMap<u32, Waiting<oneshot::Sender<Option<T>>>>,
    waiting_bytes: &mut usize,
    piece: Piece,
    what: &str,
) -> Received<oneshot::Sender<Option<T>>> {
    let id = piece.id;
    let Some(waiting) = requests.get_mut(&id) else {
        return Received::Unknown;
    };
    let fits = match waiting_bytes.checked_add(piece.data.len()) {
        Some(total) if total <= WAITING_BUDGET => {
            *waiting_bytes = total;
            waiting.received.extend_from_slice(piece.data);
            true
        }
        _ => false,
    };
    let refused = piece.failed || !fits || waiting.received.len() > waiting.most;
    if !refused && !piece.last {
        return Received::Partial;
    }
    let Some(waiting) = requests.remove(&id) else {
        return Received::Unknown;
    };
    *waiting_bytes -= waiting.received.len();
    if !refused {
        return Received::Whole(waiting);
    }
    if !fits {
        warn!(id, "{what} refused: the viewer's answers take too much");
    } else if !piece.failed {
        warn!(id, "{what} refused: the viewer gave more than asked");
    }
    let _ = waiting.reply.send(None);
    Received::Refused
}

/// A message to the client, with what it holds of its viewer's `READ_BUDGET` until the data
/// channel takes it.
pub type Held = (Vec<u8>, Option<OwnedSemaphorePermit>);

/// One viewer's side of the clipboard.
pub struct ViewerClipboard {
    clipboard: Arc<Clipboard>,
    exchanges: Exchanges,
    id: u64,
    calls_tx: mpsc::UnboundedSender<HostCall>,
    outgoing: mpsc::UnboundedSender<Held>,
    /// What the reads of the guest's clipboard for this viewer hold: `READ_BUDGET` bytes.
    budget: Arc<Semaphore>,
    /// The reads under way, ended with the viewer.
    reads: JoinSet<()>,
    data: HashMap<u32, Waiting<DataReply>>,
    files: HashMap<u32, Waiting<FileReply>>,
    /// The bytes the answers in `data` and `files` received so far.
    waiting_bytes: usize,
    /// The copies this viewer made: the number of the last one.
    copies: u64,
    /// The file lists the guest got from this viewer, by copy: that of the last one it asked
    /// for, and those of the copies it locked.
    lists: HashMap<u64, FileIndex>,
    /// The copy whose files the guest reads without a lock: the last one it got the list of.
    listed: Option<u64>,
    /// The copy each lock of the guest on this viewer holds, by the lock's id. The guest locks
    /// when the clipboard changes, before it gets the file list, as RDP clients do: the list it
    /// then gets is the one its reads under the lock name.
    locks: HashMap<u32, u64>,
    next_request: u32,
    /// Whether the clipboard data channel is open.
    open: bool,
}

/// Messages to send to the client.
pub type Outgoing = Vec<Vec<u8>>;

fn encode(message: Message) -> Vec<u8> {
    ClipboardMessage {
        message: Some(message),
    }
    .encode_to_vec()
}

impl ViewerClipboard {
    /// `bytes` of the read budget for a read, if they are free; the reads that ended are
    /// forgotten first.
    fn reserve(&mut self, bytes: usize) -> Option<OwnedSemaphorePermit> {
        while self.reads.try_join_next().is_some() {}
        self.budget
            .clone()
            .try_acquire_many_owned(u32::try_from(bytes).ok()?)
            .ok()
    }

    fn request_id(&mut self) -> u32 {
        let id = self.next_request;
        self.next_request = self.next_request.wrapping_add(1);
        id
    }

    /// Those of `mimes` the VM may get from this viewer.
    fn may_enter(&self, mimes: Vec<String>) -> Vec<String> {
        let Exchanges {
            clipboard_to_vm,
            files_to_vm,
            ..
        } = self.exchanges;
        allowed(mimes, clipboard_to_vm, files_to_vm)
    }

    /// Those of `mimes` this viewer may get from the VM.
    fn may_leave(&self, mimes: Vec<String>) -> Vec<String> {
        let Exchanges {
            clipboard_from_vm,
            files_from_vm,
            ..
        } = self.exchanges;
        allowed(mimes, clipboard_from_vm, files_from_vm)
    }

    /// The data channel opened: tell the client what the guest holds.
    pub fn opened(&mut self, guest: Vec<String>) -> Outgoing {
        self.open = true;
        self.guest_changed(guest)
    }

    /// The guest clipboard changed: tell the client.
    pub fn guest_changed(&mut self, mimes: Vec<String>) -> Outgoing {
        if !self.open {
            return Vec::new();
        }
        let mimes = self.may_leave(mimes);
        vec![encode(if mimes.is_empty() {
            Message::Release(ClipboardRelease {})
        } else {
            Message::Grab(ClipboardGrab { mimes })
        })]
    }

    /// Forget the requests the guest no longer waits for (it gave up after `PASTE_TIMEOUT`),
    /// with what their answers brought so far.
    fn forget_abandoned(&mut self) {
        let mut freed = 0;
        self.data.retain(|_, w| {
            let keep = !w.reply.is_closed();
            freed += if keep { 0 } else { w.received.len() };
            keep
        });
        self.files.retain(|_, w| {
            let keep = !w.reply.is_closed();
            freed += if keep { 0 } else { w.received.len() };
            keep
        });
        self.waiting_bytes -= freed;
    }

    /// The viewer's index of the file the guest reads: in the list of the copy it locked, or
    /// in the last one it got. Without a lock the client reads its current copy: once it made
    /// another, the file would be one of that copy, not the one the guest means.
    fn viewer_file(&self, request: &FilePiece) -> Result<u32, &'static str> {
        let locked = request.clip_data_id.and_then(|id| self.locks.get(&id));
        let copy = match locked {
            Some(&copy) => copy,
            None => {
                let listed = self.listed.ok_or("the guest got no list")?;
                if listed != self.copies {
                    return Err("the viewer copied something else since");
                }
                listed
            }
        };
        self.lists
            .get(&copy)
            .and_then(|index| index.get(request.index as usize))
            .copied()
            .ok_or("a file of no list the guest got")
    }

    /// Forget the lists no read can name anymore.
    fn forget_lists(&mut self) {
        let Self {
            lists,
            locks,
            listed,
            ..
        } = self;
        lists.retain(|copy, _| *listed == Some(*copy) || locks.values().any(|l| l == copy));
    }

    /// The guest asks for what this viewer copied: ask the client.
    pub fn host_call(&mut self, call: HostCall) -> Outgoing {
        self.forget_abandoned();
        let full = self.data.len() + self.files.len() >= MAX_WAITING;
        let call = match call {
            HostCall::Data { reply, .. } if full => {
                warn!("paste refused: too many requests to the viewer unanswered");
                let _ = reply.send(None);
                return Vec::new();
            }
            HostCall::File { reply, .. } if full => {
                warn!("file read refused: too many requests to the viewer unanswered");
                let _ = reply.send(None);
                return Vec::new();
            }
            call => call,
        };
        let message = match call {
            HostCall::Data { mimes, reply } => {
                let mimes = self.may_enter(mimes);
                if mimes.is_empty() {
                    debug!("paste refused: not allowed to the VM");
                    let _ = reply.send(None);
                    return Vec::new();
                }
                let id = self.request_id();
                self.data.insert(
                    id,
                    Waiting {
                        reply,
                        received: Vec::new(),
                        size: false,
                        copy: self.copies,
                        most: MAX_CLIPBOARD,
                    },
                );
                Message::Request(ClipboardRequest {
                    id,
                    mimes: from_agent(&mimes),
                })
            }
            HostCall::File { reply, .. } if !self.exchanges.files_to_vm => {
                debug!("file read refused: not allowed to the VM");
                let _ = reply.send(None);
                return Vec::new();
            }
            HostCall::File { mut request, reply } => {
                match self.viewer_file(&request) {
                    Ok(index) => request.index = index,
                    Err(why) => {
                        warn!(index = request.index, "file read refused: {why}");
                        let _ = reply.send(None);
                        return Vec::new();
                    }
                }
                let id = self.request_id();
                debug!(
                    id,
                    index = request.index,
                    size = request.size,
                    offset = request.offset,
                    length = request.length,
                    "file request to the viewer"
                );
                self.files.insert(
                    id,
                    Waiting {
                        reply,
                        received: Vec::new(),
                        size: request.size,
                        copy: 0,
                        most: if request.size {
                            0
                        } else {
                            request.length as usize
                        },
                    },
                );
                Message::FileRequest(ClipboardFileRequest {
                    id,
                    index: request.index,
                    size: request.size,
                    offset: request.offset,
                    length: request.length,
                    // A lock the guest never took here means nothing to the client: ask for the
                    // current content. (The Windows agent may cite one it took on its side.)
                    clip_data_id: request
                        .clip_data_id
                        .filter(|id| self.locks.contains_key(id)),
                })
            }
            HostCall::Lock(clip_data_id) => {
                self.locks.insert(clip_data_id, self.copies);
                Message::Lock(ClipboardLock { clip_data_id })
            }
            HostCall::Unlock(clip_data_id) => {
                self.locks.remove(&clip_data_id);
                self.forget_lists();
                Message::Unlock(ClipboardUnlock { clip_data_id })
            }
        };
        vec![encode(message)]
    }

    /// A message from the client. What takes time (reading the guest clipboard) runs apart and
    /// sends its answer through the outgoing channel.
    pub fn message(&mut self, bytes: &[u8]) -> Result<Outgoing> {
        let Some(message) = ClipboardMessage::decode(bytes)?.message else {
            return Ok(Vec::new());
        };
        match message {
            Message::Grab(ClipboardGrab { mimes }) => {
                let mimes = to_agent(&mimes);
                if mimes.is_empty() || self.clipboard.agent().is_none() {
                    return Ok(Vec::new());
                }
                debug!(?mimes, "viewer copied");
                self.copies += 1;
                let mimes = self.may_enter(mimes);
                if mimes.is_empty() {
                    // What it copied before is no longer there to give.
                    debug!("not told to the guest: not allowed to the VM");
                    self.release();
                    return Ok(Vec::new());
                }
                // Queued with the owner locked: the last owner is the last one told.
                let mut owner = self.clipboard.owner.lock().unwrap();
                let serial = self
                    .clipboard
                    .serial
                    .fetch_add(1, Ordering::Relaxed)
                    .wrapping_add(1);
                *owner = Some(Owner {
                    viewer: self.id,
                    serial,
                    calls: self.calls_tx.clone(),
                });
                self.clipboard.telling.tell(Told::Grab(serial, mimes));
            }
            Message::Release(_) => self.release(),
            Message::Request(ClipboardRequest { id, mimes }) => {
                let mimes = self.may_leave(mimes);
                if mimes.is_empty() {
                    debug!(
                        id,
                        "clipboard read refused: nothing asked that may leave the VM"
                    );
                    return Ok(answer(id, None));
                }
                let Some(reserved) = self.reserve(MAX_CLIPBOARD) else {
                    debug!(
                        id,
                        "clipboard read refused: earlier answers are not taken yet"
                    );
                    return Ok(answer(id, None));
                };
                let agent = self.clipboard.agent();
                let before = self.clipboard.telling.before();
                let outgoing = self.outgoing.clone();
                let budget = self.budget.clone();
                self.reads.spawn(async move {
                    before.await;
                    let data = match agent {
                        Some(agent) => guest_data(&agent, &mimes).await,
                        None => None,
                    };
                    send_within(&outgoing, &budget, reserved, answer(id, data), || {
                        answer(id, None)
                    });
                });
            }
            // Locks hold the guest's files, for reads that would be refused.
            Message::Lock(_) | Message::Unlock(_) if !self.exchanges.files_from_vm => {}
            Message::FileRequest(request) if !self.exchanges.files_from_vm => {
                debug!(
                    id = request.id,
                    "file read refused: not allowed from the VM"
                );
                return Ok(file_failed(request.id));
            }
            Message::Lock(ClipboardLock { clip_data_id }) => {
                self.clipboard.telling.tell(Told::Lock(clip_data_id));
            }
            Message::Unlock(ClipboardUnlock { clip_data_id }) => {
                self.clipboard.telling.tell(Told::Unlock(clip_data_id));
            }
            Message::FileRequest(request) => {
                let most = if request.size {
                    8
                } else {
                    request.length.min(MAX_FILE_PIECE) as usize
                };
                let Some(reserved) = self.reserve(most) else {
                    debug!(
                        id = request.id,
                        "file read refused: earlier answers are not taken yet"
                    );
                    return Ok(file_failed(request.id));
                };
                let agent = self.clipboard.agent();
                let before = self.clipboard.telling.before();
                let outgoing = self.outgoing.clone();
                let budget = self.budget.clone();
                self.reads.spawn(async move {
                    before.await;
                    let messages = match agent {
                        Some(agent) => guest_file(&agent, &request).await,
                        None => file_failed(request.id),
                    };
                    send_within(&outgoing, &budget, reserved, messages, || {
                        file_failed(request.id)
                    });
                });
            }
            Message::Data(ClipboardData {
                id,
                mime,
                data,
                last,
            }) => {
                // A request the guest gave up is forgotten, and what still comes for it with it.
                self.forget_abandoned();
                let received = receive(
                    &mut self.data,
                    &mut self.waiting_bytes,
                    Piece {
                        id,
                        data: &data,
                        last,
                        failed: false,
                    },
                    "paste",
                );
                if let Received::Whole(waiting) = received {
                    // Whatever was asked: the type is the client's word.
                    let mime = self.may_enter(vec![mime]).pop().unwrap_or_default();
                    let mut converted = client_data(&mime, waiting.received);
                    // The client gives what it holds now: a list that comes once it copied
                    // again is the new copy's, not the one the guest asked for.
                    if waiting.copy != self.copies && matches!(converted, Some((_, _, Some(_)))) {
                        debug!("file list refused: the viewer copied something else since");
                        converted = None;
                    }
                    if let Some((_, _, Some(kept))) = &converted {
                        self.lists.insert(waiting.copy, kept.clone());
                        self.listed = Some(waiting.copy);
                        self.forget_lists();
                    }
                    let _ = waiting
                        .reply
                        .send(converted.map(|(mime, data, _)| (mime, data)));
                }
            }
            Message::FileData(ClipboardFileData {
                id,
                size,
                data,
                last,
                failed,
            }) => {
                debug!(
                    id,
                    size,
                    bytes = data.len(),
                    last,
                    failed,
                    "file answer from the viewer"
                );
                self.forget_abandoned();
                let received = receive(
                    &mut self.files,
                    &mut self.waiting_bytes,
                    Piece {
                        id,
                        data: &data,
                        last,
                        failed,
                    },
                    "file read",
                );
                match received {
                    Received::Unknown => {
                        debug!(id, "file answer to no request, or to one the guest gave up");
                    }
                    Received::Whole(waiting) => {
                        // A size goes to the agent as 8 bytes, little endian.
                        let answer = if waiting.size {
                            size.to_le_bytes().to_vec()
                        } else {
                            waiting.received
                        };
                        let _ = waiting.reply.send(Some(answer));
                    }
                    Received::Partial | Received::Refused => {}
                }
            }
        }
        Ok(Vec::new())
    }

    /// The viewer gave up the clipboard, or went away.
    pub fn release(&mut self) {
        let mut owner = self.clipboard.owner.lock().unwrap();
        if owner.as_ref().is_some_and(|o| o.viewer == self.id) {
            *owner = None;
            self.clipboard.telling.tell(Told::Release);
        }
    }
}

/// The guest clipboard's data, in the first of `mimes` (ours) it holds, as the viewers take it.
async fn guest_data(agent: &Agent, mimes: &[String]) -> Option<(String, Vec<u8>)> {
    let asked = to_agent(mimes);
    let (mime, data) = agent.clipboard.request(asked.clone()).await.ok()?;
    viewer_data(&asked, mime, data)
}

/// The agent's answer to a request for one of `asked`, as the viewers take it. Its type goes
/// with every chunk of the data: one that was not asked is refused, whatever its length.
fn viewer_data(asked: &[String], mime: String, data: Vec<u8>) -> Option<(String, Vec<u8>)> {
    if !asked.contains(&mime) {
        warn!(
            length = mime.len(),
            "guest clipboard data refused: not of a type asked"
        );
        return None;
    }
    if data.len() > MAX_CLIPBOARD {
        return None;
    }
    if mime == mime::FILE_LIST {
        let files = files::parse(&data)?.into_iter().map(to_message).collect();
        return Some((
            FILE_LIST_MIME.to_string(),
            ClipboardFileList { files }.encode_to_vec(),
        ));
    }
    Some((mime, data))
}

/// The paths of a file list left out that a warning names, at most.
const LEFT_OUT_NAMED: usize = 10;

/// The entries of a `ClipboardFileList` (its field 1), counted without decoding them: `None` if
/// it is not a well-formed protobuf message.
fn file_entries(mut data: &[u8]) -> Option<usize> {
    fn varint(data: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = data.split_first()?;
            *data = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    let mut count = 0usize;
    while !data.is_empty() {
        let key = varint(&mut data)?;
        let skip = match key & 7 {
            0 => {
                varint(&mut data)?;
                0
            }
            1 => 8,
            2 => usize::try_from(varint(&mut data)?).ok()?,
            5 => 4,
            // Groups (3, 4) are not in proto3.
            _ => return None,
        };
        if key >> 3 == 1 && key & 7 == 2 {
            count += 1;
        }
        data = data.get(skip..)?;
    }
    Some(count)
}

/// A viewer's data for the guest, in the agent's type and format.
/// For a file list, also which of the viewer's files the guest got, in its order: the guest
/// names files by their index in the list it got.
fn client_data(mime: &str, data: Vec<u8>) -> Option<(String, Vec<u8>, Option<Vec<u32>>)> {
    match mime {
        "" => None,
        FILE_LIST_MIME => {
            // Counted before decoding: an entry takes a few bytes of protobuf, and far more
            // once decoded and written for Windows.
            match file_entries(&data) {
                Some(count) if count <= files::MAX_FILES => {}
                Some(count) => {
                    warn!(
                        count,
                        most = files::MAX_FILES,
                        "file list from the viewer refused: too many entries"
                    );
                    return None;
                }
                None => {
                    warn!("undecodable file list from the viewer");
                    return None;
                }
            }
            let list = match ClipboardFileList::decode(data.as_slice()) {
                Ok(list) => list,
                Err(e) => {
                    warn!(error = %e, "undecodable file list from the viewer");
                    return None;
                }
            };
            let files: Vec<File> = list.files.into_iter().map(from_message).collect();
            debug!(count = files.len(), first = ?files.first(), "viewer's file list");
            let Some(built) = files::build(&files) else {
                warn!(
                    count = files.len(),
                    "file list refused: a path is empty, absolute, or has . or .. in it"
                );
                return None;
            };
            if built.kept.len() < files.len() {
                // `kept` is in order: one pass over both, and only the first few named.
                let mut kept = built.kept.iter().peekable();
                let left_out: Vec<&str> = files
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| kept.next_if_eq(&i).is_none())
                    .map(|(_, f)| f.path.as_str())
                    .take(LEFT_OUT_NAMED)
                    .collect();
                warn!(
                    count = files.len() - built.kept.len(),
                    ?left_out,
                    "paths Windows cannot take (over 259 characters, or with \\, : or a control \
                     character), left out of the copy"
                );
            }
            let kept = built.kept.iter().map(|&i| i as u32).collect();
            Some((mime::FILE_LIST.to_string(), built.list, Some(kept)))
        }
        _ => Some((to_agent(&[mime.to_string()]).pop()?, data, None)),
    }
}

fn to_message(file: File) -> ClipboardFile {
    ClipboardFile {
        path: file.path,
        directory: file.directory,
        size: file.size,
        modified_ms: file.modified_ms,
    }
}

fn from_message(file: ClipboardFile) -> File {
    File {
        path: file.path,
        directory: file.directory,
        size: file.size,
        modified_ms: file.modified_ms,
    }
}

/// The size or a piece of a file the guest copied, as answers to the client.
async fn guest_file(agent: &Agent, request: &ClipboardFileRequest) -> Outgoing {
    let read = async {
        let index = i32::try_from(request.index)?;
        // MS-RDPECLIP 2.2.5.3: a size request asks for 8 bytes at position 0.
        let (flags, offset, length) = if request.size {
            (file_contents::SIZE, 0, 8)
        } else {
            let length = request
                .length
                .min(MAX_FILE_PIECE)
                .min(file_contents::MAX_RANGE);
            (file_contents::RANGE, request.offset, length)
        };
        let data = agent
            .files
            .file_contents(
                index,
                flags,
                offset,
                length,
                request.clip_data_id.unwrap_or_default(),
                request.clip_data_id.is_some(),
            )
            .await?;
        if request.size && data.len() != 8 {
            bail!("a file size of {} bytes", data.len());
        }
        // At most the length asked (MS-RDPECLIP 2.2.5.3).
        if data.len() > length as usize {
            bail!("{} bytes of a file, {length} asked", data.len());
        }
        anyhow::Ok(data)
    };
    let id = request.id;
    match read.await {
        Ok(size) if request.size => {
            let size = u64::from_le_bytes(size.try_into().unwrap_or_default());
            vec![encode(Message::FileData(ClipboardFileData {
                id,
                size,
                data: Vec::new(),
                last: true,
                failed: false,
            }))]
        }
        Ok(data) => chunks(&data)
            .map(|(chunk, last)| {
                encode(Message::FileData(ClipboardFileData {
                    id,
                    size: 0,
                    data: chunk.to_vec(),
                    last,
                    failed: false,
                }))
            })
            .collect(),
        Err(e) => {
            debug!(error = %e, "guest file not read");
            file_failed(id)
        }
    }
}

fn file_failed(id: u32) -> Outgoing {
    vec![encode(Message::FileData(ClipboardFileData {
        id,
        size: 0,
        data: Vec::new(),
        last: true,
        failed: true,
    }))]
}

/// Give the client `messages`, each holding its bytes of the read budget until the data channel
/// takes it: `reserved` for them, and more if they take more (a file list grows when written
/// in UTF-8). If there is no more, `failed()` goes instead. What is left of `reserved` returns
/// at once.
fn send_within(
    outgoing: &mpsc::UnboundedSender<Held>,
    budget: &Arc<Semaphore>,
    mut reserved: OwnedSemaphorePermit,
    messages: Outgoing,
    failed: impl FnOnce() -> Outgoing,
) {
    let total: usize = messages.iter().map(Vec::len).sum();
    let more = total.saturating_sub(reserved.num_permits());
    let messages = if more == 0 {
        messages
    } else {
        match u32::try_from(more)
            .ok()
            .and_then(|more| budget.clone().try_acquire_many_owned(more).ok())
        {
            Some(more) => {
                reserved.merge(more);
                messages
            }
            None => failed(),
        }
    };
    for message in messages {
        let held = reserved.split(message.len().min(reserved.num_permits()));
        let _ = outgoing.send((message, held));
    }
}

/// `data` in chunks a data channel message carries, each with whether it is the last one; one
/// empty chunk for no data.
fn chunks(data: &[u8]) -> impl Iterator<Item = (&[u8], bool)> {
    let count = data.len().div_ceil(MAX_CHUNK).max(1);
    (0..count).map(move |i| {
        (
            &data[(i * MAX_CHUNK).min(data.len())..((i + 1) * MAX_CHUNK).min(data.len())],
            i + 1 == count,
        )
    })
}

/// The answer to a client's request, in chunks.
fn answer(id: u32, data: Option<(String, Vec<u8>)>) -> Outgoing {
    let (mime, data) = data.unwrap_or_default();
    chunks(&data)
        .map(|(chunk, last)| {
            encode(Message::Data(ClipboardData {
                id,
                mime: mime.clone(),
                data: chunk.to_vec(),
                last,
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The interfaces the server serves to the agent have the names of the agent's contract:
    /// zbus takes them as literals, which could drift from `qdw-agent-protocol`.
    #[test]
    fn host_interfaces_are_the_contract_s() {
        use qdw_qemu::agent::iface;
        use zbus::object_server::Interface;
        assert_eq!(HostClipboard::name().as_str(), iface::HOST_CLIPBOARD);
        assert_eq!(
            HostFileClipboard::name().as_str(),
            iface::HOST_FILE_CLIPBOARD
        );
    }

    #[test]
    fn chunking() {
        let pieces = |n: usize| {
            chunks(&vec![7; n])
                .map(|(c, last)| (c.len(), last))
                .collect::<Vec<_>>()
        };
        assert_eq!(pieces(0), [(0, true)]);
        assert_eq!(pieces(10), [(10, true)]);
        assert_eq!(pieces(MAX_CHUNK), [(MAX_CHUNK, true)]);
        assert_eq!(pieces(MAX_CHUNK + 1), [(MAX_CHUNK, false), (1, true)]);
    }

    #[test]
    fn types_translate() {
        let ours = vec![
            FILE_LIST_MIME.to_string(),
            "text/html".to_string(),
            mime::TEXT.to_string(),
        ];
        assert_eq!(to_agent(&ours), [mime::FILE_LIST, mime::TEXT]);
        assert_eq!(from_agent(&to_agent(&ours)), [FILE_LIST_MIME, mime::TEXT]);
        // Each once, however many times the other side says it.
        let many = vec![mime::PNG.to_string(); 1000];
        assert_eq!(from_agent(&many), [mime::PNG]);
        assert_eq!(to_agent(&many), [mime::PNG]);
    }

    /// The guest's data goes in a type that was asked, never one the agent makes up: it is
    /// repeated in every chunk.
    #[test]
    fn data_of_a_type_asked_only() {
        let asked = [mime::TEXT.to_string()];
        let answer = |mime: &str| viewer_data(&asked, mime.to_owned(), b"hi".to_vec());
        assert_eq!(answer(mime::TEXT), Some((mime::TEXT.into(), b"hi".into())));
        assert_eq!(answer(mime::PNG), None);
        assert_eq!(answer(&"x".repeat(1 << 20)), None);
        assert_eq!(answer(""), None);
        let long = vec![0; MAX_CLIPBOARD + 1];
        assert_eq!(viewer_data(&asked, mime::TEXT.into(), long), None);
    }

    /// The guest reads files by their index in the list it got, mapped to the viewer's, and a
    /// viewer's answer is at most what was asked.
    #[tokio::test]
    async fn file_reads_are_checked() {
        let clipboard = Clipboard::new();
        let (mut viewer, _follow) = clipboard.viewer(Exchanges::ALL);
        let read = |viewer: &mut ViewerClipboard, index, length| {
            let (reply, answer) = oneshot::channel();
            let request = FilePiece {
                index,
                size: false,
                offset: 0,
                length,
                clip_data_id: None,
            };
            let sent = viewer.host_call(HostCall::File { request, reply });
            let sent = sent.into_iter().next().map(|m| {
                match ClipboardMessage::decode(m.as_slice()).unwrap().message {
                    Some(Message::FileRequest(r)) => (r.id, r.index),
                    _ => panic!("not a file request"),
                }
            });
            (sent, answer)
        };
        // No list given to the guest: no file of the viewer's.
        let (sent, mut answer) = read(&mut viewer, 0, 4);
        assert_eq!(sent, None);
        assert_eq!(answer.try_recv().unwrap(), None);
        // The guest gets a list, with the second file left out (too long a path for Windows).
        let file = |path: String| ClipboardFile {
            path,
            directory: false,
            size: 4,
            modified_ms: 0,
        };
        let list = ClipboardFileList {
            files: vec![file("a".into()), file("b".repeat(300)), file("c".into())],
        };
        let (reply, mut got) = oneshot::channel();
        let request = viewer.host_call(HostCall::Data {
            mimes: vec![mime::FILE_LIST.into()],
            reply,
        });
        let Some(Message::Request(ClipboardRequest { id, .. })) =
            ClipboardMessage::decode(request[0].as_slice())
                .unwrap()
                .message
        else {
            panic!("not a data request");
        };
        let data = encode(Message::Data(ClipboardData {
            id,
            mime: FILE_LIST_MIME.into(),
            data: list.encode_to_vec(),
            last: true,
        }));
        viewer.message(&data).unwrap();
        assert!(got.try_recv().unwrap().is_some());
        // The guest's second file is the viewer's third; it has no third.
        let (sent, _) = read(&mut viewer, 1, 4);
        assert_eq!(sent.map(|(_, index)| index), Some(2));
        assert_eq!(read(&mut viewer, 2, 4).0, None);
        // An answer longer than asked is refused, one as long is taken.
        let answer_with = |id, bytes: usize| {
            encode(Message::FileData(ClipboardFileData {
                id,
                size: 0,
                data: vec![0; bytes],
                last: true,
                failed: false,
            }))
        };
        let (sent, mut answer) = read(&mut viewer, 0, 4);
        viewer.message(&answer_with(sent.unwrap().0, 5)).unwrap();
        assert_eq!(answer.try_recv().unwrap(), None);
        let (sent, mut answer) = read(&mut viewer, 0, 4);
        viewer.message(&answer_with(sent.unwrap().0, 4)).unwrap();
        assert_eq!(answer.try_recv().unwrap(), Some(vec![0; 4]));
    }

    /// A lock keeps a viewer's file data readable after the guest copied something else
    /// (MS-RDPECLIP 2.2.4.1): requests citing it go to the viewer it was taken on, until the
    /// guest unlocks it.
    #[test]
    fn locked_files_stay_readable_after_a_guest_copy() {
        let clipboard = Clipboard::new();
        let (calls, mut viewer) = mpsc::unbounded_channel();
        *clipboard.owner.lock().unwrap() = Some(Owner {
            viewer: 1,
            serial: 1,
            calls,
        });
        assert!(clipboard.lock(7).is_some());
        // The guest copies: no viewer owns the clipboard any more.
        *clipboard.owner.lock().unwrap() = None;
        assert!(clipboard.calls_for(None).is_none());
        clipboard
            .calls_for(Some(7))
            .expect("the viewer the lock was taken on")
            .send(HostCall::Lock(7))
            .unwrap();
        assert!(matches!(viewer.try_recv(), Ok(HostCall::Lock(7))));
        // Unlocked, the lock routes nothing.
        assert!(clipboard.unlock(7).is_some());
        assert!(clipboard.calls_for(Some(7)).is_none());
    }

    /// A file list from a viewer reaches the agent in the Windows format, and back.
    #[test]
    fn file_list_both_ways() {
        let list = ClipboardFileList {
            files: vec![
                ClipboardFile {
                    path: "dir".into(),
                    directory: true,
                    size: 0,
                    modified_ms: 0,
                },
                ClipboardFile {
                    path: "dir/a.txt".into(),
                    directory: false,
                    size: 3,
                    modified_ms: 1_762_000_000_000,
                },
            ],
        };
        let (mime, windows, kept) = client_data(FILE_LIST_MIME, list.encode_to_vec()).unwrap();
        assert_eq!(kept, Some(vec![0, 1]));
        assert_eq!(mime, mime::FILE_LIST);
        let back: Vec<ClipboardFile> = files::parse(&windows)
            .unwrap()
            .into_iter()
            .map(to_message)
            .collect();
        assert_eq!(back, list.files);
    }

    /// A viewer whose reads answer at once: no agent.
    fn viewer() -> ViewerClipboard {
        Clipboard::new().viewer(Exchanges::ALL).0
    }

    /// Where the guest gets a viewer's answer.
    type Pasted = oneshot::Receiver<Option<(String, Vec<u8>)>>;

    /// The guest asks this viewer for its clipboard: the request's id, and where the answer
    /// comes.
    fn paste(viewer: &mut ViewerClipboard) -> (u32, Pasted) {
        let (reply, answer) = oneshot::channel();
        let id = viewer.next_request;
        viewer.host_call(HostCall::Data {
            mimes: vec!["text/plain;charset=utf-8".into()],
            reply,
        });
        (id, answer)
    }

    /// A piece of the viewer's answer.
    async fn give(viewer: &mut ViewerClipboard, id: u32, data: Vec<u8>, last: bool) {
        let message = encode(Message::Data(ClipboardData {
            id,
            mime: mime::TEXT.into(),
            data,
            last,
        }));
        viewer.message(&message).unwrap();
    }

    /// Reads hold the budget until the data channel takes their answers; a request beyond it
    /// is answered at once, with nothing.
    #[tokio::test]
    async fn reads_are_budgeted() {
        let mut viewer = viewer();
        let first = viewer.reserve(MAX_CLIPBOARD).unwrap();
        let second = viewer.reserve(MAX_CLIPBOARD).unwrap();
        assert!(viewer.reserve(1).is_none());
        let request = encode(Message::Request(ClipboardRequest {
            id: 9,
            mimes: vec!["text/plain".into()],
        }));
        let refused = viewer.message(&request).unwrap();
        assert_eq!(refused, answer(9, None));
        // The answers hold their own bytes only, until taken; the rest returns at once.
        let (outgoing, mut sent) = mpsc::unbounded_channel();
        send_within(
            &outgoing,
            &viewer.budget,
            first,
            vec![vec![1; 10], vec![2; 20]],
            Vec::new,
        );
        let held: Vec<Held> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        let permits: Vec<usize> = held
            .iter()
            .map(|(_, p)| p.as_ref().map_or(0, OwnedSemaphorePermit::num_permits))
            .collect();
        assert_eq!(permits, [10, 20]);
        assert_eq!(viewer.budget.available_permits(), MAX_CLIPBOARD - 30);
        drop(held);
        drop(second);
        assert_eq!(viewer.budget.available_permits(), READ_BUDGET);
        // Answers larger than reserved take more, if there is more; otherwise they fail.
        let mut all = viewer.reserve(READ_BUDGET).unwrap();
        let small = all.split(4).unwrap();
        drop(all);
        let _rest = viewer.reserve(READ_BUDGET - 4).unwrap();
        send_within(&outgoing, &viewer.budget, small, vec![vec![0; 100]], || {
            vec![vec![7]]
        });
        assert_eq!(sent.try_recv().unwrap().0, [7]);
    }

    /// A paste the guest gave up is forgotten, with what came for it; what still comes is
    /// dropped.
    #[tokio::test]
    async fn abandoned_pastes_are_forgotten() {
        let mut viewer = viewer();
        let (id, answer) = paste(&mut viewer);
        give(&mut viewer, id, vec![1; 1000], false).await;
        assert_eq!(viewer.waiting_bytes, 1000);
        drop(answer);
        give(&mut viewer, id, vec![1; 1000], false).await;
        assert!(viewer.data.is_empty());
        assert_eq!(viewer.waiting_bytes, 0);
        // An answer to a paste still waited for goes through.
        let (id, answer) = paste(&mut viewer);
        give(&mut viewer, id, b"hi".to_vec(), true).await;
        assert_eq!(answer.await.unwrap().unwrap().1, b"hi");
        assert_eq!(viewer.waiting_bytes, 0);
    }

    /// At most `MAX_WAITING` requests wait for the viewer, and their answers hold at most
    /// `WAITING_BUDGET` bytes together.
    #[tokio::test]
    async fn waiting_is_bounded() {
        let mut viewer = viewer();
        let mut waiting: Vec<_> = (0..MAX_WAITING).map(|_| paste(&mut viewer)).collect();
        let (_, refused) = paste(&mut viewer);
        assert_eq!(refused.await.unwrap(), None);
        // Two whole clipboards fill the budget; a byte more fails its paste.
        give(&mut viewer, waiting[0].0, vec![0; MAX_CLIPBOARD], false).await;
        give(&mut viewer, waiting[1].0, vec![0; MAX_CLIPBOARD], false).await;
        assert_eq!(viewer.waiting_bytes, WAITING_BUDGET);
        // The others still waited for: a paste the guest gave up would free its bytes.
        let (id, answer) = waiting.remove(2);
        give(&mut viewer, id, vec![0], true).await;
        assert_eq!(answer.await.unwrap(), None);
        assert_eq!(viewer.waiting_bytes, WAITING_BUDGET);
    }

    /// Where the guest gets a viewer's file answer.
    type Read = oneshot::Receiver<Option<Vec<u8>>>;

    /// The guest asks this viewer for its first file's size, or `length` bytes of it: the
    /// request's id, and where the answer comes.
    fn read_file(viewer: &mut ViewerClipboard, size: bool, length: u32) -> (u32, Read) {
        if viewer.listed.is_none() {
            viewer.lists.insert(viewer.copies, vec![0]);
            viewer.listed = Some(viewer.copies);
        }
        let (reply, answer) = oneshot::channel();
        let id = viewer.next_request;
        let request = FilePiece {
            index: 0,
            size,
            offset: 0,
            length,
            clip_data_id: None,
        };
        viewer.host_call(HostCall::File { request, reply });
        (id, answer)
    }

    /// A piece of the viewer's file answer.
    async fn give_file(
        viewer: &mut ViewerClipboard,
        id: u32,
        data: Vec<u8>,
        size: u64,
        last: bool,
        failed: bool,
    ) {
        let message = encode(Message::FileData(ClipboardFileData {
            id,
            size,
            data,
            last,
            failed,
        }));
        viewer.message(&message).unwrap();
    }

    /// Every way a file answer ends gives back the bytes it held: taken whole, failed, longer
    /// than asked, beyond the budget, given up by the guest.
    #[tokio::test]
    async fn file_answers_give_their_bytes_back() {
        let mut viewer = viewer();
        // Taken whole, in two pieces.
        let (id, mut answer) = read_file(&mut viewer, false, 8);
        give_file(&mut viewer, id, vec![1; 4], 0, false, false).await;
        assert_eq!(viewer.waiting_bytes, 4);
        give_file(&mut viewer, id, vec![2; 4], 0, true, false).await;
        assert_eq!(answer.try_recv().unwrap(), Some([[1; 4], [2; 4]].concat()));
        assert_eq!(viewer.waiting_bytes, 0);
        // A size: 8 bytes, little endian.
        let (id, mut answer) = read_file(&mut viewer, true, 0);
        give_file(&mut viewer, id, Vec::new(), 1234, true, false).await;
        assert_eq!(
            answer.try_recv().unwrap(),
            Some(1234u64.to_le_bytes().to_vec())
        );
        assert_eq!(viewer.waiting_bytes, 0);
        // Failed after a piece.
        let (id, mut answer) = read_file(&mut viewer, false, 8);
        give_file(&mut viewer, id, vec![1; 4], 0, false, false).await;
        give_file(&mut viewer, id, Vec::new(), 0, true, true).await;
        assert_eq!(answer.try_recv().unwrap(), None);
        assert_eq!(viewer.waiting_bytes, 0);
        // Longer than asked, over two pieces.
        let (id, mut answer) = read_file(&mut viewer, false, 4);
        give_file(&mut viewer, id, vec![1; 3], 0, false, false).await;
        give_file(&mut viewer, id, vec![1; 2], 0, true, false).await;
        assert_eq!(answer.try_recv().unwrap(), None);
        assert_eq!(viewer.waiting_bytes, 0);
        // Beyond the budget, which two pastes fill but for 2 bytes.
        let (first, _first) = paste(&mut viewer);
        let (second, _second) = paste(&mut viewer);
        give(&mut viewer, first, vec![0; MAX_CLIPBOARD], false).await;
        give(&mut viewer, second, vec![0; MAX_CLIPBOARD - 2], false).await;
        let (id, mut answer) = read_file(&mut viewer, false, 8);
        give_file(&mut viewer, id, vec![1], 0, false, false).await;
        assert_eq!(viewer.waiting_bytes, WAITING_BUDGET - 1);
        give_file(&mut viewer, id, vec![1; 2], 0, true, false).await;
        assert_eq!(answer.try_recv().unwrap(), None);
        assert_eq!(viewer.waiting_bytes, WAITING_BUDGET - 2);
        // Given up by the guest: its bytes go with the next message.
        let (id, answer) = read_file(&mut viewer, false, 8);
        give_file(&mut viewer, id, vec![1], 0, false, false).await;
        drop(answer);
        give_file(&mut viewer, id, vec![1], 0, true, false).await;
        assert!(viewer.files.is_empty());
        assert_eq!(viewer.waiting_bytes, WAITING_BUDGET - 2);
    }

    /// The entries of a file list are counted as prost would decode them, without decoding.
    #[test]
    fn file_list_entries_counted() {
        let entry = |path: &str| ClipboardFile {
            path: path.into(),
            directory: false,
            size: u64::MAX,
            modified_ms: -1,
        };
        for count in [0, 1, 3, 200] {
            let list = ClipboardFileList {
                files: (0..count).map(|i| entry(&format!("f{i}"))).collect(),
            };
            assert_eq!(file_entries(&list.encode_to_vec()), Some(count));
        }
        // Empty entries, the smallest: two bytes each.
        assert_eq!(file_entries(&[0x0a, 0x00].repeat(5)), Some(5));
        // Truncated, an entry longer than what is left, or a group: not a message.
        for wrong in [&[0x0a][..], &[0x0a, 0x05, 0x01], &[0x0b], &[0x08, 0x80]] {
            assert_eq!(file_entries(wrong), None, "{wrong:?}");
        }
    }

    /// A file list beyond `MAX_FILES` entries is refused before it is decoded or built; one at
    /// the limit is taken.
    #[test]
    fn file_list_too_long() {
        let entry = [0x0a, 0x05, 0x0a, 0x03, b'a', b'.', b't'];
        let at_most = entry.repeat(files::MAX_FILES);
        let taken = client_data(FILE_LIST_MIME, at_most).unwrap();
        assert_eq!(taken.2.map(|kept| kept.len()), Some(files::MAX_FILES));
        let beyond = entry.repeat(files::MAX_FILES + 1);
        assert!(client_data(FILE_LIST_MIME, beyond).is_none());
    }

    /// An agent that records what it is told, each call answered once `gate` lets it.
    struct FakeAgent {
        told: mpsc::UnboundedSender<String>,
        gate: Arc<Semaphore>,
    }

    impl FakeAgent {
        async fn takes(&self, what: String) {
            let _ = self.told.send(what);
            self.gate.acquire().await.unwrap().forget();
        }
    }

    #[zbus::interface(name = "fr.ameleo.Agent.Clipboard1")]
    impl FakeAgent {
        async fn grab(&self, serial: u32, _mimes: Vec<String>) {
            self.takes(format!("grab {serial}")).await;
        }
        async fn release(&self) {
            self.takes("release".into()).await;
        }
    }

    struct FakeFiles(FakeAgent);

    #[zbus::interface(name = "fr.ameleo.Agent.FileClipboard1")]
    impl FakeFiles {
        async fn lock_clip_data(&self, id: u32) {
            self.0.takes(format!("lock {id}")).await;
        }
        async fn unlock_clip_data(&self, id: u32) {
            self.0.takes(format!("unlock {id}")).await;
        }
        async fn file_contents(
            &self,
            _lindex: i32,
            _flags: u32,
            _position: u64,
            _requested: u32,
            id: u32,
            _has_id: bool,
        ) -> Vec<u8> {
            self.0.takes(format!("read {id}")).await;
            vec![1]
        }
    }

    /// A guest that does not answer holds up no session: what the viewers tell it waits, in
    /// order, the last copy alone; a read goes after the lock it cites.
    #[tokio::test]
    async fn a_frozen_guest_holds_up_no_viewer() {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let (told, mut seen) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fake = || FakeAgent {
            told: told.clone(),
            gate: gate.clone(),
        };
        let path = "/fr/ameleo/Agent";
        let (_agent, connection) = tokio::try_join!(
            zbus::connection::Builder::unix_stream(theirs)
                .server(zbus::Guid::generate())
                .p2p()
                .serve_at(path, fake())
                .serve_at(path, FakeFiles(fake()))
                .build(),
            zbus::connection::Builder::unix_stream(ours).p2p().build(),
        )
        .unwrap();
        let clipboard = Clipboard::new();
        let (mut viewer, mut follow) = clipboard.viewer(Exchanges::ALL);
        let followed = clipboard.clone();
        tokio::spawn(async move { followed.follow(&connection).await });
        while clipboard.agent().is_none() {
            tokio::task::yield_now().await;
        }

        let grab = encode(Message::Grab(ClipboardGrab {
            mimes: vec![mime::TEXT.into()],
        }));
        viewer.message(&grab).unwrap();
        assert_eq!(seen.recv().await.unwrap(), "grab 1");
        // Frozen: the calls return, whatever comes.
        let lock = |id| encode(Message::Lock(ClipboardLock { clip_data_id: id }));
        viewer.message(&grab).unwrap();
        viewer.message(&lock(7)).unwrap();
        viewer.message(&grab).unwrap();
        let read = encode(Message::FileRequest(ClipboardFileRequest {
            id: 5,
            index: 0,
            size: false,
            offset: 0,
            length: 1,
            clip_data_id: Some(7),
        }));
        viewer.message(&read).unwrap();
        for id in 100..100 + 2 * MAX_TOLD as u32 {
            viewer.message(&lock(id)).unwrap();
        }
        assert!(clipboard.telling.waiting.lock().unwrap().told.len() <= MAX_TOLD);
        assert_eq!(viewer.copies, 3);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(seen.try_recv().is_err());

        // It answers again.
        gate.add_permits(Semaphore::MAX_PERMITS / 2);
        assert_eq!(seen.recv().await.unwrap(), "lock 7");
        assert_eq!(seen.recv().await.unwrap(), "grab 3");
        let (answer, _) = follow.outgoing.recv().await.unwrap();
        let answer = ClipboardMessage::decode(&answer[..]).unwrap().message;
        assert!(
            matches!(answer, Some(Message::FileData(ref d)) if d.id == 5 && !d.failed),
            "{answer:?}"
        );
        // A session that ends gives the clipboard back.
        viewer.release();
        while seen.recv().await.unwrap() != "release" {}
    }

    /// Each way, text and images, and files, pass by their own right alone.
    #[tokio::test]
    async fn what_is_not_allowed_does_not_pass() {
        type Set = fn(&mut Exchanges);
        let rights: [(Set, [bool; 4]); 5] = [
            (|_| (), [false; 4]),
            (|e| e.clipboard_to_vm = true, [true, false, false, false]),
            (|e| e.files_to_vm = true, [false, true, false, false]),
            (|e| e.clipboard_from_vm = true, [false, false, true, false]),
            (|e| e.files_from_vm = true, [false, false, false, true]),
        ];
        for (set, [text_in, files_in, text_out, files_out]) in rights {
            let mut exchanges = Exchanges::default();
            set(&mut exchanges);
            let clipboard = Clipboard::new();
            let (mut viewer, mut follow) = clipboard.viewer(exchanges);
            let decode = |m: &[u8]| ClipboardMessage::decode(m).unwrap().message;

            // From the VM: what the client is told of, then what it asks for all the same.
            let told = viewer.opened(vec![mime::TEXT.into(), FILE_LIST_MIME.into()]);
            let expected: Vec<String> = [(text_out, mime::TEXT), (files_out, FILE_LIST_MIME)]
                .into_iter()
                .filter(|(allowed, _)| *allowed)
                .map(|(_, mime)| mime.to_string())
                .collect();
            match decode(&told[0]) {
                Some(Message::Grab(ClipboardGrab { mimes })) => assert_eq!(mimes, expected),
                Some(Message::Release(_)) => assert!(expected.is_empty()),
                other => panic!("{other:?}"),
            }
            // A read refused is answered at once; one allowed goes to the guest (whose agent
            // is not there), and is answered apart.
            for (mime, allowed) in [(mime::TEXT, text_out), (FILE_LIST_MIME, files_out)] {
                let ask = encode(Message::Request(ClipboardRequest {
                    id: 3,
                    mimes: vec![mime.into()],
                }));
                assert_eq!(viewer.message(&ask).unwrap().is_empty(), allowed, "{mime}");
                if allowed {
                    follow.outgoing.recv().await.unwrap();
                }
            }
            let ask = encode(Message::FileRequest(ClipboardFileRequest {
                id: 4,
                index: 0,
                size: false,
                offset: 0,
                length: 1,
                clip_data_id: None,
            }));
            assert_eq!(viewer.message(&ask).unwrap().is_empty(), files_out);

            // To the VM: what the guest asks for, and a client that gives another type.
            for (asked, allowed) in [(mime::TEXT, text_in), (mime::FILE_LIST, files_in)] {
                for (given, given_allowed) in [(mime::TEXT, text_in), (FILE_LIST_MIME, files_in)] {
                    let (reply, mut pasted) = oneshot::channel();
                    let sent = viewer.host_call(HostCall::Data {
                        mimes: vec![asked.into()],
                        reply,
                    });
                    assert_eq!(sent.len(), usize::from(allowed), "{asked}");
                    let Some(Message::Request(request)) = sent.first().and_then(|m| decode(m))
                    else {
                        assert_eq!(pasted.try_recv().unwrap(), None);
                        continue;
                    };
                    let list = ClipboardFileList {
                        files: vec![ClipboardFile {
                            path: "a".into(),
                            ..Default::default()
                        }],
                    };
                    let give = encode(Message::Data(ClipboardData {
                        id: request.id,
                        mime: given.into(),
                        data: list.encode_to_vec(),
                        last: true,
                    }));
                    viewer.message(&give).unwrap();
                    let pasted = pasted.try_recv().unwrap();
                    assert_eq!(pasted.is_some(), given_allowed, "{asked}, given {given}");
                }
            }
            // Even with a list, which the guest gets by the same right.
            viewer.lists.insert(viewer.copies, vec![0]);
            viewer.listed = Some(viewer.copies);
            let (reply, _read) = oneshot::channel();
            let request = FilePiece {
                index: 0,
                size: false,
                offset: 0,
                length: 1,
                clip_data_id: None,
            };
            let sent = viewer.host_call(HostCall::File { request, reply });
            assert_eq!(sent.len(), usize::from(files_in));
        }
    }

    /// A copy the guest may not get takes the viewer's last one back: the guest is told of the
    /// types allowed alone, then of none.
    #[tokio::test]
    async fn a_copy_not_allowed_takes_the_last_one_back() {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let (told, mut seen) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(Semaphore::MAX_PERMITS / 2));
        let path = "/fr/ameleo/Agent";
        let (_agent, connection) = tokio::try_join!(
            zbus::connection::Builder::unix_stream(theirs)
                .server(zbus::Guid::generate())
                .p2p()
                .serve_at(path, FakeAgent { told, gate })
                .build(),
            zbus::connection::Builder::unix_stream(ours).p2p().build(),
        )
        .unwrap();
        let clipboard = Clipboard::new();
        let (mut viewer, _follow) = clipboard.viewer(Exchanges {
            clipboard_to_vm: true,
            ..Default::default()
        });
        let followed = clipboard.clone();
        tokio::spawn(async move { followed.follow(&connection).await });
        while clipboard.agent().is_none() {
            tokio::task::yield_now().await;
        }
        let grab = |mimes: &[&str]| {
            encode(Message::Grab(ClipboardGrab {
                mimes: mimes.iter().map(|m| m.to_string()).collect(),
            }))
        };
        viewer.message(&grab(&[FILE_LIST_MIME])).unwrap();
        viewer
            .message(&grab(&[mime::TEXT, FILE_LIST_MIME]))
            .unwrap();
        assert_eq!(seen.recv().await.unwrap(), "grab 1");
        viewer.message(&grab(&[FILE_LIST_MIME])).unwrap();
        assert_eq!(seen.recv().await.unwrap(), "release");
        assert!(clipboard.owner.lock().unwrap().is_none());
    }

    /// A guest that copies keeps the clipboard, whatever waited to take it; a lock given up
    /// before it was told is not; the reads that came after them go. Without an agent, nothing
    /// waits.
    #[tokio::test]
    async fn what_is_outdated_is_not_told() {
        let telling = Telling::new();
        telling.tell(Told::Lock(1));
        telling.before().await;
        telling.follow(true);
        telling.tell(Told::Lock(2));
        telling.tell(Told::Grab(1, Vec::new()));
        telling.tell(Told::Lock(3));
        telling.tell(Told::Unlock(2));
        telling.tell(Told::Release);
        telling.guest_copied();
        let before = telling.before();
        let mut told = Vec::new();
        for _ in 0..3 {
            let (number, next) = telling.next().await;
            told.push(next);
            telling.done.send_replace(number);
        }
        assert_eq!(told, [Told::Nothing, Told::Lock(3), Told::Nothing]);
        before.await;
        // The agent goes with one waiting: the read behind it does not wait for ever.
        telling.tell(Told::Lock(4));
        let before = telling.before();
        telling.follow(false);
        before.await;
    }

    /// Give the guest the viewer's list of `paths`, as it asks for it now.
    fn list(viewer: &mut ViewerClipboard, paths: &[&str]) {
        let (id, _answer) = paste(viewer);
        give_list(viewer, id, paths);
    }

    fn give_list(viewer: &mut ViewerClipboard, id: u32, paths: &[&str]) {
        let files = paths
            .iter()
            .map(|path| ClipboardFile {
                path: path.to_string(),
                directory: false,
                size: 1,
                modified_ms: 0,
            })
            .collect();
        let message = encode(Message::Data(ClipboardData {
            id,
            mime: FILE_LIST_MIME.into(),
            data: ClipboardFileList { files }.encode_to_vec(),
            last: true,
        }));
        viewer.message(&message).unwrap();
    }

    /// The viewer's file the guest reads as `index`, under a lock or not; `None` if refused.
    fn file_read(viewer: &mut ViewerClipboard, index: u32, lock: Option<u32>) -> Option<u32> {
        let (reply, _answer) = oneshot::channel();
        let request = FilePiece {
            index,
            size: true,
            offset: 0,
            length: 8,
            clip_data_id: lock,
        };
        let sent = viewer.host_call(HostCall::File { request, reply });
        match ClipboardMessage::decode(&sent.first()?[..])
            .unwrap()
            .message
        {
            Some(Message::FileRequest(request)) => Some(request.index),
            other => panic!("{other:?}"),
        }
    }

    /// A read names a file of the list the guest had when it locked, whatever the viewer copied
    /// since; without a lock, it is refused once the viewer copied something else.
    #[test]
    fn a_new_copy_leaves_the_one_being_read() {
        let mut viewer = viewer();
        assert_eq!(file_read(&mut viewer, 0, None), None, "no list yet");
        // The guest locks a copy, then gets its list: a path Windows cannot take is left out.
        viewer.copies = 1;
        viewer.host_call(HostCall::Lock(1));
        list(&mut viewer, &["a:b", "a", "b"]);
        assert_eq!(file_read(&mut viewer, 0, Some(1)), Some(1));
        assert_eq!(file_read(&mut viewer, 0, None), Some(1));

        // The viewer copies again.
        viewer.copies = 2;
        assert_eq!(file_read(&mut viewer, 1, Some(1)), Some(2));
        assert_eq!(file_read(&mut viewer, 0, None), None);
        viewer.host_call(HostCall::Lock(2));
        assert_eq!(file_read(&mut viewer, 0, Some(2)), None, "its list first");
        list(&mut viewer, &["c"]);
        assert_eq!(file_read(&mut viewer, 1, Some(1)), Some(2));
        assert_eq!(file_read(&mut viewer, 0, Some(2)), Some(0));
        assert_eq!(file_read(&mut viewer, 1, Some(2)), None);
        // A lock the guest took elsewhere: the current copy.
        assert_eq!(file_read(&mut viewer, 0, Some(9)), Some(0));

        // A list asked for before a copy, and given after it: the new copy's, refused.
        let (id, answer) = paste(&mut viewer);
        viewer.copies = 3;
        give_list(&mut viewer, id, &["d"]);
        assert!(answer.blocking_recv().unwrap().is_none());
        assert_eq!(file_read(&mut viewer, 0, Some(2)), Some(0));

        // Unlocked, the first list goes.
        viewer.host_call(HostCall::Unlock(1));
        assert_eq!(viewer.lists.len(), 1);
    }
}
