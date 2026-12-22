# qemu-dbus-webrtc

Agentless remote desktop and VM console access for QEMU, streamed over WebRTC directly from the
hypervisor host: for virtual desktops (Cloud PCs) as much as for administration. It attaches to
each VM through QEMU's `-display dbus` interface, and streams the display, keyboard, mouse and
audio to a web browser or a native client.

- **Agentless by design.** The desktop works with nothing installed in the guest: the display,
  input, audio, USB devices, cameras and printers all go through QEMU's virtual hardware. A
  guest agent is optional, for what needs the guest OS's cooperation: clipboard, file copy,
  session lock, shadowing.
- **No network needed in the guest.** The guest needs no network path to its user, nor any
  network at all: the server reaches the VM's display through QEMU, on the host. A VM in an
  isolated or micro-segmented network, or without one, is still used remotely.
- **No directory needed.** Remote access does not depend on Active Directory or any other
  directory: users sign in to the connection broker, and the guest is not reached over the
  network. Each guest joins Active Directory, Microsoft Entra ID, or neither, as its owner
  chooses. Hosting several organizations needs no domain of the provider's, and nothing to
  federate: see [Identity and directories](#identity-and-directories).
- **Native peripheral redirection.** Security keys (FIDO2) and smart cards, webcams and the
  client's network printers reach the guest as standard USB devices (USB redirection, a UVC
  webcam, an IPP-over-USB printer), handled by the guest's own drivers.
- **The whole life of the VM.** The console shows the VM from power-on: the UEFI firmware, the
  boot menu, an OS installation, updates at boot, recovery mode.
- **Privilege separation by design.** The streaming server runs without the VM manager's
  privileges: a separately confined adapter exposes only the operations it needs, listing and
  starting the VMs. The server runs as an unprivileged, sandboxed, SELinux-confined service, and
  behind a connection broker, leaves the host with no inbound port. The agent is optional: a guest
  without it runs none of the project's code.

