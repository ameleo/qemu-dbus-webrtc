# VM adapters

Status: **proposal**, not implemented.

This document defines how a VM manager (libvirt, Proxmox VE, an in-house orchestrator, …)
plugs into qemu-dbus-webrtc. The goal is a server that runs on its own and lets any
virtualization stack hook in through one small contract, without changes to the server.

## Today

The server finds VMs through the `Provider` trait (`server/src/vms/providers.rs`), with three
built-in implementations: libvirt (through libvirt-dbus), Proxmox VE (QMP sockets in
`/var/run/qemu-server`) and static VMs (`[[vm]]` in the configuration). Adding a VM manager
means patching the server, in Rust.

## Overview

```
 VM manager                                  qemu-dbus-webrtc
┌──────────────┐  D-Bus peer to peer        ┌──────────────────┐   WebRTC
│ adapter      │◄──────────────────────────►│ server           │◄────────► clients
│ (any lang.)  │  Unix socket               │                  │
└──────┬───────┘                            └────────┬─────────┘
       │ hypervisor API                              │ QMP / VM bus
       ▼                                             ▼
   libvirt, PVE, …                                 QEMU
```

- The **adapter** is a long-lived process written by the integrator. It knows the VM
  manager: it lists the VMs, reports their state, starts them, and says where their display
  is. It never touches the display itself.
