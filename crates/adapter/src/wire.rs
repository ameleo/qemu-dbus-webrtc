// SPDX-License-Identifier: MPL-2.0

//! The contract on the wire, shared by the adapters and the server: object paths, interfaces,
//! the VM dictionary and the errors.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::{Action, Display, State, Vm};

/// Where the adapter serves [`ADAPTER_INTERFACE`].
pub const ADAPTER_PATH: &str = "/fr/ameleo/Adapter";
pub const ADAPTER_INTERFACE: &str = "fr.ameleo.Adapter1";
/// Where the server serves [`HOST_INTERFACE`].
pub const HOST_PATH: &str = "/fr/ameleo/Host/Adapters";
pub const HOST_INTERFACE: &str = "fr.ameleo.Host.Adapters1";
/// The version of the contract.
pub const VERSION: u32 = 1;

/// The errors of the adapter's methods. Any other error is taken as [`Error::Failed`].
#[derive(zbus::DBusError, Debug)]
#[zbus(prefix = "fr.ameleo.Adapter.Error")]
pub enum Error {
    #[zbus(error)]
    ZBus(zbus::Error),
    /// No VM of this UUID.
    NotFound(String),
    /// Not possible for this VM.
    Unsupported(String),
    /// Another action on this VM is under way.
    Busy(String),
    /// The VM manager refused, or failed.
    Failed(String),
}

/// A VM on the wire: an `a{sv}` dictionary, so that keys can be added without a new version of
/// the contract. Keys a side does not know are ignored.
#[derive(
    zbus::SerializeDict, zbus::DeserializeDict, zbus::Type, Debug, Clone, Default, PartialEq,
)]
#[zbus(signature = "a{sv}")]
pub struct VmDict {
    pub uuid: Option<String>,
    pub names: Option<Vec<String>>,
    pub label: Option<String>,
    pub state: Option<String>,
    pub actions: Option<Vec<String>>,
    pub display: Option<DisplayDict>,
}

/// Where a VM's display is, on the wire.
#[derive(
    zbus::SerializeDict, zbus::DeserializeDict, zbus::Type, Debug, Clone, Default, PartialEq,
)]
#[zbus(signature = "a{sv}")]
pub struct DisplayDict {
    /// `qmp` or `bus`.
    pub kind: Option<String>,
    /// The QMP socket, for `qmp`.
    pub path: Option<String>,
    /// The D-Bus address, for `bus`.
    pub address: Option<String>,
}

impl From<&Vm> for VmDict {
    fn from(vm: &Vm) -> Self {
        VmDict {
            uuid: Some(vm.uuid.clone()),
            names: Some(vm.names.clone()),
            label: vm.label.clone(),
            state: Some(vm.state.as_str().into()),
            actions: Some(vm.actions.iter().map(|a| a.as_str().into()).collect()),
            display: vm.display.as_ref().map(|display| match display {
                Display::Qmp(path) => DisplayDict {
                    kind: Some("qmp".into()),
                    path: Some(path.to_string_lossy().into_owned()),
                    address: None,
                },
                Display::Bus(address) => DisplayDict {
                    kind: Some("bus".into()),
                    path: None,
                    address: Some(address.clone()),
                },
            }),
        }
    }
}

impl TryFrom<VmDict> for Vm {
    /// What is wrong with the dictionary.
    type Error = String;

    /// The VM a dictionary describes. A display of a kind this version does not know is none:
    /// the VM is listed, not reachable.
    fn try_from(dict: VmDict) -> Result<Self, String> {
        let uuid = dict
            .uuid
            .filter(|uuid| !uuid.is_empty())
            .ok_or("a VM without a uuid")?;
        let state = State::parse(
            &dict
                .state
                .ok_or_else(|| format!("the VM {uuid} has no state"))?,
        );
        let display = match dict.display {
            None => None,
            Some(display) => match display.kind.as_deref() {
                Some("qmp") => {
                    let path =
                        PathBuf::from(display.path.ok_or_else(|| {
                            format!("the VM {uuid}: a qmp display without a path")
                        })?);
                    if !path.is_absolute() {
                        return Err(format!(
                            "the VM {uuid}: the QMP socket {} is not an absolute path",
                            path.display()
                        ));
                    }
                    Some(Display::Qmp(path))
                }
                Some("bus") => Some(Display::Bus(display.address.ok_or_else(|| {
                    format!("the VM {uuid}: a bus display without an address")
                })?)),
                _ => None,
            },
        };
        Ok(Vm {
            names: dict.names.unwrap_or_default(),
            label: dict.label.filter(|label| !label.trim().is_empty()),
            state,
            actions: dict
                .actions
                .unwrap_or_default()
                .iter()
                .filter_map(|a| Action::parse(a))
                .collect(),
            display,
            uuid,
        })
    }
}

/// `fr.ameleo.Host.Adapters1`, as the adapter calls it.
#[zbus::proxy(
    interface = "fr.ameleo.Host.Adapters1",
    default_service = "fr.ameleo.Host",
    default_path = "/fr/ameleo/Host/Adapters"
)]
pub trait Host {
    /// Called once, after the adapter serves [`ADAPTER_INTERFACE`]. `options` is empty today.
    fn register(
        &self,
        name: &str,
        options: HashMap<String, zbus::OwnedVariant>,
    ) -> zbus::Result<()>;

    /// The highest version of the contract the server speaks.
    #[zbus(property)]
    fn version(&self) -> zbus::Result<u32>;
}

/// `fr.ameleo.Adapter1`, as the server calls it.
#[zbus::proxy(
    interface = "fr.ameleo.Adapter1",
    default_service = "fr.ameleo.Adapter",
    default_path = "/fr/ameleo/Adapter"
)]
pub trait Adapter {
    fn list_vms(&self) -> zbus::Result<Vec<VmDict>>;
    fn start(&self, uuid: &str) -> zbus::Result<()>;
    fn reset(&self, uuid: &str) -> zbus::Result<()>;
    fn power_off(&self, uuid: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    fn vm_changed(&self, vm: VmDict) -> zbus::Result<()>;

    #[zbus(signal)]
    fn vm_removed(&self, uuid: String) -> zbus::Result<()>;
}