> **Status: early development, not yet recommended for production.** It runs day to day on the
> author's hosts. Direct access, where the host serves its own page and accounts, is meant for
> trials and live testing; the recommended deployment puts a connection broker in front of the
> hosts: see [Security](#security).

| Windows 11 | Fedora 44, KDE Plasma |
|---|---|
| [![A Windows 11 VM in Chrome (video)](https://i.ytimg.com/vi/KdQXhpSnNgw/mqdefault.jpg)](https://youtu.be/KdQXhpSnNgw) | [![A Fedora 44 VM with KDE Plasma in Chrome (video)](https://i.ytimg.com/vi/ol17aShZBco/mqdefault.jpg)](https://youtu.be/ol17aShZBco) |
| *A Windows desktop in Chrome, recorded at 60 fps (YouTube).* | *A Linux desktop in Chrome, recorded at 60 fps (YouTube).* |

## Why

This is a personal project.

I wanted a console that shows the whole life of a virtual machine, from power-on: the firmware,
the boot menu, the "Working on updates" screens. Remote desktops only connect once the guest OS
runs, so they cannot tell whether a VM is stuck or installing an update.

Remote desktop protocols also need the guest on the network, reachable from its users or from a
gateway, and running their server. Taking the display from QEMU on the host removes both: the
VMs' network can stay closed to users, which matters for segmented, sovereign or otherwise
locked-down infrastructures, and the guest needs no software of ours to be usable.

Recent changes in VMware's licensing pushed many users towards Proxmox VE, libvirt or plain
QEMU. They find everything there but a console suited to long-distance use. VNC's traditional
encodings, the ones QEMU's VNC server offers, send the screen as compressed rectangles of
pixels without a video codec, which takes a lot of bandwidth for video and moving windows.
SPICE needs a client to install, and Red Hat Enterprise Linux has dropped it.

I write it with the help of AI coding assistants; commits say so with an `Assisted-by` trailer.
I decide what goes in, test every change on real hardware, and answer for it. Feedback, reviews
and contributions are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md).

## Architecture at a glance

```mermaid
flowchart LR
    subgraph user["User's device"]
        client["Browser or native client"]
        devices["Security keys, smart cards,<br/>webcams, printers"]
    end
    broker["Connection broker<br/>sign-in, access"]
    subgraph host["Hypervisor host"]
        server["qemu-dbus-webrtc<br/>unprivileged, SELinux-confined"]
        gpu["GPU, VA-API"]
        adapter["VM manager adapter"]
        manager["VM manager<br/>libvirt, ..."]
        subgraph vm["VM"]
            qemu["QEMU virtual hardware<br/>display, input, audio, USB"]
            guest["Guest OS<br/>no agent required"]
        end
    end
    net["VM network<br/>closed to users"]
    devices --- client
    client <-- "signaling" --> broker
    broker <-- "mutual TLS, opened by the host" --> server
    client <== "WebRTC via ICE, direct or TURN relay:<br/>video, audio, input, devices" ==> server
    server -- "VA-API encoding,<br/>zero-copy DMA-BUF with GL" --> gpu
    server <-- "D-Bus display, usb-redir" --> qemu
    server -- "list, start" --> adapter
    adapter --> manager
    qemu --- guest
    guest -. "its own network, if any" .- net
```

The video leaves the host, encoded from the VM's display; the guest is never reached over the
network. The broker carries the signaling only: the media go directly between the client and the
host, or through a TURN relay. Details in [ARCHITECTURE.md](ARCHITECTURE.md).

## Use cases

- **Virtual desktops (Cloud PCs):** users reach their own VM from a browser or the native client,
  with their security keys, smart cards, webcams and printers, several monitors and sound.
- **Administration console:** the VM from power-on, for an OS installation, a stuck update or a
  recovery, without any guest software.
- **Closed networks:** VMs on segmented or isolated networks, used remotely without opening
  those networks to their users.

## Features

| Feature | What it does | Guest agent |
|---|---|---|
| Video | Hardware encoding with VA-API (AV1, HEVC, VP9); 4:4:4 in HEVC and VP9, 10 bits in AV1 and HEVC; CPU fallback in VP9 | Not needed |
| Frame rate | 60 fps by default, up to 240 (`[video] framerate`); the guest is asked for that refresh rate | Not needed |
| Network | Congestion control; clients behind NATs and firewalls (ICE, STUN, TURN); up to the codec's highest bitrate on the host's own network | Not needed |
| Monitors | Up to four, following the client's layout; the resolution follows the client window | Not needed |
| Keyboard and mouse | Keyboard by scancode, so the guest applies its own layout; pointer across all monitors with the optional QEMU patch ([packaging/qemu](packaging/qemu)) | Not needed |
| Audio | Sound and microphone (Opus) | Not needed |
| Security keys, smart cards | USB redirection (FIDO2, smart card, OTP), with the guest's own drivers (native client) | Not needed |
| Cameras | The client's cameras as USB webcams (UVC 1.5), with their controls | Not needed |
| Printers and scanners | The client's network printers and their scanners as IPP-over-USB devices, installed by the guest's driverless support (native client) | Not needed |
| Boot to shutdown | The VM from power-on: UEFI firmware, boot menu, OS installation, updates at boot, recovery | Not needed |
| Reset | Reset of a guest that no longer answers | Not needed |
| Monitoring | Metrics for Prometheus (OpenMetrics) | Not needed |
| Clipboard | Text and images, both ways | Required |
| Files | Copy and paste of files, both ways (native client) | Required |
| Session lock | The guest session locks when the user leaves | Required |
| Shadowing | Watch or take control of a session, with the signed-in user's consent | Required |

The guest agent is optional, for Linux and Windows:
[qdw-agent](https://github.com/ameleo/qdw-agent).

Clients: the web page the server serves (Chrome, Firefox, Edge), and a native client based on
libwebrtc, [qdw-client](https://github.com/ameleo/qdw-client), in development (Windows first).
The client protocol is defined in Protocol Buffers
([qdw.proto](crates/protocol/proto/qdw.proto)), so other clients can be built from it.

Details in [docs/features.md](docs/features.md).

## Identity and directories

The access path and the guest's own sign-in are separate:

| | Who handles it | Directory |
|---|---|---|
| Signing in to the service | The connection broker (or, in direct access, the host's accounts) | The broker's identity provider |
| Reaching the VM | The host, through QEMU; the guest is not reached over the network | None |
| Signing in to the guest | The guest OS, as on a physical PC | Whatever the guest joined: Active Directory, Microsoft Entra ID, or local accounts |

As a result:

- **The guest's directory is its owner's choice.** A VM joins an on-premises Active Directory,
  Microsoft Entra ID, or no directory at all, and the remote access works the same. The guest
  reaches its directory over its own network, if it joins one.
- **Hosting several organizations needs nothing shared.** Each organization's VMs join that
  organization's own directory. The provider runs no domain for its customers, its hosts belong
  to none of their directories, and there is no trust or federation to set up between them.

## Tested with

| Area | Tested | Not tested yet (reports welcome) |
|---|---|---|
| Host GPU encoding | Intel Arc A380 (VA-API) | Intel integrated GPUs, AMD GPUs |
| CPU encoding | VP9 with libvpx | |
| VM manager | libvirt (its adapter), plain QEMU (static list) | Other VM managers, through an adapter of their own |
| QEMU | 11.2, 11.1 | Older versions, Enterprise Linux 10's 10.1 included |
| Host OS | Enterprise Linux 10 | Other distributions |
| Guest | Windows 11, Fedora 44 (GNOME, KDE Plasma) | Other guests |
| Browser | Chrome, Firefox, Edge | Safari |

Other VM managers (Proxmox VE, OpenStack, an orchestrator of your own) plug in through an
adapter: a small process that lists their VMs and starts them, in any language with a D-Bus
library. The contract is in [docs/design/vm-adapters.md](docs/design/vm-adapters.md), with a
Rust crate ([crates/adapter](crates/adapter)) and libvirt's adapter as the reference
([adapters/libvirt](adapters/libvirt)).

## Getting started

Requirements: a host with a VA-API GPU (or the CPU fallback), libvirt or plain QEMU with
`-display dbus`; a stock QEMU works (on Enterprise Linux 10, with
[two more packages](docs/quick-start.md#enterprise-linux-10)), and optional patches fix specific
issues. The steps to prepare a VM, build and run are in
[docs/quick-start.md](docs/quick-start.md). They use direct access, where the host serves its own
page and accounts, meant for trials and testing: it is the way to try the project, as no broker is
distributed with it. The recommended deployment puts the hosts behind a connection broker
([docs/configuration.md](docs/configuration.md#connection-broker)), and runs the packaged service
([docs/deployment.md](docs/deployment.md)).

## Security

The server holds the keys to every VM of its host. It is built so that an attacker on the
network must first get through several independent barriers, and so that one taking over the
server process still does not get the host.

**On the network:**

- HTTPS and secure WebSockets only, with rustls (no OpenSSL) and a hybrid post-quantum key
  exchange first (X25519MLKEM768, then X25519); the private key can be sealed to the host's TPM;
- accounts with Argon2id password hashes (RFC 9106 parameters), checked before the server looks
  up or attaches to any VM, and a per-account list of the VMs it may open;
- one hash check whatever the user, a one-second delay on every refusal, and the same answer for
  a VM the account may not open as for a VM that does not exist;
- behind a connection broker (`[broker]`), no inbound port at all: the host calls the broker in
  mutual TLS, with a certificate whose key lives in its TPM, proven to the broker by hardware
  attestation (ACME `device-attest-01`);
- shadowing only with the consent of the user signed in to the guest;
- sign-ins, refusals and sessions in the Linux audit trail (auditd), as sshd records its own
  ([docs/deployment.md](docs/deployment.md#audit-trail));
- the parsers of everything a client or a guest sends (STUN, data channel messages, clipboard
  and file lists, audio, frame buffers, audit fields) fuzzed every night (`cargo fuzz`, eight
  targets).

**On the host** (the packaged service, [docs/deployment.md](docs/deployment.md)):

- a dedicated, unprivileged `qemu-dbus-webrtc` account, not root and not in the `libvirt`
  group, whose membership is equivalent to root (it can define a VM that mounts the host's `/`);
- no access to the VM manager: its adapter, a process apart under an account of its own, lists
  and starts the VMs, and only tells the server where their display is. libvirt's adapter makes
  its few libvirt-dbus calls under a D-Bus policy that allows them and nothing else, in an
  SELinux domain of its own; only the members of `qemu-dbus-webrtc-adapters` reach the server's
  adapter socket;
- a libvirt patch ([packaging/libvirt](packaging/libvirt)) that lets that account, by name, onto
  each VM's private display bus: stock libvirt admits the QEMU user and root only, so without it
  the service must run as root;
- systemd sandboxing: no new privileges, no capability but writing to the audit trail, read-only
  system, private `/tmp`, system call filter, restricted address families
  ([qemu-dbus-webrtc.service](packaging/qemu-dbus-webrtc.service));
- the certificate and key in `/etc/qemu-dbus-webrtc/tls`, readable by root and the service's
  group only;
- SELinux enforcing, with the service confined to a domain of its own (`qemu_dbus_webrtc_t`):
  it reads its configuration and certificate, writes only its state directory, and reaches the
  GPU, the network, the adapters' socket and the VMs' display buses, nothing else. The
  `qemu-dbus-webrtc-selinux` package also adds the rules Enterprise Linux's targeted policy
  lacks for libvirt's D-Bus display ([packaging/selinux](packaging/selinux)), so that VMs keep
  sVirt's isolation from each other and from the host.

**Deployment notes:**

- membership in `qemu` still gives full control of every VM through its QMP socket and display
  bus: anyone who takes over the server process takes over the host's VMs, though not root;
- direct access, without a broker, is meant for trials and testing: the host then opens a port,
  and its HTTPS page and signaling answer before authentication. WebRTC does not need a broker,
  and direct access over a VPN or a closed administration network works, but anyone on that
  network reaches the page before signing in. The recommended deployment is a connection
  broker, which signs users in and opens no port on the hosts;
- the media (DTLS-SRTP) key exchange is not post-quantum yet;
- `/metrics` (`[metrics] listen`, off by default) is plain HTTP without authentication. It
  exposes the UUIDs of the VMs in use, which the server otherwise never shows before
  authentication, and how sessions reach them. Keep it on the loopback, or on an administration
  network that only the monitoring system reaches.

**Reporting a vulnerability:** see [SECURITY.md](SECURITY.md). Please do not open a public issue.

## Documentation

| Document | Contents |
|---|---|
| [docs/features.md](docs/features.md) | Everything the server and its clients do, in detail |
| [docs/quick-start.md](docs/quick-start.md) | Prepare a VM, build and run, for trials and testing |
| [docs/configuration.md](docs/configuration.md) | Command-line options, accounts, network, TURN relay, connection broker, metrics, codecs |
| [docs/deployment.md](docs/deployment.md) | The RPM and systemd service, certificates, TPM sealing, certbot renewal |
| [docs/security-standards.md](docs/security-standards.md) | How the project stands against ANSSI and NIST recommendations, gaps included |
| [docs/guests.md](docs/guests.md) | Guests that suspend themselves, a GPU in the guest, hosts without GL |
| [docs/design/vm-adapters.md](docs/design/vm-adapters.md) | How a VM manager plugs in: the adapter contract |
| [docs/design/ipp-printers.md](docs/design/ipp-printers.md) | Agentless printers: the client's IPP printers as IPP-over-USB devices |
| [ARCHITECTURE.md](ARCHITECTURE.md) | The project's goals, and how the server works, with sequence diagrams |
| [packaging/qemu](packaging/qemu) | The optional QEMU patches |
| [packaging/libvirt](packaging/libvirt) | The libvirt patch for running the service under its own account |
| [packaging/selinux](packaging/selinux) | The SELinux module: the service's and libvirt adapter's domains, libvirt's D-Bus display |
| [CONTRIBUTING.md](CONTRIBUTING.md) | How to give feedback and contribute |

## License

Mozilla Public License 2.0, see [LICENSE](LICENSE). In short: you may use this code in any
project, open or proprietary; modifications to this project's files must be published under the
same license. The QEMU patches in [packaging/qemu](packaging/qemu) are under QEMU's license,
GPL-2.0-or-later, and the libvirt patch in [packaging/libvirt](packaging/libvirt) under
libvirt's, LGPL-2.1-or-later. The guest agent's D-Bus contract,
[crates/agent-protocol](crates/agent-protocol), is under the MIT or Apache 2.0 license, so that
any host or agent can implement it.
