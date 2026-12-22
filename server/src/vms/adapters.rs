// SPDX-License-Identifier: MPL-2.0

//! VM adapters: VM managers that connect to the server's Unix socket, speak D-Bus peer to peer
//! on it, and announce their VMs (`docs/design/vm-adapters.md`, the `qdw-adapter` crate). The
//! server keeps what each one said, follows its changes, and asks it to start a VM, or reset
//! one; together, they are one provider.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::future::BoxFuture;
use futures_util::{FutureExt, StreamExt};
use qdw_adapter::wire::{
    ADAPTER_INTERFACE, ADAPTER_PATH, AdapterProxy, HOST_PATH, VERSION, VmDict,
};
use qdw_adapter::{Action, Display, State, Vm};
use qdw_protocol::broker::v1::VmState;
use qdw_qemu::display::Attach;
use tracing::{debug, info, warn};

use crate::vms::providers::{Candidate, Provider};

/// How long an adapter has to register once connected.
const REGISTER_TIME: Duration = Duration::from_secs(10);
/// How long an adapter may take to start a VM, and to list them.
const START_TIME: Duration = Duration::from_secs(180);
const LIST_TIME: Duration = Duration::from_secs(10);
/// How long an adapter may take to reset a VM.
const RESET_TIME: Duration = Duration::from_secs(30);

/// The adapters connected, and which one keeps each VM.
#[derive(Clone, Default)]
pub struct Adapters {
    registry: Arc<Mutex<Registry<AdapterProxy<'static>>>>,
    inventory_changed: Arc<tokio::sync::Notify>,
}

/// What the adapters announced. A VM two of them announce is kept by the first to announce
/// it; when that one drops it, or goes, the VM passes to the earliest registered adapter
/// that still announces it. `P` is what reaches an adapter (a proxy; nothing in the tests).
struct Registry<P> {
    /// In the order they registered.
    entries: Vec<Entry<P>>,
    /// Who keeps each VM: its UUID (lower case), the entry's id.
    claims: HashMap<String, u64>,
}

impl<P> Default for Registry<P> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            claims: HashMap::new(),
        }
    }
}

struct Entry<P> {
    /// Tells this connection from the others, a later one by the same name included.
    id: u64,
    name: String,
    handle: P,
    /// Its VMs, by UUID (lower case).
    vms: HashMap<String, Vm>,
}

impl<P: Clone> Registry<P> {
    /// A new adapter and its VMs. Returns, for each VM another adapter keeps, that one's name.
    fn add(
        &mut self,
        id: u64,
        name: &str,
        handle: P,
        vms: HashMap<String, Vm>,
    ) -> Vec<(String, String)> {
        let mut uuids: Vec<String> = vms.keys().cloned().collect();
        uuids.sort();
        self.entries.push(Entry {
            id,
            name: name.to_owned(),
            handle,
            vms,
        });
        uuids
            .into_iter()
            .filter_map(|uuid| {
                let keeper = self.claim(id, &uuid)?;
                Some((uuid, keeper))
            })
            .collect()
    }

    /// The adapter `id` announces `vm`. Returns the name of another adapter keeping it.
    fn changed(&mut self, id: u64, uuid: String, vm: Vm) -> Option<String> {
        let entry = self.entries.iter_mut().find(|e| e.id == id)?;
        entry.vms.insert(uuid.clone(), vm);
        self.claim(id, &uuid)
    }

