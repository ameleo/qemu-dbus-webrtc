# VM adapters

This document defines how a VM manager (libvirt, Proxmox VE, OpenStack, an orchestrator of
your own…) plugs into qemu-dbus-webrtc. The server runs on its own; any virtualization stack
hooks in through one small contract, without a change to the server.

Implemented: the server's side (`server/src/vms/adapters.rs`), the Rust crate
([crates/adapter](../../crates/adapter)) and libvirt's adapter
([adapters/libvirt](../../adapters/libvirt)), the reference implementation. Besides adapters,
the server only knows the VMs given by hand (`[[vm]]` in its configuration).

## Overview

```
 VM manager                                  qemu-dbus-webrtc
┌──────────────┐  D-Bus peer to peer        ┌──────────────────┐   WebRTC
│ adapter      │◄──────────────────────────►│ server           │◄────────► clients
│ (any lang.)  │  Unix socket               │                  │
└──────┬───────┘                            └────────┬─────────┘
       │ hypervisor API                              │ QMP / VM bus
       ▼                                             ▼
   libvirt, …                                      QEMU
```

- The **adapter** is a long-lived process written by the integrator. It knows the VM
  manager: it lists the VMs, reports their state, starts them, and says where their display
  is. It never touches the display itself.
- The **server** accepts adapters, attaches to the display of a running VM (QMP `getfd` +
  `add_client` with protocol `@dbus-display`, or the VM's D-Bus bus), checks the VM's
  identity, and serves it over WebRTC.

## Requirement on the VM

QEMU must run with the D-Bus display: `-display dbus,p2p=on` when the server attaches through
QMP, or libvirt's `<graphics type='dbus'/>`. Configuring it is the VM manager's job; no
adapter can do it after the fact. Guest-side requirements are in [guests.md](../guests.md).

## Transport

- D-Bus peer to peer (no bus daemon) over a Unix stream socket the server listens on:
  `/run/qemu-dbus-webrtc/adapters.socket` by default.
- Who may connect: the socket's directory decides. The packaged one, `/run/qemu-dbus-webrtc`,
  is set-group-ID (mode 2750) of the group `qemu-dbus-webrtc-adapters`, so the socket (0660)
  belongs to that group: its members may connect, nobody else. D-Bus authentication is
  `EXTERNAL` (the peer's Unix credentials); the server logs the peer's UID and PID with each
  adapter error.
- The adapter connects; the connection stays open for the adapter's lifetime. Both sides
  export an object on the same connection.
- Several adapters may be connected at once. If the server restarts, the adapter reconnects
  (the Rust crate does it; see [Rust crate](#rust-crate)).

An adapter is trusted: it decides which QMP socket or bus the server opens. The socket
permissions above are the trust boundary. Under SELinux, a confined adapter also needs the
policy module's `qemu_dbus_webrtc_stream_connect` interface.

Peer-to-peer D-Bus has no bus names, but messages may still carry a destination: the Rust
side sends `fr.ameleo.Host` to the server and `fr.ameleo.Adapter` to the adapter (zbus
requires one). The receiver ignores it; an adapter may send any destination, or none.

## Interfaces

Names use the project's existing `fr.ameleo` namespace. Every structured value is an
`a{sv}` dictionary so that keys can be added without a new interface version; both sides
ignore keys they do not know.

### `fr.ameleo.Host.Adapters1` — exported by the server at `/fr/ameleo/Host/Adapters`

| Member | Signature | Meaning |
|---|---|---|
| `Register(name, options)` | `s a{sv}` → `` | Called once by the adapter after it exported its object, within 10 s of connecting. `name` is a short identifier (`libvirt`, `acme-orchestrator`), 1 to 64 characters without control ones, used in logs. `options` is reserved, empty today. A second call fails. |
| `Version` | property `u` | Highest contract version the server speaks: `1`. |

After `Register` returns, the server subscribes to `VmChanged` / `VmRemoved`, then calls
`ListVms` (10 s at most), so that no change falls between the two.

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

The server waits up to 180 s for `Start`, then 15 s for the display to show in the VM's
dictionary (a `VmChanged`); `Reset` up to 30 s. An adapter whose start may take longer replies
when the VM runs and reports the display through `VmChanged` as soon as it is there.

The server attaches to a VM whose state is `running` or `paused` and that has a `display`; it
offers to start one whose state is `off` and whose `actions` list `start`.

### VM dictionary

| Key | Type | Required | Meaning |
|---|---|---|---|
| `uuid` | `s` | yes | SMBIOS UUID, as QEMU's `-uuid`; any case, hyphenated. The server compares it with the `UUID` property of `org.qemu.Display1.VM` before it serves the display. A VM whose `uuid` is not a UUID is left out, with a warning. |
| `names` | `as` | no | Names a person may type instead of the UUID (`win11-alice`, `101`). |
| `label` | `s` | no | What to show a person for the VM (`Alice's desk`). Shown only, never used to find the VM: it need not be unique. Blank means none. |
| `state` | `s` | yes | `running`, `off`, `paused`, `starting`, `stopping`. Unknown values are treated as `off`. |
| `actions` | `as` | no | Among `start`, `reset`, `poweroff`. Absent means none. |
| `display` | `a{sv}` | when running | Where the display is: see below. |

### Display access

Exactly one of:

| `kind` | Other keys | The server… |
|---|---|---|
| `qmp` | `path` (`s`, absolute; a relative one leaves the VM out) | connects to the QMP socket, creates a socket pair, passes one end with `getfd`, then `add_client` `{"protocol": "@dbus-display"}`. QEMU must run `-display dbus,p2p=on`. |
| `bus` | `address` (`s`, D-Bus address) | connects to that bus, where QEMU owns `org.qemu` (libvirt's per-VM bus). |

A `display` of another `kind` is ignored: the VM is listed, not reachable. The adapter hands
over a location, never a file descriptor: no fd passing is needed on its side, which keeps it
implementable with any D-Bus binding.

## Errors

Methods fail with these D-Bus error names; the message is free text, logged by the server
and shown to administrators, never to viewers.

| Error | When |
|---|---|
| `fr.ameleo.Adapter.Error.NotFound` | Unknown UUID. |
| `fr.ameleo.Adapter.Error.Unsupported` | The action is not possible for this VM. |
| `fr.ameleo.Adapter.Error.Busy` | Another action on this VM is in progress. |
| `fr.ameleo.Adapter.Error.Failed` | The VM manager refused or failed. |

Any other error is treated as `Failed`. A failure of `ListVms` closes the connection: the
adapter connects again later. If the adapter disconnects, its VMs disappear from
the inventory; sessions already attached keep running, since the display connection does not
go through the adapter.

If two adapters announce the same UUID, the first to announce it keeps it; the server logs a
warning naming both. When that adapter removes the VM or disconnects, the VM passes to the
earliest registered adapter that still announces it.

The server applies an adapter's signals in the order it sent them, including those that
arrive while its `ListVms` call is pending: they are applied after the list.

## Rust crate

`qdw-adapter` (MPL-2.0) hides D-Bus, reconnection and registration:

```rust
pub trait Adapter: Send + Sync + 'static {
    /// Short identifier, sent with `Register`.
    fn name(&self) -> &str;
    /// Every VM this adapter manages.
    fn list(&self) -> impl Future<Output = Result<Vec<Vm>, Error>> + Send;
    /// Start an off VM; return once it runs and its display is reachable.
    fn start(&self, uuid: &str) -> impl Future<Output = Result<(), Error>> + Send;
    /// Default: `Error::Unsupported`.
    fn reset(&self, uuid: &str) -> impl Future<Output = Result<(), Error>> + Send;
    /// Default: `Error::Unsupported`.
    fn power_off(&self, uuid: &str) -> impl Future<Output = Result<(), Error>> + Send;
    /// Push changes as they happen, through `events`. Default: returns at once.
    fn watch(&self, events: Events) -> impl Future<Output = ()> + Send;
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

// `Events::changed(&Vm)` and `Events::removed(uuid)` emit the signals; changes while the
// server is away are dropped, as it lists the VMs anew when it comes back.

/// Connect to the server (`QDW_ADAPTER_SOCKET`, or the default socket), register, serve;
/// connect again when the server goes away, waiting 1 s, then up to 30 s while it keeps
/// closing at once. Never returns.
pub async fn run<A: Adapter>(adapter: A) -> Infallible;
```

The `async fn` form implements these methods. When `watch` returns, the crate calls `list`
every 5 s and emits the differences.

The crate is tested against a server of its own over a real socket (registration, listing,
start, signal, named errors, reconnection), and the server against the crate (an adapter's VM
off, started, attachable, gone with its adapter).

## Other languages

Any D-Bus library that can open a peer-to-peer connection is enough: export one object with
up to four methods, emit two signals, call `Register`. The Go sketch below uses
`github.com/godbus/dbus/v5` (UNTESTED, illustrative):

```go
conn, err := dbus.Dial("unix:path=/run/qemu-dbus-webrtc/adapters.socket")
if err != nil { log.Fatal(err) }
if err := conn.Auth(nil); err != nil { log.Fatal(err) } // peer to peer: no Hello

a := &adapter{manager: client}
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

## Writing an adapter

An adapter for another VM manager (Proxmox VE through its REST API, OpenStack, an orchestrator
of your own) follows libvirt's:

- list the VMs whose QEMU runs with the D-Bus display, with the SMBIOS UUID QEMU was given;
- give a running VM's display: its QMP socket (`qmp`), or the bus its manager runs for it
  (`bus`);
- start a VM, and reset it if the manager can, through the manager's own API rather than by
  running its command-line tools;
- tell of changes as the manager reports them (`VmChanged`, `VmRemoved`), or let the crate poll;
- run as an account of its own, a member of `qemu-dbus-webrtc-adapters`, with no more rights on
  the manager than these calls need.

Static VMs (`[[vm]]`) stay in the server's configuration: they need no VM manager, so no
adapter.

## libvirt's adapter

`qdw-adapter-libvirt` (package `qemu-dbus-webrtc-adapter-libvirt`), the reference
implementation:

| | |
|---|---|
| VMs | The domains with `<graphics type='dbus'>`, through libvirt-dbus |
| Names | The domain's name |
| Label | The domain's `<title>`, when it has one: OpenNebula names a domain `one-<ID>` and puts the VM's name there |
| State | `GetState`: running and blocked are `running`; paused and suspended by the guest, `paused`; being shut down, `stopping`; the rest, `off` |
| Display | `bus`: the address in the running domain's live definition (a `p2p='yes'` display has none) |
| Actions | `start` (`Domain.Create`) for a domain that is off, unless `--no-start`; `reset` (`Domain.Reset`) and `poweroff` (`Domain.Destroy`) for one that runs |
| Changes | libvirt's `DomainEvent` signal, and a full listing every 60 s |
| Account | `qdw-adapter-libvirt`, not in the group `libvirt`; a D-Bus policy allows its libvirt-dbus calls only |
| SELinux | `qdw_adapter_libvirt_t`: libvirt-dbus and the server's socket. Without a domain of its own, a service of `/usr/bin` runs as `unconfined_service_t`, which may not send libvirt-dbus a message |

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

## Open question

- Whether `ListVms` should carry per-VM data for the inventory beyond names (owner, tags), or
  leave that to the broker.