- The **server** accepts adapters, attaches to the display of a running VM (QMP `getfd` +
  `add_client` with protocol `@dbus-display`, or the VM's D-Bus bus), checks the VM's
  identity, and serves it over WebRTC, as it does today.

## Requirement on the VM

QEMU must run with the D-Bus display: `-display dbus,p2p=on` when the server attaches through
QMP, or libvirt's `<graphics type='dbus'/>`. Configuring it is the VM manager's job; no
adapter can do it after the fact. Guest-side requirements are in [guests.md](../guests.md).

## Transport

- D-Bus peer to peer (no bus daemon) over a Unix stream socket the server listens on:
  `/run/qemu-dbus-webrtc/adapters.socket` by default.
- Authentication: D-Bus `EXTERNAL` (the peer's Unix credentials). The socket is mode 0660,
  group `qemu-dbus-webrtc-adapters`; the server also checks the peer's UID against an
  optional allowlist in its configuration.
- The adapter connects; the connection stays open for the adapter's lifetime. Both sides
  export an object on the same connection.
- Several adapters may be connected at once. If the server restarts, the adapter reconnects
  (the Rust crate does it; see [Rust crate](#rust-crate)).

An adapter is trusted: it decides which QMP socket or bus the server opens. The socket
permissions above are the trust boundary.

## Interfaces

Names use the project's existing `fr.ameleo` namespace. Every structured value is an
`a{sv}` dictionary so that keys can be added without a new interface version; both sides
ignore keys they do not know.

### `fr.ameleo.Host.Adapters1` — exported by the server at `/fr/ameleo/Host/Adapters`

| Member | Signature | Meaning |
|---|---|---|
| `Register(name, options)` | `s a{sv}` → `` | Called once by the adapter after it exported its object. `name` is a short identifier (`libvirt`, `proxmox`, `acme-orchestrator`) used in logs and metrics. `options` is reserved, empty today. |
| `Version` | property `u` | Highest contract version the server speaks: `1`. |

After `Register` returns, the server calls `ListVms` and then follows `VmChanged` /
`VmRemoved`.

### `fr.ameleo.Adapter1` — exported by the adapter at `/fr/ameleo/Adapter`

| Member | Signature | Meaning |
|---|---|---|
| `ListVms()` | → `aa{sv}` | Every VM the adapter manages, as [VM dictionaries](#vm-dictionary). |
| `Start(uuid)` | `s` → `` | Start a VM that is off. Returns once the VM runs **and** its display is reachable, or fails. |
| `Reset(uuid)` | `s` → `` | Optional. Hard reset. |
| `PowerOff(uuid)` | `s` → `` | Optional. Hard power off. |
| `VmChanged(vm)` | signal `a{sv}` | A VM appeared or one of its fields changed. Carries the full dictionary. |
| `VmRemoved(uuid)` | signal `s` | The VM no longer exists for this adapter. |

The server calls only the methods whose action the VM lists in `actions`. The others may
be left unimplemented (the D-Bus library then answers `UnknownMethod`).

The server waits up to 180 s for `Start`; an adapter whose start may take longer should
reply when the VM is running and report the display through `VmChanged` as soon as it is
there.

### VM dictionary

| Key | Type | Required | Meaning |
|---|---|---|---|
| `uuid` | `s` | yes | SMBIOS UUID, as QEMU's `-uuid`; any case, hyphenated. The server compares it with the `UUID` property of `org.qemu.Display1.VM` before it serves the display. |
| `names` | `as` | no | Names a person may type instead of the UUID (`win11-alice`, `101`). |
| `state` | `s` | yes | `running`, `off`, `paused`, `starting`, `stopping`. Unknown values are treated as `off`. |
| `actions` | `as` | no | Among `start`, `reset`, `poweroff`. Absent means none. |
| `display` | `a{sv}` | when running | Where the display is: see below. |

### Display access

Exactly one of:

| `kind` | Other keys | The server… |
|---|---|---|
| `qmp` | `path` (`s`, absolute) | connects to the QMP socket, creates a socket pair, passes one end with `getfd`, then `add_client` `{"protocol": "@dbus-display"}`. QEMU must run `-display dbus,p2p=on`. |
| `bus` | `address` (`s`, D-Bus address) | connects to that bus, where QEMU owns `org.qemu` (libvirt's per-VM bus). |

The adapter hands over a location, never a file descriptor: no fd passing is needed on its
side, which keeps it implementable with any D-Bus binding.

## Errors

Methods fail with these D-Bus error names; the message is free text, logged by the server
and shown to administrators, never to viewers.

| Error | When |
|---|---|
| `fr.ameleo.Adapter.Error.NotFound` | Unknown UUID. |
| `fr.ameleo.Adapter.Error.Unsupported` | The action is not possible for this VM. |
| `fr.ameleo.Adapter.Error.Busy` | Another action on this VM is in progress. |
| `fr.ameleo.Adapter.Error.Failed` | The VM manager refused or failed. |

Any other error is treated as `Failed`. If the adapter disconnects, its VMs disappear from
the inventory; sessions already attached keep running, since the display connection does not
go through the adapter.

If two adapters announce the same UUID, the first one keeps it; the server logs a warning
naming both.

## Rust crate

`qdw-adapter` (MPL-2.0) hides D-Bus, reconnection and registration:

```rust
use qdw_adapter::{Action, Adapter, Display, Error, Events, State, Vm};

pub trait Adapter: Send + Sync + 'static {
    /// Short identifier, sent with `Register`.
    fn name(&self) -> &str;
    /// Every VM this adapter manages.
    async fn list(&self) -> Result<Vec<Vm>, Error>;
    /// Start an off VM; return once it runs and its display is reachable.
    async fn start(&self, uuid: &str) -> Result<(), Error>;
    async fn reset(&self, uuid: &str) -> Result<(), Error> {
        Err(Error::Unsupported)
    }
    async fn power_off(&self, uuid: &str) -> Result<(), Error> {
        Err(Error::Unsupported)
    }
    /// Optional: push changes as they happen. Without it the crate polls `list`.
    async fn watch(&self, events: Events) {
        let _ = events;
    }
}

pub struct Vm {
    pub uuid: String,
    pub names: Vec<String>,
    pub state: State,
    pub actions: Vec<Action>,
    pub display: Option<Display>,
}

pub enum Display {
    Qmp(std::path::PathBuf),
    Bus(String),
}

// `Events::changed(Vm)` and `Events::removed(uuid)` emit the signals.

/// Connect to the server (default socket or `QDW_ADAPTER_SOCKET`), register, serve,
/// reconnect when the server restarts.
pub async fn run(adapter: impl Adapter) -> anyhow::Result<()>;
```

Without `watch`, the crate calls `list` every 5 s and emits the differences.

## Other languages

Any D-Bus library that can open a peer-to-peer connection is enough: export one object with
up to four methods, emit two signals, call `Register`. The Go sketch below uses
`github.com/godbus/dbus/v5` (UNTESTED, illustrative):

```go
conn, err := dbus.Dial("unix:path=/run/qemu-dbus-webrtc/adapters.socket")
if err != nil { log.Fatal(err) }
if err := conn.Auth(nil); err != nil { log.Fatal(err) } // peer to peer: no Hello

a := &adapter{pve: client}
conn.Export(a, "/fr/ameleo/Adapter", "fr.ameleo.Adapter1")

host := conn.Object("", "/fr/ameleo/Host/Adapters")
if c := host.Call("fr.ameleo.Host.Adapters1.Register", 0, "acme", map[string]dbus.Variant{}); c.Err != nil {
    log.Fatal(c.Err)
}

// ListVms → aa{sv}
func (a *adapter) ListVms() ([]map[string]dbus.Variant, *dbus.Error) { … }
func (a *adapter) Start(uuid string) *dbus.Error { … }

// On a state change:
conn.Emit("/fr/ameleo/Adapter", "fr.ameleo.Adapter1.VmChanged", vm)
```

## Reference adapters

The built-in providers become adapters built on `qdw-adapter`, shipped as separate
binaries and systemd units. They are the reference implementations and the test bed of the
contract.

| Adapter | Lists and follows VMs through | Starts through | Display |
|---|---|---|---|
| `qdw-adapter-libvirt` | libvirt-dbus (domain list, lifecycle signals) | `Domain.Create` | `bus`: the domain's D-Bus display address |
| `qdw-adapter-proxmox` | Proxmox VE REST API (`/nodes/{node}/qemu`) | `POST …/status/start` | `qmp`: `/var/run/qemu-server/<vmid>.qmp` |

Static VMs (`[[vm]]`) stay in the server's configuration: they need no VM manager, so
no adapter.

## Not chosen

- **Run a command per action, JSON on stdout.** Simplest to write, but no change events, no
  persistent session with the hypervisor (each call logs in again), and a long start holds a
  process per request.
- **Varlink.** Also daemon-less, but passing file descriptors is not part of the standard, and
  D-Bus peer to peer gives the same benefit with bindings in every language.
- **Adapters inside the server process (plugins).** Ties integrators to Rust and to the
  server's release cycle.

## Later: a privileged helper

The server could one day hand display attachment to a separate local helper, so that the
network-facing process needs no access to QMP sockets or VM buses. Adapters only give a
location, never a connection, so such a helper would change nothing on their side: it would
read the same `display` dictionary. Not planned today; the server already runs under its own
account in a dedicated SELinux domain.

## Open questions

- Whether `ListVms` should carry per-VM data for the inventory beyond names (owner, tags) or
  leave that to the broker.
- Migration path: keep the built-in providers for one release next to the adapters, or switch
  at once.
