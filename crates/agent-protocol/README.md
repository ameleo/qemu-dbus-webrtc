# qdw-agent-protocol

This crate defines the D-Bus contract between a host that serves a QEMU `-display dbus` virtual
machine and the agent running in its guest. The two talk over one virtio-serial port, with a
peer-to-peer D-Bus session on it and one versioned interface per feature. The crate provides the
interfaces as [zbus](https://crates.io/crates/zbus) proxies, documented method by method: the
host uses them to call the agent, and the agent uses them to call the host back.

Known agents, both under the GPL version 3:
[qdw-agent-win](https://github.com/ameleo/qdw-agent-win) for Windows
guests, and [qdw-agent-linux](https://github.com/ameleo/qdw-agent-linux)
for Linux guests.

## QEMU setup

```
-device virtio-serial-pci,id=virtserial1
-chardev dbus,id=agent0,name=fr.ameleo.agent.0
-device virtserialport,name=fr.ameleo.agent.0,chardev=agent0,bus=virtserial1.0,nr=1
```

QEMU exposes the port as `org.qemu.Display1.Chardev`. The host opens it and speaks D-Bus over the
stream.

## Sessions

The host is the D-Bus client and authenticates with `AUTH ANONYMOUS`; the agent is the server. Every
new handshake on the stream starts a new session, and the agent then drops its clipboard ownership
and transfers in progress. An agent should follow the D-Bus framing on the stream
rather than rely on the port to report that the host went away.

The agent exports these interfaces at `/fr/ameleo/Agent`:

| Interface | Content |
|---|---|
| `fr.ameleo.Agent1` | `Version`, `Channels` and `SessionLocked` properties; `Reset()`, called when the client goes away, which also locks the session |
| `fr.ameleo.Agent.Clipboard1` | `Grab(serial, mimes)`, `Release()`, `Request(mimes)`, `MaxSize`; signals `Grabbed` and `Released` |
| `fr.ameleo.Agent.FileClipboard1` | `LockClipData(id)`, `UnlockClipData(id)`, `FileContents(lindex, flags, position, requested, clip_data_id, has_clip_data_id)` |
| `fr.ameleo.Agent.Consent1` | `Ask(id, kind, who)`, `End(id)`: the signed-in user's consent before someone else views or controls the session; see [Consent](#consent) |

The host exports these interfaces at `/fr/ameleo/Host`:

* `fr.ameleo.Host.Clipboard1.Request(serial, mimes)`, which the agent calls when a guest app
  pastes data copied on the host side.
* `fr.ameleo.Host.FileClipboard1`, with the same methods as the agent's, which the agent calls
  when a guest app pastes files copied on the host side.

Conventions: text is UTF-8 with `\n` line endings on the wire. Interfaces are versioned by name: an
incompatible change creates a new interface, and an existing signature never changes.

## File clipboard (MS-RDPECLIP)

Files go through the clipboard in the RDP format, so a host that bridges an RDP client can relay
the PDUs without translating them.

* The clipboard type is `FileGroupDescriptorW`. Its data is a CLIPRDR_FILELIST: a `cItems: u32`
  in little endian, followed by FILEDESCRIPTORW structures of 592 bytes each. Names are relative
  and `\` separated, and each directory comes before its content.
* `LockClipData` and `UnlockClipData` correspond to the Lock and Unlock Clipboard Data PDUs.
  `FileContents` corresponds to the File Contents Request: `flags` 1 (SIZE) returns the size as
  8 bytes in little endian, and `flags` 2 (RANGE) returns a range of bytes. A lock may arrive
  before the file list is requested.
* The agent may have several `FileContents` calls pending at once. The host matches each one to
  a stream id of its client, and may answer with fewer bytes than requested: the agent then asks
  for the rest, and an empty answer marks the end of the file.
* On the host side, never wait for the client inside the loop that relays input and encodes
  frames: the pointer and the screen would freeze for as long as a file chunk takes.

## Consent

Before someone else views the session (`VIEW`) or takes control of it (`CONTROL`), the host asks
the user signed in to the guest, through the agent, on their own desktop: the host never decides
for them. The agent answers once with `fr.ameleo.Host.Consent1.Answered(id, granted)`: no at
once when nobody is signed in or the session is locked, or while another request is shown; no
after 30 seconds without an answer. The request says it comes from remote access, and its
default is no: a key typed before it appeared does not answer it. The host asks `CONTROL` only
for a person who has `VIEW`.
While a consent lasts, the agent shows who views or controls the session, and a way to stop it,
which calls `fr.ameleo.Host.Consent1.Stopped(id)`. A consent ends with the session's lock, its
user's sign-out or a switch to another user: the agent calls `Stopped` for each. The host calls
`End(id)` when it is over on its side, or to withdraw an unanswered request.

## Usage

```toml
[dependencies]
qdw-agent-protocol = { git = "https://github.com/ameleo/qemu-dbus-webrtc", tag = "v0.9.0" }
```

The crate lives in the [qemu-dbus-webrtc](https://github.com/ameleo/qemu-dbus-webrtc) repository
and takes the server's version and tags: Cargo finds it by its name in the repository. Up to
0.8.0 it had a repository of its own, `qdw-agent-protocol`, whose tags still build.

It uses zbus 6. The default `tokio` feature runs zbus on Tokio; the `default-rt` feature runs it on
zbus's own runtime (zruntime), for a program without Tokio. The proxies are async only: zbus 6
generates no blocking ones. A peer on zbus 5 and version 0.1 of this crate speaks the same D-Bus
interfaces on the wire.

## License

Licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT License](LICENSE-MIT), at your option, so that any host or agent can implement the
interfaces.
