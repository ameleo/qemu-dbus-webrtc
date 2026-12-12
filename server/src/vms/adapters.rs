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
use qdw_adapter::wire::{AdapterProxy, HOST_PATH, VERSION, VmDict};
use qdw_adapter::{Action, Display, State, Vm};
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

/// The adapters connected, in the order they registered: the first to announce a UUID keeps it.
#[derive(Clone, Default)]
pub struct Adapters {
    connected: Arc<Mutex<Vec<Connected>>>,
}

struct Connected {
    /// Tells this connection from the others, a later one by the same name included.
    id: u64,
    name: String,
    proxy: AdapterProxy<'static>,
    /// Its VMs, by UUID (lower case).
    vms: HashMap<String, Vm>,
}

impl Provider for Adapters {
    fn name(&self) -> &'static str {
        "adapters"
    }

    fn candidates(&self) -> BoxFuture<'_, Result<Vec<Candidate>>> {
        let candidates = self
            .connected
            .lock()
            .unwrap()
            .iter()
            .flat_map(|adapter| adapter.vms.iter())
            .map(|(uuid, vm)| Candidate {
                attach: attach(vm),
                uuid: Some(uuid.clone()),
                names: vm.names.clone(),
                startable: vm.state == State::Off && vm.actions.contains(&Action::Start),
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

impl Adapters {
    /// The adapter that announced the VM `uuid` first, if the VM lists `action`.
    fn owner(&self, uuid: &str, action: Action) -> Option<(String, AdapterProxy<'static>)> {
        let connected = self.connected.lock().unwrap();
        let adapter = connected.iter().find(|a| a.vms.contains_key(uuid))?;
        adapter.vms[uuid]
            .actions
            .contains(&action)
            .then(|| (adapter.name.clone(), adapter.proxy.clone()))
    }

    /// What resets the VM `uuid`: its adapter, if it lists the reset.
    pub fn reset_control(&self, uuid: &str) -> Option<Reset> {
        self.owner(uuid, Action::Reset).map(|(name, proxy)| Reset {
            name,
            proxy,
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
                        adapters.connected.lock().unwrap().retain(|a| a.id != id);
                    });
                }
                Err(e) => {
                    warn!(error = %e, "adapter not accepted");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    /// One adapter: its registration, its VMs, then its changes until it goes.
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
        let mut messages = zbus::MessageStream::from(&connection);
        let name = tokio::time::timeout(REGISTER_TIME, name)
            .await
            .context("the adapter did not register in time")?
            .context("the adapter did not register")?;
        let proxy = AdapterProxy::builder(&connection)
            .build()
            .await
            .context("the adapter's object")?;
        // Followed before listed: no change is missed in between.
        let mut changed = proxy.receive_vm_changed().await?;
        let mut removed = proxy.receive_vm_removed().await?;
        let listed = tokio::time::timeout(LIST_TIME, proxy.list_vms())
            .await
            .context("the adapter did not list its VMs in time")?
            .context("the adapter's VMs")?;
        let mut vms = HashMap::new();
        for dict in listed {
            if let Some((uuid, vm)) = read(&name, dict) {
                vms.insert(uuid, vm);
            }
        }
        info!(adapter = name, vms = vms.len(), "adapter registered");
        self.claimed(&name, vms.keys());
        self.connected.lock().unwrap().push(Connected {
            id,
            name: name.clone(),
            proxy: proxy.clone(),
            vms,
        });
        loop {
            tokio::select! {
                Some(signal) = changed.next() => {
                    let Ok(args) = signal.args() else { continue };
                    if let Some((uuid, vm)) = read(&name, args.vm) {
                        debug!(adapter = name, uuid, state = vm.state.as_str(), "VM changed");
                        self.claimed(&name, [&uuid]);
                        self.with(id, |vms| {
                            vms.insert(uuid, vm);
                        });
                    }
                }
                Some(signal) = removed.next() => {
                    let Ok(args) = signal.args() else { continue };
                    let uuid = args.uuid.to_ascii_lowercase();
                    debug!(adapter = name, uuid, "VM removed");
                    self.with(id, |vms| {
                        vms.remove(&uuid);
                    });
                }
                message = messages.next() => {
                    if message.is_none() {
                        info!(adapter = name, "adapter gone");
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Change the VMs of the adapter `id`.
    fn with(&self, id: u64, change: impl FnOnce(&mut HashMap<String, Vm>)) {
        if let Some(adapter) = self
            .connected
            .lock()
            .unwrap()
            .iter_mut()
            .find(|a| a.id == id)
        {
            change(&mut adapter.vms);
        }
    }

    /// Warn of the UUIDs `name` announces that another adapter announced first.
    fn claimed<'a>(&self, name: &str, uuids: impl IntoIterator<Item = &'a String>) {
        let connected = self.connected.lock().unwrap();
        for uuid in uuids {
            if let Some(first) = connected
                .iter()
                .find(|a| a.name != name && a.vms.contains_key(uuid))
            {
                warn!(
                    uuid,
                    adapter = name,
                    first = first.name,
                    "two adapters announce this VM: the first one keeps it"
                );
            }
        }
    }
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

/// A VM's reset, through its adapter.
pub struct Reset {
    name: String,
    proxy: AdapterProxy<'static>,
    uuid: String,
}

impl Reset {
    pub async fn run(&self) -> Result<()> {
        tokio::time::timeout(RESET_TIME, self.proxy.reset(&self.uuid))
            .await
            .with_context(|| format!("the adapter {} did not reset the VM in time", self.name))?
            .with_context(|| format!("the adapter {} did not reset the VM", self.name))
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
    use qdw_adapter::{Adapter, Error};

    const UUID: &str = "C6A5B3C4-2F6E-4A8E-9D1B-0D3C1F0E7A42";

    /// One VM, off until started.
    struct Fake {
        started: Mutex<bool>,
        events: Mutex<Option<qdw_adapter::Events>>,
    }

    impl Fake {
        fn vm(&self) -> Vm {
            let running = *self.started.lock().unwrap();
            Vm {
                uuid: UUID.into(),
                names: vec!["desk-1".into()],
                state: if running { State::Running } else { State::Off },
                actions: vec![Action::Start],
                display: running.then(|| Display::Qmp("/run/test/desk-1.qmp".into())),
            }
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
            let events = self.events.lock().unwrap().clone();
            if let Some(events) = events {
                events.changed(&self.vm()).await;
            }
            Ok(())
        }

        async fn watch(&self, events: qdw_adapter::Events) {
            *self.events.lock().unwrap() = Some(events);
            std::future::pending::<()>().await;
        }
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
        let dir = std::env::temp_dir().join(format!("qdw-adapters-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("adapters.socket");
        // A socket left over is replaced.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        let adapters = Adapters::default();
        tokio::spawn(adapters.clone().accept(listen(&path).unwrap()));
        let fake = Fake {
            started: Mutex::new(false),
            events: Mutex::default(),
        };
        let runner = tokio::spawn({
            let path = path.clone();
            async move { qdw_adapter::run_at(fake, &path).await }
        });

        let off = until(&adapters, |c| !c.is_empty()).await;
        assert_eq!(off.len(), 1);
        assert_eq!(
            off[0].uuid.as_deref(),
            Some(UUID.to_ascii_lowercase().as_str())
        );
        assert_eq!(off[0].names, ["desk-1"]);
        assert!(off[0].attach.is_none());
        assert!(off[0].startable);
        // Its reset is not the adapter's.
        assert!(adapters.reset_control(&UUID.to_ascii_lowercase()).is_none());

        adapters.start(&UUID.to_ascii_lowercase()).await.unwrap();
        let running = until(&adapters, |c| c.first().is_some_and(|c| c.attach.is_some())).await;
        assert!(matches!(
            &running[0].attach,
            Some(Attach::P2p { qmp }) if qmp == Path::new("/run/test/desk-1.qmp")
        ));
        assert!(!running[0].startable);

        // Gone, its VMs go with it.
        runner.abort();
        until(&adapters, |c| c.is_empty()).await;
        assert!(adapters.start(&UUID.to_ascii_lowercase()).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
