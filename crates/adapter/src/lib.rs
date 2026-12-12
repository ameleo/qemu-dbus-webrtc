// SPDX-License-Identifier: MPL-2.0

//! VM adapters for qemu-dbus-webrtc: how a VM manager (libvirt, Proxmox VE, an orchestrator of
//! its own...) tells the server which VMs it has, what state they are in, where their display
//! is, and starts them when a client asks for one.
//!
//! An adapter is a long-lived process. It connects to the server's Unix socket, speaks D-Bus
//! peer to peer on it, registers, and answers the server's calls; the contract is in
//! `docs/design/vm-adapters.md`. This crate is that contract for Rust: implement [`Adapter`],
//! then call [`run`].
//!
//! ```no_run
//! use qdw_adapter::{Action, Adapter, Display, Error, State, Vm};
//!
//! struct Mine;
//!
//! impl Adapter for Mine {
//!     fn name(&self) -> &str {
//!         "mine"
//!     }
//!
//!     async fn list(&self) -> Result<Vec<Vm>, Error> {
//!         Ok(vec![Vm {
//!             uuid: "c6a5b3c4-2f6e-4a8e-9d1b-0d3c1f0e7a42".into(),
//!             names: vec!["desk-1".into()],
//!             state: State::Running,
//!             actions: vec![Action::Start],
//!             display: Some(Display::Qmp("/run/mine/desk-1.qmp".into())),
//!         }])
//!     }
//!
//!     async fn start(&self, uuid: &str) -> Result<(), Error> {
//!         Err(Error::Failed(format!("{uuid}: not today")))
//!     }
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     qdw_adapter::run(Mine).await;
//! }
//! ```

pub mod wire;

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use zbus::object_server::SignalEmitter;

pub use wire::Error;
use wire::{ADAPTER_INTERFACE, ADAPTER_PATH, HostProxy, VmDict};

/// Where the server listens for adapters by default.
pub const SOCKET: &str = "/run/qemu-dbus-webrtc/adapters.socket";
/// The environment variable that names another socket.
pub const SOCKET_ENV: &str = "QDW_ADAPTER_SOCKET";

/// How often [`run`] lists the VMs for changes, when the adapter does not [`Adapter::watch`].
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// The first wait before connecting again to the server, doubled up to [`LONGEST_RETRY`].
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LONGEST_RETRY: Duration = Duration::from_secs(30);
/// How long a call to the server may take.
const CALL_TIME: Duration = Duration::from_secs(10);

/// What a VM is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum State {
    Running,
    Off,
    Paused,
    Starting,
    Stopping,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Running => "running",
            State::Off => "off",
            State::Paused => "paused",
            State::Starting => "starting",
            State::Stopping => "stopping",
        }
    }

    /// The state named `name`; one this version does not know is taken as off.
    pub fn parse(name: &str) -> State {
        match name {
            "running" => State::Running,
            "paused" => State::Paused,
            "starting" => State::Starting,
            "stopping" => State::Stopping,
            _ => State::Off,
        }
    }
}

/// What the adapter can do to a VM, besides listing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    Start,
    Reset,
    PowerOff,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Start => "start",
            Action::Reset => "reset",
            Action::PowerOff => "poweroff",
        }
    }

    /// The action named `name`, if this version knows it.
    pub fn parse(name: &str) -> Option<Action> {
        match name {
            "start" => Some(Action::Start),
            "reset" => Some(Action::Reset),
            "poweroff" => Some(Action::PowerOff),
            _ => None,
        }
    }
}

/// Where a running VM's display is: the server attaches to it there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Display {
    /// The VM's QMP socket: the server hands QEMU a peer-to-peer D-Bus connection through it.
    /// QEMU runs `-display dbus,p2p=on`.
    Qmp(PathBuf),
    /// A D-Bus address of a bus on which QEMU owns `org.qemu`: libvirt's bus of the domain.
    Bus(String),
}

/// A VM the adapter manages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vm {
    /// Its SMBIOS UUID, as QEMU's `-uuid`: the server checks it against the VM's own before it
    /// serves the display.
    pub uuid: String,
    /// The names a person may type instead of the UUID.
    pub names: Vec<String>,
    pub state: State,
    pub actions: Vec<Action>,
    /// Where its display is; `None` while it does not run.
    pub display: Option<Display>,
}