    /// The adapter `id` no longer announces the VM `uuid`.
    fn removed(&mut self, id: u64, uuid: &str) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
            entry.vms.remove(uuid);
        }
        if self.claims.get(uuid) == Some(&id) {
            self.pass(uuid);
        }
    }

    /// The adapter `id` went, with its VMs.
    fn gone(&mut self, id: u64) {
        let Some(at) = self.entries.iter().position(|e| e.id == id) else {
            return;
        };
        let entry = self.entries.remove(at);
        for uuid in entry.vms.keys() {
            if self.claims.get(uuid) == Some(&id) {
                self.pass(uuid);
            }
        }
    }

    /// `uuid` is the adapter `id`'s if no one keeps it; otherwise, the keeper's name if not `id`.
    fn claim(&mut self, id: u64, uuid: &str) -> Option<String> {
        let keeper = *self.claims.entry(uuid.to_owned()).or_insert(id);
        (keeper != id)
            .then(|| self.entries.iter().find(|e| e.id == keeper))
            .flatten()
            .map(|e| e.name.clone())
    }

    /// The VM `uuid` passes to the earliest adapter that announces it, if any.
    fn pass(&mut self, uuid: &str) {
        match self.entries.iter().find(|e| e.vms.contains_key(uuid)) {
            Some(next) => {
                self.claims.insert(uuid.to_owned(), next.id);
            }
            None => {
                self.claims.remove(uuid);
            }
        }
    }

    /// Each VM kept, with its keeper.
    fn kept(&self) -> impl Iterator<Item = (&String, &Vm)> {
        self.claims.iter().filter_map(|(uuid, id)| {
            let entry = self.entries.iter().find(|e| e.id == *id)?;
            Some((uuid, entry.vms.get(uuid)?))
        })
    }

    /// The adapter keeping the VM `uuid`, its name and handle, if the VM lists `action`.
    fn owner(&self, uuid: &str, action: Action) -> Option<(String, P)> {
        let id = self.claims.get(uuid)?;
        let entry = self.entries.iter().find(|e| e.id == *id)?;
        entry
            .vms
            .get(uuid)?
            .actions
            .contains(&action)
            .then(|| (entry.name.clone(), entry.handle.clone()))
    }
}

impl Provider for Adapters {
    fn name(&self) -> &'static str {
        "adapters"
    }

    fn candidates(&self) -> BoxFuture<'_, Result<Vec<Candidate>>> {
        let candidates = self
            .registry
            .lock()
            .unwrap()
            .kept()
            .map(|(uuid, vm)| Candidate {
                attach: attach(vm),
                uuid: Some(uuid.clone()),
                names: vm.names.clone(),
                label: vm.label.clone(),
                startable: vm.state == State::Off && vm.actions.contains(&Action::Start),
                state: match vm.state {
                    State::Running => VmState::Running,
                    State::Off => VmState::Off,
                    State::Paused => VmState::Paused,
                    State::Starting => VmState::Starting,
                    State::Stopping => VmState::Stopping,
                },
            })
            .collect();
        async move { Ok(candidates) }.boxed()
    }

    fn start<'a>(&'a self, uuid: &'a str) -> BoxFuture<'a, Result<()>> {
        async move {
            let (name, proxy) = self
                .owner(uuid, Action::Start)
                .with_context(|| format!("no adapter starts the VM {uuid}"))?;
            info!(adapter = name, uuid, "starting the VM");
            tokio::time::timeout(START_TIME, proxy.start(uuid))
                .await
                .with_context(|| format!("the adapter {name} did not start the VM in time"))?
                .with_context(|| format!("the adapter {name} did not start the VM"))
        }
        .boxed()
    }
}

/// Where to attach to `vm`'s display: while it runs, and the adapter says where.
fn attach(vm: &Vm) -> Option<Attach> {
    if !matches!(vm.state, State::Running | State::Paused) {
        return None;
    }
    Some(match vm.display.clone()? {
        Display::Qmp(qmp) => Attach::P2p { qmp },
        Display::Bus(address) => Attach::Bus { address },
    })
}

/// A signal an adapter emitted.
enum Signal {
    Changed(VmDict),
    Removed(String),
}

