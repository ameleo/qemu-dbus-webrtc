// SPDX-License-Identifier: MPL-2.0

//! Where the server finds the host's VMs: the VM managers' adapters (`adapters.rs`), and the VMs
//! given by hand. Each provider lists the VMs it sees (their way in while they run, and their
//! UUID and names when it knows them without attaching), and may start one that is off; the
//! server takes the VM a client asks for by its UUID or name. A VM manager is an adapter, not a
//! change to the server.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Result, bail};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use qdw_protocol::broker::v1::VmState;
use qdw_qemu::display::{self, Attach, VmProxy};
use qdw_qemu::qmp::Qmp;
use tracing::{debug, warn};

use crate::vms::adapters::Adapters;

/// The most UUIDs read from VMs kept: past it, they are read again.
const MAX_PROBED: usize = 256;

/// How long the UUID of a VM may take to read, when a provider does not know it.
const PROBE_TIME: Duration = Duration::from_secs(3);

/// A VM a provider sees.
pub struct Candidate {
    /// How to attach to its display; `None` while it is off.
    pub attach: Option<Attach>,
    /// Its UUID, when the provider knows it without attaching.
    pub uuid: Option<String>,
    /// The names it goes by, when the provider knows them without attaching: what a person
    /// types in an address rather than the UUID.
    pub names: Vec<String>,
    /// What to show a person for it, when the provider has one: never used to find it.
    pub label: Option<String>,
    /// Off, the provider starts it when a client asks for it.
    pub startable: bool,
    pub state: VmState,
}

/// A VM, as the inventory lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// Lower case, hyphenated.
    pub uuid: String,
    pub names: Vec<String>,
    /// What to show a person for it: never used to find it.
    pub label: Option<String>,
    pub running: bool,
    /// Off, the server starts it when a client asks for it.
    pub startable: bool,
    pub state: VmState,
}

/// A VM manager.
pub trait Provider: Send + Sync {
    fn name(&self) -> &'static str;
    /// The VMs it sees now, with a display the server can attach to.
    fn candidates(&self) -> BoxFuture<'_, Result<Vec<Candidate>>>;
    /// Start the VM `uuid`, which is off.
    fn start<'a>(&'a self, uuid: &'a str) -> BoxFuture<'a, Result<()>> {
        let _ = uuid;
        async move { bail!("{} does not start VMs", self.name()) }.boxed()
    }
}

/// What the providers say of a VM.
pub enum Found<'a> {
    /// It runs: attach this way.
    Running(Attach),
    /// It is off; this provider starts it, if it can.
    Off {
        provider: &'a dyn Provider,
        startable: bool,
    },
}

/// A VM given by hand: in the configuration (`[[vm]]`) or on the command line.
#[derive(Debug, Clone)]
pub enum Source {
    /// Its QMP socket: QEMU hands the display over a peer-to-peer connection.
    Qmp(PathBuf),
    /// The D-Bus bus on which QEMU owns `org.qemu`.
    Dbus(String),
}

#[derive(Default)]
pub struct Statics(pub Vec<Source>);

impl Provider for Statics {
    fn name(&self) -> &'static str {
        "configuration"
    }

    fn candidates(&self) -> BoxFuture<'_, Result<Vec<Candidate>>> {
        async move { Ok(self.running()) }.boxed()
    }
}

impl Statics {
    fn running(&self) -> Vec<Candidate> {
        self.0
            .iter()
            .map(|source| {
                let attach = match source {
                    Source::Qmp(qmp) => Attach::P2p { qmp: qmp.clone() },
                    Source::Dbus(address) => Attach::Bus {
                        address: address.clone(),
                    },
                };
                Candidate {
                    attach: Some(attach),
                    uuid: None,
                    names: Vec::new(),
                    label: None,
                    startable: false,
                    state: VmState::Unspecified,
                }
            })
            .collect()
    }
}

/// What a VM says of itself.
#[derive(Debug, Clone)]
struct Probed {
    uuid: String,
    name: String,
}

/// The VM managers the server asks, in order.
#[derive(Default)]
pub struct Providers {
    /// The VM managers connected to the server's socket: asked first.
    pub adapters: Adapters,
    pub statics: Statics,
    /// The UUIDs and names read from the VMs on a bus, by bus address: a bus is a VM's for as
    /// long as it runs, and the next start of the VM has another.
    probed: Mutex<HashMap<String, Probed>>,
}

impl Providers {
    pub fn new(statics: Vec<Source>) -> Self {
        Self {
            adapters: Adapters::default(),
            statics: Statics(statics),
            probed: Mutex::default(),
        }
    }

    fn all(&self) -> Vec<&dyn Provider> {
        vec![&self.adapters, &self.statics]
    }