/// A VM manager, as the server sees it.
///
/// The futures are `Send`: [`run`] serves the calls on a multi-threaded runtime.
pub trait Adapter: Send + Sync + 'static {
    /// A short identifier, for the server's logs and metrics: `libvirt`, `proxmox`...
    fn name(&self) -> &str;

    /// Every VM this adapter manages.
    fn list(&self) -> impl Future<Output = Result<Vec<Vm>, Error>> + Send;

    /// Start the VM `uuid`, which is off. Returns once it runs and its display is reachable.
    fn start(&self, uuid: &str) -> impl Future<Output = Result<(), Error>> + Send;

    /// Reset the VM `uuid`, hard. Only asked when the VM lists [`Action::Reset`].
    fn reset(&self, uuid: &str) -> impl Future<Output = Result<(), Error>> + Send {
        let _ = uuid;
        async { Err(Error::Unsupported("this adapter does not reset VMs".into())) }
    }

    /// Power the VM `uuid` off, hard. Only asked when the VM lists [`Action::PowerOff`].
    fn power_off(&self, uuid: &str) -> impl Future<Output = Result<(), Error>> + Send {
        let _ = uuid;
        async {
            Err(Error::Unsupported(
                "this adapter does not power VMs off".into(),
            ))
        }
    }

    /// Tell the server of the changes as they happen, through `events`, for as long as the
    /// adapter runs. When this returns (at once, by default), [`run`] lists the VMs every
    /// [`POLL_INTERVAL`] instead and tells the server of the differences.
    fn watch(&self, events: Events) -> impl Future<Output = ()> + Send {
        let _ = events;
        async {}
    }
}

/// Tells the server of the changes to the VMs. Changes while the server is not connected are
/// dropped: when it connects again, it lists the VMs anew.
#[derive(Clone)]
pub struct Events {
    signals: mpsc::UnboundedSender<Signal>,
}

/// A change, on its way to the connection.
enum Signal {
    Changed(VmDict),
    Removed(String),
}

impl Events {
    /// `vm` appeared, or changed.
    pub async fn changed(&self, vm: &Vm) {
        let _ = self.signals.send(Signal::Changed(VmDict::from(vm)));
    }

    /// The VM `uuid` is no longer this adapter's.
    pub async fn removed(&self, uuid: &str) {
        let _ = self.signals.send(Signal::Removed(uuid.to_owned()));
    }
}

/// Serve `adapter` to the server, at [`SOCKET`] or where [`SOCKET_ENV`] says; connect again
/// whenever the server goes away. Never returns.
pub async fn run<A: Adapter>(adapter: A) -> Infallible {
    let socket = std::env::var_os(SOCKET_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| SOCKET.into());
    run_at(adapter, &socket).await
}