impl Signal {
    /// `message`, if it is one of the adapter's signals, well formed.
    fn of(message: &zbus::Message) -> Option<Self> {
        if message.message_type() != zbus::message::Type::Signal {
            return None;
        }
        let header = message.header();
        if header.path()?.as_str() != ADAPTER_PATH
            || header.interface()?.as_str() != ADAPTER_INTERFACE
        {
            return None;
        }
        let body = message.body();
        match header.member()?.as_str() {
            "VmChanged" => body.deserialize().ok().map(Self::Changed),
            "VmRemoved" => body.deserialize().ok().map(Self::Removed),
            _ => None,
        }
    }
}

impl Adapters {
    /// Wait for an adapter to change the inventory.
    pub async fn inventory_changed(&self) {
        self.inventory_changed.notified().await;
    }

    /// The adapter keeping the VM `uuid`, if the VM lists `action`.
    fn owner(&self, uuid: &str, action: Action) -> Option<(String, AdapterProxy<'static>)> {
        self.registry.lock().unwrap().owner(uuid, action)
    }

    /// What resets the VM `uuid`: its adapter, if it lists the reset. The adapter is looked
    /// for again at each reset: it may have reconnected since.
    pub fn reset_control(&self, uuid: &str) -> Option<Reset> {
        self.owner(uuid, Action::Reset)?;
        Some(Reset {
            adapters: self.clone(),
            uuid: uuid.to_owned(),
        })
    }