    /// The names of the providers asked.
    pub fn names(&self) -> Vec<&'static str> {
        self.all().iter().map(|p| p.name()).collect()
    }

    /// What the providers say of the VM `uuid`: `None` when none knows it.
    pub async fn find(&self, uuid: &str) -> Result<Option<Found<'_>>> {
        for provider in self.all() {
            let candidates = match provider.candidates().await {
                Ok(candidates) => candidates,
                Err(e) => {
                    warn!(provider = provider.name(), error = %format!("{e:#}"), "VMs not listed");
                    continue;
                }
            };
            for candidate in candidates {
                let found = match (&candidate.uuid, &candidate.attach) {
                    (Some(known), _) => known.eq_ignore_ascii_case(uuid),
                    (None, Some(attach)) => self
                        .probe(attach)
                        .await
                        .is_some_and(|probed| probed.uuid.eq_ignore_ascii_case(uuid)),
                    (None, None) => false,
                };
                if found {
                    debug!(provider = provider.name(), uuid, "VM found");
                    return Ok(Some(match candidate.attach {
                        Some(attach) => Found::Running(attach),
                        None => Found::Off {
                            provider,
                            startable: candidate.startable,
                        },
                    }));
                }
            }
        }
        Ok(None)
    }

    /// Every VM the providers see, with its UUID: read from the VM when the provider does not
    /// know it and the VM runs; a VM off whose UUID no provider knows is left out, as no client
    /// could ask for it. A VM two providers see is listed once, as the first one sees it.
    pub async fn inventory(&self) -> Vec<Listed> {
        let mut listed: Vec<Listed> = Vec::new();
        for provider in self.all() {
            let candidates = match provider.candidates().await {
                Ok(candidates) => candidates,
                Err(e) => {
                    warn!(provider = provider.name(), error = %format!("{e:#}"), "VMs not listed");
                    continue;
                }
            };
            for candidate in candidates {
                let probed = match (&candidate.uuid, &candidate.attach) {
                    (None, Some(attach)) => self.probe(attach).await,
                    _ => None,
                };
                let Some(uuid) = candidate
                    .uuid
                    .or_else(|| probed.as_ref().map(|p| p.uuid.clone()))
                    .and_then(|uuid| crate::vms::normalize(&uuid))
                else {
                    continue;
                };
                if listed.iter().any(|l| l.uuid == uuid) {
                    continue;
                }
                let mut names = candidate.names;
                if let Some(probed) = probed
                    && !probed.name.is_empty()
                    && !names.contains(&probed.name)
                {
                    names.push(probed.name);
                }
                listed.push(Listed {
                    uuid,
                    names,
                    label: candidate.label,
                    running: candidate.attach.is_some(),
                    startable: candidate.startable,
                    state: candidate.state,
                });
            }
        }
        listed
    }

    /// The UUID of the VM named `name`, if a provider runs one by that name; an error when
    /// several VMs go by it.
    pub async fn uuid_of(&self, name: &str) -> Result<Option<String>> {
        // A VM without a name has an empty one.
        if name.is_empty() {
            return Ok(None);
        }
        let mut found: Vec<(String, &'static str)> = Vec::new();
        for provider in self.all() {
            let candidates = match provider.candidates().await {
                Ok(candidates) => candidates,
                Err(e) => {
                    warn!(provider = provider.name(), error = %format!("{e:#}"), "VMs not listed");
                    continue;
                }
            };
            for candidate in candidates {
                let known = candidate.names.iter().any(|n| n == name);
                // A provider that does not know the names: the VM's own.
                let probed = match &candidate.attach {
                    Some(attach)
                        if (known && candidate.uuid.is_none()) || candidate.names.is_empty() =>
                    {
                        self.probe(attach).await
                    }
                    _ => None,
                };
                let uuid = match (known, candidate.uuid, probed) {
                    (true, Some(uuid), _) => uuid,
                    (true, None, Some(probed)) => probed.uuid,
                    (false, _, Some(probed)) if probed.name == name => probed.uuid,
                    _ => continue,
                };
                let uuid = uuid.to_ascii_lowercase();
                if !found.iter().any(|(u, _)| *u == uuid) {
                    found.push((uuid, provider.name()));
                }
            }
        }
        match found.len() {
            0 | 1 => Ok(found.pop().map(|(uuid, _)| uuid)),
            _ => bail!(
                "several VMs are named {name} ({}): ask for one by its UUID",
                found
                    .iter()
                    .map(|(uuid, provider)| format!("{uuid} in {provider}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// The UUID and name of the VM behind `attach`, read from the VM itself; remembered for a
    /// bus.
    async fn probe(&self, attach: &Attach) -> Option<Probed> {
        let bus = match attach {
            Attach::Bus { address } => Some(address.clone()),
            Attach::P2p { .. } => None,
        };
        if let Some(bus) = &bus
            && let Some(probed) = self.probed.lock().unwrap().get(bus)
        {
            return Some(probed.clone());
        }
        let read = async {
            let (uuid, name) = match attach {
                Attach::Bus { .. } => {
                    let connection = display::attach(attach).await?;
                    let vm = VmProxy::new(&connection).await?;
                    (vm.uuid().await?, vm.name().await?)
                }
                // Not through its display: QEMU has one peer-to-peer client at a time, and
                // attaching would take it from the session under way.
                Attach::P2p { qmp } => {
                    let qmp = qmp.clone();
                    tokio::task::spawn_blocking(move || {
                        Qmp::connect_timeout(&qmp, PROBE_TIME)?.identity()
                    })
                    .await??
                }
            };
            anyhow::Ok(Probed { uuid, name })
        };
        match tokio::time::timeout(PROBE_TIME, read).await {
            Ok(Ok(probed)) => {
                if let Some(bus) = bus {
                    let mut probed_ones = self.probed.lock().unwrap();
                    // A bus is a VM's until it stops, and its next start has another: the
                    // stale ones are dropped rather than kept for ever.
                    if probed_ones.len() >= MAX_PROBED {
                        probed_ones.clear();
                    }
                    probed_ones.insert(bus, probed.clone());
                }
                Some(probed)
            }
            Ok(Err(e)) => {
                debug!(?attach, error = %format!("{e:#}"), "VM not read");
                None
            }
            Err(_) => {
                debug!(?attach, "VM not read in time");
                None
            }
        }
    }

    /// Forget what was read of `attach`: its VM is not the one it was.
    pub fn forget(&self, attach: &Attach) {
        if let Attach::Bus { address } = attach {
            self.probed.lock().unwrap().remove(address);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;

    use super::*;

    const UUID: &str = "2f0c5e0a-6d0e-4a55-9f0e-0f6f3a1c7b11";

    /// The VMs given by their QMP socket are listed and found without touching their display:
    /// QEMU has one peer-to-peer client at a time, which another would replace.
    #[tokio::test]
    async fn a_vm_is_read_without_its_display() {
        let dir = std::env::temp_dir().join(format!("qdw-providers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("qmp.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let seen = commands.clone();
        // A fake QEMU, one client after the other; it ends with the test.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                stream.write_all(b"{\"QMP\": {}}\n").unwrap();
                for line in BufReader::new(stream.try_clone().unwrap()).lines() {
                    let command: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
                    let command = command["execute"].as_str().unwrap().to_owned();
                    let result = match command.as_str() {
                        "query-uuid" => serde_json::json!({ "UUID": UUID }),
                        "query-name" => serde_json::json!({ "name": "desk" }),
                        _ => serde_json::json!({}),
                    };
                    seen.lock().unwrap().push(command);
                    let reply = serde_json::json!({ "return": result });
                    stream.write_all(format!("{reply}\n").as_bytes()).unwrap();
                }
            }
        });

        let providers = Providers::new(vec![Source::Qmp(path)]);
        for _ in 0..2 {
            let listed = providers.inventory().await;
            assert_eq!(listed.len(), 1);
            assert_eq!((&*listed[0].uuid, listed[0].running), (UUID, true));
            assert_eq!(listed[0].names, ["desk"]);
        }
        assert!(matches!(
            providers.find(UUID).await.unwrap(),
            Some(Found::Running(Attach::P2p { .. }))
        ));
        let uuid = providers.uuid_of("desk").await.unwrap();
        assert_eq!(uuid.as_deref(), Some(UUID));
        // No name is no VM's: none is even asked.
        assert_eq!(providers.uuid_of("").await.unwrap(), None);
        let read = ["qmp_capabilities", "query-uuid", "query-name"];
        assert_eq!(*commands.lock().unwrap(), read.repeat(4));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same on a real QEMU, whose QMP socket is `QDW_TEST_QMP`, started with
    /// `-display dbus,p2p=on -name desk -uuid <UUID>`: a display attached before stays.
    #[tokio::test]
    #[ignore = "needs a QEMU of its own"]
    async fn a_real_vm_keeps_its_display() {
        let qmp = PathBuf::from(std::env::var("QDW_TEST_QMP").unwrap());
        let display = display::attach(&Attach::P2p { qmp: qmp.clone() })
            .await
            .unwrap();
        let providers = Providers::new(vec![Source::Qmp(qmp)]);
        for _ in 0..3 {
            let listed = providers.inventory().await;
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].uuid, UUID);
            assert_eq!(listed[0].names, ["desk"]);
        }
        // Not a cached property: a call that QEMU has to answer.
        let peer = Some("org.freedesktop.DBus.Peer");
        let ping = display.call_method(None::<&str>, "/org/qemu/Display1/VM", peer, "Ping", &());
        tokio::time::timeout(PROBE_TIME, ping)
            .await
            .expect("the display was replaced")
            .unwrap();
    }
}