/// Serve `adapter` to the server listening at `socket`. Never returns.
pub async fn run_at<A: Adapter>(adapter: A, socket: &Path) -> Infallible {
    let adapter = Arc::new(adapter);
    let (signals, mut pending) = mpsc::unbounded_channel();
    let events = Events { signals };
    // Stopped with this future: a dropped `run_at` leaves nothing behind, the connection
    // included.
    let _follow = AbortOnDrop(tokio::spawn(follow(adapter.clone(), events.clone())));
    let mut wait = FIRST_RETRY;
    loop {
        // What changed while not connected: the server lists the VMs anew.
        while pending.try_recv().is_ok() {}
        let connected = tokio::time::Instant::now();
        match serve(&adapter, socket, &mut pending).await {
            Ok(()) => {
                info!(socket = %socket.display(), "the server closed the connection");
                // A server that closes at once (it refused the VMs) is not hammered: only a
                // connection that lasted starts the waits over.
                if connected.elapsed() >= LONGEST_RETRY {
                    wait = FIRST_RETRY;
                }
            }
            Err(e) => {
                warn!(socket = %socket.display(), error = %e, "not connected to the server")
            }
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(LONGEST_RETRY);
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One connection to the server: register, then serve until it closes.
async fn serve<A: Adapter>(
    adapter: &Arc<A>,
    socket: &Path,
    pending: &mut mpsc::UnboundedReceiver<Signal>,
) -> zbus::Result<()> {
    let stream = tokio::net::UnixStream::connect(socket).await?.into_std()?;
    let connection = zbus::connection::Builder::unix_stream(stream)
        .p2p()
        .auth_mechanism(zbus::connection::AuthMechanism::External)
        .method_timeout(CALL_TIME)
        .serve_at(
            ADAPTER_PATH,
            Served {
                adapter: adapter.clone(),
            },
        )
        .build()
        .await?;
    // Read before registering, so that the end of the connection is not missed.
    let mut messages = zbus::MessageStream::from(&connection);
    HostProxy::builder(&connection)
        .build()
        .await?
        .register(adapter.name(), HashMap::new())
        .await?;
    info!(socket = %socket.display(), name = adapter.name(), "registered with the server");
    loop {
        tokio::select! {
            message = messages.next() => match message {
                None => return Ok(()),
                Some(Err(e)) => debug!(error = %e, "connection to the server"),
                Some(Ok(_)) => {}
            },
            Some(signal) = pending.recv() => {
                let sent = match &signal {
                    Signal::Changed(vm) => emit(&connection, "VmChanged", vm).await,
                    Signal::Removed(uuid) => emit(&connection, "VmRemoved", uuid).await,
                };
                if let Err(e) = sent {
                    debug!(error = %e, "signal not sent to the server");
                }
            }
        }
    }
}

async fn emit<B>(connection: &zbus::Connection, signal: &str, body: &B) -> zbus::Result<()>
where
    B: serde::Serialize + zbus::wire::DynamicType + Sync,
{
    connection
        .emit_signal(None::<&str>, ADAPTER_PATH, ADAPTER_INTERFACE, signal, body)
        .await
}

/// The adapter's changes: its own [`Adapter::watch`], then polling when that returns.
async fn follow<A: Adapter>(adapter: Arc<A>, events: Events) {
    adapter.watch(events.clone()).await;
    let mut known: Option<HashMap<String, Vm>> = None;
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let vms = match adapter.list().await {
            Ok(vms) => vms,
            Err(e) => {
                warn!(error = %e, "VMs not listed");
                continue;
            }
        };
        let now: HashMap<String, Vm> = vms.into_iter().map(|vm| (vm.uuid.clone(), vm)).collect();
        // The first list is what the server reads on its own when it connects.
        if let Some(before) = &known {
            for (uuid, vm) in &now {
                if before.get(uuid) != Some(vm) {
                    events.changed(vm).await;
                }
            }
            for uuid in before.keys() {
                if !now.contains_key(uuid) {
                    events.removed(uuid).await;
                }
            }
        }
        known = Some(now);
    }
}

/// `fr.ameleo.Adapter1`, at [`ADAPTER_PATH`]: the adapter, as the server calls it.
struct Served<A> {
    adapter: Arc<A>,
}

#[zbus::interface(name = "fr.ameleo.Adapter1")]
impl<A: Adapter> Served<A> {
    async fn list_vms(&self) -> Result<Vec<VmDict>, Error> {
        Ok(self
            .adapter
            .list()
            .await?
            .iter()
            .map(VmDict::from)
            .collect())
    }

    async fn start(&self, uuid: String) -> Result<(), Error> {
        self.adapter.start(&uuid).await
    }

    async fn reset(&self, uuid: String) -> Result<(), Error> {
        self.adapter.reset(&uuid).await
    }

    async fn power_off(&self, uuid: String) -> Result<(), Error> {
        self.adapter.power_off(&uuid).await
    }

    /// Declared for the introspection: [`Events`] emits it.
    #[zbus(signal)]
    async fn vm_changed(emitter: &SignalEmitter<'_>, vm: VmDict) -> zbus::Result<()>;

    /// Declared for the introspection: [`Events`] emits it.
    #[zbus(signal)]
    async fn vm_removed(emitter: &SignalEmitter<'_>, uuid: &str) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests;