    /// Take the adapters that connect to `listener`, until the server ends.
    pub async fn accept(self, listener: tokio::net::UnixListener) {
        let ids = AtomicU64::new(0);
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let id = ids.fetch_add(1, Ordering::Relaxed);
                    let adapters = self.clone();
                    tokio::spawn(async move {
                        let peer = stream.peer_cred().ok();
                        let (uid, pid) = (peer.map(|p| p.uid()), peer.and_then(|p| p.pid()));
                        if let Err(e) = adapters.serve(id, stream).await {
                            warn!(?uid, ?pid, error = %format!("{e:#}"), "adapter");
                        }
                        adapters.registry.lock().unwrap().gone(id);
                        adapters.inventory_changed.notify_one();
                    });
                }
                Err(e) => {
                    warn!(error = %e, "adapter not accepted");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    /// One adapter: its registration, its VMs, then its changes until it goes. Its signals
    /// are read off the one stream of its messages, so they apply in the order it sent them.
    async fn serve(&self, id: u64, stream: tokio::net::UnixStream) -> Result<()> {
        let (registered, name) = tokio::sync::oneshot::channel();
        let connection = zbus::connection::Builder::unix_stream(stream.into_std()?)
            .server(zbus::Guid::generate())
            .p2p()
            .auth_mechanism(zbus::connection::AuthMechanism::External)
            .method_timeout(START_TIME)
            .serve_at(
                HOST_PATH,
                Host {
                    registered: Mutex::new(Some(registered)),
                },
            )
            .build()
            .await
            .context("D-Bus handshake with an adapter")?;
        // Read from the start: no signal is missed.
        let mut messages = zbus::MessageStream::from(&connection);
        let name = tokio::time::timeout(REGISTER_TIME, name)
            .await
            .context("the adapter did not register in time")?
            .context("the adapter did not register")?;
        let proxy = AdapterProxy::builder(&connection)
            .build()
            .await
            .context("the adapter's object")?;
        // The signals sent while it lists are kept, and applied after the list, in order.
        let mut early = Vec::new();
        let listed = {
            let listing = tokio::time::timeout(LIST_TIME, proxy.list_vms());
            tokio::pin!(listing);
            loop {
                tokio::select! {
                    listed = &mut listing => break listed
                        .context("the adapter did not list its VMs in time")?
                        .context("the adapter's VMs")?,
                    message = messages.next() => match message {
                        None => bail!("the adapter went while listing its VMs"),
                        Some(Ok(message)) => early.extend(Signal::of(&message)),
                        Some(Err(_)) => {}
                    },
                }
            }
        };
        let vms: HashMap<String, Vm> = listed.into_iter().filter_map(|d| read(&name, d)).collect();
        info!(adapter = name, vms = vms.len(), "adapter registered");
        let kept = self.registry.lock().unwrap().add(id, &name, proxy, vms);
        for (uuid, keeper) in kept {
            two(&uuid, &name, &keeper);
        }
        for signal in early {
            self.apply(id, &name, signal);
        }
        self.inventory_changed.notify_one();
        loop {
            match messages.next().await {
                None => {
                    info!(adapter = name, "adapter gone");
                    return Ok(());
                }
                Some(Ok(message)) => {
                    if let Some(signal) = Signal::of(&message) {
                        self.apply(id, &name, signal);
                    }
                }
                Some(Err(_)) => {}
            }
        }
    }

    /// The signal `signal` of the adapter `id`, named `name`.
    fn apply(&self, id: u64, name: &str, signal: Signal) {
        match signal {
            Signal::Changed(dict) => {
                let Some((uuid, vm)) = read(name, dict) else {
                    return;
                };
                debug!(
                    adapter = name,
                    uuid,
                    state = vm.state.as_str(),
                    "VM changed"
                );
                let keeper = self.registry.lock().unwrap().changed(id, uuid.clone(), vm);
                if let Some(keeper) = keeper {
                    two(&uuid, name, &keeper);
                }
            }
            Signal::Removed(uuid) => {
                let uuid = uuid.to_ascii_lowercase();
                debug!(adapter = name, uuid, "VM removed");
                self.registry.lock().unwrap().removed(id, &uuid);
            }
        }
        self.inventory_changed.notify_one();
    }
}

/// Warn that `name` announces the VM `uuid`, which `keeper` keeps.
fn two(uuid: &str, name: &str, keeper: &str) {
    warn!(
        uuid,
        adapter = name,
        first = keeper,
        "two adapters announce this VM: the first one keeps it"
    );
}

/// A VM an adapter announced, by its UUID; `None`, and a warning, when it is not well formed.
fn read(adapter: &str, dict: VmDict) -> Option<(String, Vm)> {
    let vm = match Vm::try_from(dict) {
        Ok(vm) => vm,
        Err(e) => {
            warn!(adapter, error = e, "VM left out");
            return None;
        }
    };
    let Some(uuid) = crate::vms::normalize(&vm.uuid) else {
        warn!(adapter, uuid = vm.uuid, "VM left out: not a UUID");
        return None;
    };
    Some((uuid, vm))
}

/// `fr.ameleo.Host.Adapters1`: what an adapter calls.
struct Host {
    registered: Mutex<Option<tokio::sync::oneshot::Sender<String>>>,
}

#[zbus::interface(name = "fr.ameleo.Host.Adapters1")]
impl Host {
    fn register(
        &self,
        name: String,
        _options: HashMap<String, zbus::OwnedVariant>,
    ) -> zbus::fdo::Result<()> {
        if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
            return Err(zbus::fdo::Error::InvalidArgs(
                "an adapter's name: 1 to 64 characters, no control ones".into(),
            ));
        }
        let Some(registered) = self.registered.lock().unwrap().take() else {
            return Err(zbus::fdo::Error::Failed("already registered".into()));
        };
        let _ = registered.send(name);
        Ok(())
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        VERSION
    }
}

/// A VM's reset, through the adapter keeping it when asked.
pub struct Reset {
    adapters: Adapters,
    uuid: String,
}

impl Reset {
    pub async fn run(&self) -> Result<()> {
        let (name, proxy) = self
            .adapters
            .owner(&self.uuid, Action::Reset)
            .context("no adapter resets this VM now")?;
        tokio::time::timeout(RESET_TIME, proxy.reset(&self.uuid))
            .await
            .with_context(|| format!("the adapter {name} did not reset the VM in time"))?
            .with_context(|| format!("the adapter {name} did not reset the VM"))
    }
}

/// The socket adapters connect to, at `path`: one left by a server before is replaced. The
/// directory decides who may connect (`packaging/qemu-dbus-webrtc.tmpfiles`: set-group-ID,
/// the group `qemu-dbus-webrtc-adapters`); the socket is the owner's and the group's.
pub fn listen(path: &Path) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let Some(dir) = path.parent().filter(|d| d.is_dir()) else {
        bail!("no directory for {}", path.display());
    };
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if !metadata.file_type().is_socket() {
            bail!("{} is there, and not a socket", path.display());
        }
        std::fs::remove_file(path)
            .with_context(|| format!("removing the former {}", path.display()))?;
    }
    let listener = tokio::net::UnixListener::bind(path)
        .with_context(|| format!("listening on {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))
        .with_context(|| format!("the permissions of {}", path.display()))?;
    debug!(dir = %dir.display(), "adapters' directory");
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use qdw_adapter::{Adapter, Error, Events};
    use std::sync::atomic::AtomicUsize;

    const UUID: &str = "C6A5B3C4-2F6E-4A8E-9D1B-0D3C1F0E7A42";
    const OTHER: &str = "0b8f1e2a-6d3c-4f5e-8a9b-1c2d3e4f5a6b";

    fn vm(uuid: &str, state: State, actions: &[Action]) -> Vm {
        Vm {
            uuid: uuid.into(),
            names: vec!["desk-1".into()],
            label: None,
            state,
            actions: actions.to_vec(),
            display: (state == State::Running).then(|| Display::Qmp("/run/test/desk-1.qmp".into())),
        }
    }

    /// The `Events` a fake's `watch` was given, waited for: a change told before is lost.
    struct Watched(tokio::sync::watch::Sender<Option<Events>>);

    impl Watched {
        fn new() -> Self {
            Self(tokio::sync::watch::Sender::new(None))
        }

        async fn events(&self) -> Events {
            let events = self
                .0
                .subscribe()
                .wait_for(Option::is_some)
                .await
                .unwrap()
                .clone();
            events.unwrap()
        }

        async fn watch(&self, events: Events) {
            self.0.send_replace(Some(events));
            std::future::pending::<()>().await;
        }
    }

    /// One VM, off until started.
    struct Fake {
        started: Mutex<bool>,
        watched: Watched,
    }

    impl Fake {
        fn vm(&self) -> Vm {
            let running = *self.started.lock().unwrap();
            vm(
                UUID,
                if running { State::Running } else { State::Off },
                &[Action::Start],
            )
        }
    }

    impl Adapter for Fake {
        fn name(&self) -> &str {
            "fake"
        }

        async fn list(&self) -> Result<Vec<Vm>, Error> {
            Ok(vec![self.vm()])
        }

        async fn start(&self, _: &str) -> Result<(), Error> {
            *self.started.lock().unwrap() = true;
            self.watched.events().await.changed(&self.vm()).await;
            Ok(())
        }

        async fn watch(&self, events: Events) {
            self.watched.watch(events).await;
        }
    }

    /// A socket in a directory of its own, for the test `name`.
    fn socket(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("qdw-adapters-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("adapters.socket")
    }

    fn serve(adapter: impl Adapter, path: &Path) -> tokio::task::JoinHandle<()> {
        let path = path.to_owned();
        tokio::spawn(async move {
            qdw_adapter::run_at(adapter, &path).await;
        })
    }

    async fn until(adapters: &Adapters, what: impl Fn(&[Candidate]) -> bool) -> Vec<Candidate> {
        for _ in 0..200 {
            let candidates = adapters.candidates().await.unwrap();
            if what(&candidates) {
                return candidates;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("never came");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_adapter_s_vms_are_candidates_and_start() {
        let path = socket("start");
        // A socket left over is replaced.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        let adapters = Adapters::default();
        tokio::spawn(adapters.clone().accept(listen(&path).unwrap()));
        let runner = serve(
            Fake {
                started: Mutex::new(false),
                watched: Watched::new(),
            },
            &path,
        );

        let off = until(&adapters, |c| !c.is_empty()).await;
        assert_eq!(off.len(), 1);
        assert_eq!(
            off[0].uuid.as_deref(),
            Some(UUID.to_ascii_lowercase().as_str())
        );
        assert_eq!(off[0].names, ["desk-1"]);
        assert!(off[0].attach.is_none());
        assert!(off[0].startable);
        assert_eq!(off[0].state, VmState::Off);
        tokio::time::timeout(LIST_TIME, adapters.inventory_changed())
            .await
            .unwrap();
        // Its reset is not the adapter's.
        assert!(adapters.reset_control(&UUID.to_ascii_lowercase()).is_none());

        adapters.start(&UUID.to_ascii_lowercase()).await.unwrap();
        let running = until(&adapters, |c| c.first().is_some_and(|c| c.attach.is_some())).await;
        assert!(matches!(
            &running[0].attach,
            Some(Attach::P2p { qmp }) if qmp == Path::new("/run/test/desk-1.qmp")
        ));
        assert!(!running[0].startable);
        assert_eq!(running[0].state, VmState::Running);
        tokio::time::timeout(LIST_TIME, adapters.inventory_changed())
            .await
            .unwrap();

        // Gone, its VMs go with it.
        runner.abort();
        until(&adapters, |c| c.is_empty()).await;
        assert!(adapters.start(&UUID.to_ascii_lowercase()).await.is_err());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Tells, while the server lists, that `OTHER` changed and went (or went and changed).
    struct Order {
        removed_last: bool,
        watched: Watched,
    }

    impl Adapter for Order {
        fn name(&self) -> &str {
            "order"
        }

        async fn list(&self) -> Result<Vec<Vm>, Error> {
            let events = self.watched.events().await;
            let other = vm(OTHER, State::Running, &[]);
            if self.removed_last {
                events.changed(&other).await;
                events.removed(OTHER).await;
            } else {
                events.removed(OTHER).await;
                events.changed(&other).await;
            }
            // The signals leave before the answer, most often: they wait for the list.
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(vec![vm(UUID, State::Off, &[])])
        }

        async fn start(&self, _: &str) -> Result<(), Error> {
            Ok(())
        }

        async fn watch(&self, events: Events) {
            self.watched.watch(events).await;
        }
    }

    /// The signals apply in the order the adapter sent them, those sent while it listed too.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_signals_apply_in_their_order() {
        for removed_last in [true, false] {
            let path = socket(&format!("order-{removed_last}"));
            let adapters = Adapters::default();
            let accepting = tokio::spawn(adapters.clone().accept(listen(&path).unwrap()));
            let runner = serve(
                Order {
                    removed_last,
                    watched: Watched::new(),
                },
                &path,
            );
            until(&adapters, |c| !c.is_empty()).await;
            // Settled: the signals of the list were all applied.
            tokio::time::sleep(Duration::from_millis(200)).await;
            let uuids: Vec<String> = adapters
                .candidates()
                .await
                .unwrap()
                .into_iter()
                .filter_map(|c| c.uuid)
                .collect();
            assert_eq!(
                uuids.contains(&OTHER.to_owned()),
                !removed_last,
                "removed last: {removed_last}, {uuids:?}"
            );
            runner.abort();
            accepting.abort();
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    /// One running VM the adapter resets.
    struct Resets(Arc<AtomicUsize>);

    impl Adapter for Resets {
        fn name(&self) -> &str {
            "resets"
        }

        async fn list(&self) -> Result<Vec<Vm>, Error> {
            Ok(vec![vm(UUID, State::Running, &[Action::Reset])])
        }

        async fn start(&self, _: &str) -> Result<(), Error> {
            Ok(())
        }

        async fn reset(&self, _: &str) -> Result<(), Error> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// A reset taken while attached reaches the adapter after it connected again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reset_follows_the_adapter_that_came_back() {
        let path = socket("reset");
        let adapters = Adapters::default();
        tokio::spawn(adapters.clone().accept(listen(&path).unwrap()));
        let resets = Arc::new(AtomicUsize::new(0));
        let runner = serve(Resets(resets.clone()), &path);
        until(&adapters, |c| !c.is_empty()).await;
        let reset = adapters.reset_control(&UUID.to_ascii_lowercase()).unwrap();
        reset.run().await.unwrap();
        assert_eq!(resets.load(Ordering::SeqCst), 1);

        runner.abort();
        until(&adapters, |c| c.is_empty()).await;
        assert!(reset.run().await.is_err());

        let runner = serve(Resets(resets.clone()), &path);
        until(&adapters, |c| !c.is_empty()).await;
        reset.run().await.unwrap();
        assert_eq!(resets.load(Ordering::SeqCst), 2);
        runner.abort();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn kept(registry: &Registry<()>) -> Vec<(String, State)> {
        let mut kept: Vec<(String, State)> = registry
            .kept()
            .map(|(uuid, vm)| (uuid.clone(), vm.state))
            .collect();
        kept.sort_by(|a, b| a.0.cmp(&b.0));
        kept
    }

    fn keeper(registry: &Registry<()>, uuid: &str) -> Option<String> {
        registry.owner(uuid, Action::Start).map(|(name, ())| name)
    }

    /// A VM two adapters announce is the first announcer's, whatever the registration order;
    /// when that one drops it or goes, it passes to the other.
    #[test]
    fn the_first_to_announce_a_vm_keeps_it() {
        let u = "u";
        let off = vm(u, State::Off, &[Action::Start]);
        let running = vm(u, State::Running, &[Action::Start]);
        let mut registry = Registry::<()>::default();
        // A registers without the VM; B announces it running; A announces it off.
        assert!(registry.add(1, "a", (), HashMap::new()).is_empty());
        assert!(
            registry
                .add(2, "b", (), HashMap::from([(u.into(), running.clone())]))
                .is_empty()
        );
        assert_eq!(
            registry.changed(1, u.into(), off.clone()).as_deref(),
            Some("b")
        );
        assert_eq!(kept(&registry), [(u.into(), State::Running)]);
        assert_eq!(keeper(&registry, u).as_deref(), Some("b"));
        // B announces it again: still B's, no warning.
        assert_eq!(registry.changed(2, u.into(), running.clone()), None);

        // B drops it: A's.
        registry.removed(2, u);
        assert_eq!(kept(&registry), [(u.into(), State::Off)]);
        assert_eq!(keeper(&registry, u).as_deref(), Some("a"));
        // B announces it again: A keeps it.
        assert_eq!(
            registry.changed(2, u.into(), running.clone()).as_deref(),
            Some("a")
        );
        assert_eq!(keeper(&registry, u).as_deref(), Some("a"));

        // A goes: B's. B goes: no one's.
        registry.gone(1);
        assert_eq!(kept(&registry), [(u.into(), State::Running)]);
        assert_eq!(keeper(&registry, u).as_deref(), Some("b"));
        registry.gone(2);
        assert!(kept(&registry).is_empty());
        assert_eq!(keeper(&registry, u), None);
        assert!(registry.claims.is_empty());

        // A removal by one that does not keep it changes nothing.
        registry.add(3, "c", (), HashMap::from([(u.into(), off.clone())]));
        registry.add(4, "d", (), HashMap::from([(u.into(), running.clone())]));
        registry.removed(4, u);
        assert_eq!(keeper(&registry, u).as_deref(), Some("c"));
        // An action the VM does not list: no owner for it.
        assert!(registry.owner(u, Action::Reset).is_none());
        // A change from an adapter gone is dropped.
        registry.gone(3);
        assert_eq!(registry.changed(3, u.into(), off), None);
        assert_eq!(kept(&registry), []);
    }
}
