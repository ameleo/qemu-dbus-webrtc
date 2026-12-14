# qemu-dbus-webrtc

Agentless remote desktop and VM console access for QEMU, streamed over WebRTC directly from the
hypervisor host: for virtual desktops (Cloud PCs) as much as for administration. It attaches to
each VM through QEMU's `-display dbus` interface, and streams the display, keyboard, mouse and
audio to a web browser or a native client.

- **Agentless by design.** The desktop works with nothing installed in the guest: the display,
  input, audio, USB devices, cameras and printers all go through QEMU's virtual hardware. A
  guest agent is optional, for what needs the guest OS's cooperation: clipboard, file copy,
  session lock, shadowing.
- **Network-independent access.** The guest needs no network path to its user, nor any network
  at all: the server reaches the VM's display through QEMU, on the host. A VM in an isolated or
  micro-segmented network, or without one, is still used remotely.
- **Native peripheral redirection.** Security keys (FIDO2) and smart cards, webcams and the
  client's network printers reach the guest as standard USB devices (USB redirection, a UVC
  webcam, an IPP-over-USB printer), handled by the guest's own drivers.
- **The whole life of the VM.** The console shows the VM from power-on: the UEFI firmware, the
  boot menu, an OS installation, updates at boot, recovery mode.
- **Privilege separation by design.** The streaming server runs without the VM manager's
  privileges: a separately confined adapter exposes only the operations it needs, listing and
  starting the VMs. The server runs as an unprivileged, sandboxed, SELinux-confined service,
  behind a broker that leaves the host with no inbound port. The agent is optional: a guest
  without it runs none of the project's code.

> **Status: early development, not yet recommended for production.** It runs day to day on the
> author's hosts. Direct access, where the host serves its own page and accounts, is for trials
> and live testing only; a deployment needs a connection broker in front of the hosts: see
> [Security](#security).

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
QEMU. They find everything there but a console suited to long-distance use. VNC sends the screen
as compressed rectangles of pixels, with no video codec, which takes a lot of bandwidth for video
and moving windows. SPICE needs a client to install, and Red Hat Enterprise Linux has dropped it.

I write it with the help of AI coding assistants; commits say so with an `Assisted-by` trailer.
I decide what goes in, test every change on real hardware, and answer for it. Feedback, reviews
and contributions are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md).

## Features

### Without guest software

- **Hardware video encoding** with VA-API, in AV1, HEVC or VP9, without a media framework.
  - Zero-copy from the DMA-BUF QEMU exports when the VM uses GL; from shared memory otherwise
    (`gl=off`, 2D virtio-vga).
  - One encoder per screen, shared by all viewers, up to 60 fps, driven by guest updates.
  - Nothing is encoded without viewers, nor for screens the client does not display.
  - Keyframe requests and bitrate changes apply on the next frame.
  - 10-bit encoding (AV1, HEVC) for clients that support it, to avoid banding in gradients.
- **Software fallback:** VP9 with libvpx, in 4:2:0 or 4:4:4 (`--software`). It is selected
  automatically when the host has no hardware encoder.
- **Congestion control:** the bitrate follows a Google Congestion Control (GCC) estimate, between
  4 and 30 Mbit/s. On a constrained link, frames are dropped rather than queued.
- **Through NATs and firewalls:** ICE with STUN, so most clients connect without any port
  forwarding. TURN relays (coturn or a TURN service) cover the networks where no direct path
  works.
- **Multi-monitor:** one guest screen per client monitor, up to four, following the client's
  layout. In Chrome and Edge (Window Management API), the page's "All monitors" button opens one
  window per monitor, full screen after a click in it, or at once for the sites that Chrome's
  `AutomaticFullscreenAllowedForUrls` policy lists. Other browsers display the first screen.
- **Resolution** follows the client window.
- **One user at a time:** a new client takes over the session.
- **Reset** of a guest that no longer answers, from the toolbar, after confirmation, for allowed
  users. It goes through the VM's adapter, or QEMU's QMP socket.
- **Browsers:** Chrome and Firefox, with packet loss recovery (NACK/RTX). Clients are told when
  they cannot decode the stream (Firefox does not support VP9 4:4:4).
- **Input:** keyboard by scancode, so the guest applies its own layout. The client draws the
  cursor, so it moves without the video's latency.
- **Audio** (Opus), and the microphone while a guest application records.
- **Pause:** a hidden client window receives no video and costs no encoding. Audio continues.
- **HTTPS only.** Browsers also require HTTPS for clipboard, microphone and camera access.
- **USB redirection** (native client): a client's USB device in the guest, with the guest's own
  drivers, first of all security keys (FIDO2, smart card, OTP). The VM's definition decides how
  many devices it takes, and which ([docs/guests.md](docs/guests.md#usb-devices)).
- **Camera redirection:** client cameras in the guest as USB webcams (UVC 1.5), with their
  controls (brightness, focus, zoom), without the guest agent. Each camera takes one of the VM's
  USB slots. The guest gets the client's H.264, or NV12 when the host's GPU decodes H.264. A
  camera streams only while a guest application uses it.
- **Printer redirection** (native client): printers the client reaches over IPP appear in the
  guest as IPP-over-USB printers, installed by the guest's own driverless support (Microsoft IPP
  Class Driver on Windows, ipp-usb and CUPS on Linux). Each printer takes one of the VM's USB
  slots ([docs/design/ipp-printers.md](docs/design/ipp-printers.md)).
- **Metrics** for Prometheus, in the OpenMetrics text format: sessions, media paths, encoding,
  network (`[metrics] listen`, off by default).

### With the guest agent

The guest agent implements the
[qdw-agent-protocol](https://github.com/ameleo/qdw-agent-protocol) D-Bus interface.

- **Clipboard:** text and images, in both directions.
- **File copy and paste** in both directions, with Explorer's progress dialog (native client).
- **Session lock** when the user leaves: at once on a disconnect, or a minute after a lost
  connection that the client did not restore.
- **Shadowing with consent:** an allowed user can watch the session (`?shadow` in the URL), and
  control it too, once the user signed in to the guest agrees on their own desktop. The agent
  shows who watches, with a way to stop.

Agents, both under the GPL version 3:

- [qdw-agent-linux](https://github.com/ameleo/qdw-agent-linux) for Linux
  guests;
- [qdw-agent-win](https://github.com/ameleo/qdw-agent-win) for Windows
  guests.

### Clients

- **The web page** served by the server. It speaks English or French, following the browser.
  Its toolbar slides down from the top: microphone, camera, all monitors, full screen,
  Ctrl+Alt+Del, connection details, disconnect. Files and folders dropped on it go to the guest's
  clipboard. It reconnects by itself after a lost connection.
- **A native client** based on libwebrtc, in development.

The client protocol is defined in Protocol Buffers
([qdw.proto](crates/protocol/proto/qdw.proto)), so other clients can be built from it.

## Tested with

| Area | Tested | Not tested yet (reports welcome) |
|---|---|---|
| Host GPU encoding | Intel Arc A380 (VA-API) | Intel integrated GPUs, AMD GPUs |
| CPU encoding | VP9 with libvpx | |
| VM manager | libvirt (its adapter), plain QEMU (static list) | Other VM managers, through an adapter of their own |
| QEMU | 11.1 | Older versions |
| Host OS | Enterprise Linux 10 | Other distributions |
| Guest | Windows 11, Fedora 44 (GNOME, KDE Plasma) | Other guests |
| Browser | Chrome, Firefox, Edge | Safari |

Other VM managers (Proxmox VE, OpenStack, an orchestrator of your own) plug in through an
adapter: a small process that lists their VMs and starts them, in any language with a D-Bus
library. The contract is in [docs/design/vm-adapters.md](docs/design/vm-adapters.md), with a
Rust crate ([crates/adapter](crates/adapter)) and libvirt's adapter as the reference
([adapters/libvirt](adapters/libvirt)).

## Quick start

This quick start uses direct access: the host serves its own page and accounts. It is for
trials and testing only; a deployment puts the hosts behind a connection broker
([docs/configuration.md](docs/configuration.md#connection-broker)).

### Requirements

| | Packages |
|---|---|
| Runtime | libva with the GPU's VA driver (Intel `iHD`, or Mesa for AMD), libvpx, libopus; libvirt-dbus for libvirt's adapter |
| Build | The same libraries' development files, and libclang for the generated bindings |

**QEMU:** a stock QEMU works; no patch is required. The patches in
[packaging/qemu](packaging/qemu) fix specific issues:

| Patch | Needed for | Without it | Upstream |
|---|---|---|---|
| 0001 | A 2D virtio-vga with `blob=on` | The picture freezes | Yes, in QEMU 11.2 |
| 0002 | A Windows guest with a GL virtio-gpu | QEMU aborts when the guest reloads its display driver | No |
| 0003 | Windows with several monitors | Windows cannot tell the screens apart | No |
| 0004 | Windows at 3840x2160 | Windows may drop the requested mode | No |
| 0005 | Several monitors | The pointer reaches the first screen only | No |
| 0006 | A guest that drives fewer outputs than it has (Windows' installer) | The pointer stops short of the screen's right edge | No |

**libvirt:** to run the service under its own account rather than root, libvirt needs the patch
in [packaging/libvirt](packaging/libvirt) and `dbus_allowed_users = [ "qemu-dbus-webrtc" ]` in
`/etc/libvirt/qemu.conf`.

### Prepare a VM

The VM needs a D-Bus display. With libvirt, in the domain's `<devices>`:

```xml
<graphics type='dbus'>
  <gl enable='yes' rendernode='/dev/dri/renderD128'/>
  <audio id='1'/>
</graphics>
<audio id='1' type='dbus'>
  <input mixingEngine='no'/>
  <output mixingEngine='no'/>
</audio>
<sound model='ich9'>
  <codec type='duplex'/>
  <audio id='1'/>
</sound>
<video>
  <model type='virtio' heads='1' primary='yes'>
    <!-- 'yes' for a Linux guest (virgl); 'no' for Windows -->
    <acceleration accel3d='yes'/>
  </model>
</video>
<!-- Optional: the guest agent's channel -->
<channel type='dbus'>
  <source channel='fr.ameleo.agent.0'/>
  <target type='virtio' name='fr.ameleo.agent.0'/>
</channel>
```

A host without GL needs `gl` off: see [docs/guests.md](docs/guests.md#a-host-without-gl). For
USB redirection, add `usb-redir` slots: see [docs/guests.md](docs/guests.md#usb-devices).

### Build and run

1. Build:

   ```
   cargo build --release
   ```

2. Get a certificate. The server only serves HTTPS. Use your own ACME client (certbot, step...)
   for a public or private CA. For testing, a self-signed certificate works:

   ```
   openssl req -x509 -newkey rsa:2048 -nodes -days 365 -subj /CN=localhost -keyout key.pem -out cert.pem
   ```

3. Hash a password:

   ```
   $ target/release/qemu-dbus-webrtc hash-password
   password:
   again:
   $argon2id$v=19$m=65536,t=3,p=4$FSOapFmxi8EikVc18No5Kg$ZGe9yEuQ77mKg9YW3pisGRd/FCe39f7jiXFbEi5Hmvg
   ```

4. Write a configuration file, `config.toml`. Replace the `password` value with the output of
   step 3:

   ```toml
   [listen]
   address = "0.0.0.0:8090"
   certificate = "cert.pem"
   key = "key.pem"

   [[account]]
   user = "alice"
   password = "$argon2id$v=19$m=65536,t=3,p=4$FSOapFmxi8EikVc18No5Kg$ZGe9yEuQ77mKg9YW3pisGRd/FCe39f7jiXFbEi5Hmvg"
   vms = ["*"]
   ```

5. Start the server, then libvirt's adapter, which tells it of the domains, both as root (the
   packaged service runs each under an account of its own, see
   [docs/deployment.md](docs/deployment.md)):

   ```
   mkdir -p /run/qemu-dbus-webrtc
   target/release/qemu-dbus-webrtc --config config.toml
   target/release/qdw-adapter-libvirt
   ```

6. Open `https://<host>:8090/vm/<name>/`, where `<name>` is the libvirt domain's name. The VM's
   UUID works too (`virsh domuuid <name>` prints it). A domain that is off starts.

One server handles all the VMs of its host. It finds them through the VM managers' adapters
(libvirt's domains with `<graphics type='dbus'/>`, or another manager's VMs), or a static list
(`[[vm]]`).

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
- direct access, without a broker, is for trials and testing only: the host then opens a port,
  and its HTTPS page and signaling answer before authentication. A deployment needs a
  connection broker, which signs users in and opens no port on the hosts;
- the media (DTLS-SRTP) key exchange is not post-quantum yet;
- `/metrics` (`[metrics] listen`, off by default) is plain HTTP without authentication. It
  exposes the UUIDs of the VMs in use, which the server otherwise never shows before
  authentication, and how sessions reach them. Keep it on the loopback, or on an administration
  network that only the monitoring system reaches.

**Reporting a vulnerability:** see [SECURITY.md](SECURITY.md). Please do not open a public issue.

## Documentation

| Document | Contents |
|---|---|
| [docs/configuration.md](docs/configuration.md) | Command-line options, accounts, network, TURN relay, connection broker, metrics, codecs |
| [docs/deployment.md](docs/deployment.md) | The RPM and systemd service, certificates, TPM sealing, certbot renewal |
| [docs/security-standards.md](docs/security-standards.md) | How the project stands against ANSSI and NIST recommendations, gaps included |
| [docs/guests.md](docs/guests.md) | Guests that suspend themselves, a GPU in the guest, hosts without GL |
| [docs/design/vm-adapters.md](docs/design/vm-adapters.md) | How a VM manager plugs in: the adapter contract |
| [docs/design/ipp-printers.md](docs/design/ipp-printers.md) | Agentless printers: the client's IPP printers as IPP-over-USB devices |
| [ARCHITECTURE.md](ARCHITECTURE.md) | How the server works, with sequence diagrams |
| [packaging/qemu](packaging/qemu) | The optional QEMU patches |
| [packaging/libvirt](packaging/libvirt) | The libvirt patch for running the service under its own account |
| [packaging/selinux](packaging/selinux) | The SELinux module: the service's and libvirt adapter's domains, libvirt's D-Bus display |
| [CONTRIBUTING.md](CONTRIBUTING.md) | How to give feedback and contribute |

## Goals

- Hardware video encoding on the host (VA-API first: Intel and AMD GPUs, integrated ones
  included), so that one inexpensive GPU serves several consoles, with a CPU fallback.
- Standard WebRTC in any modern browser: no plugin, no client installation required.
- Independence from the VM manager: the server attaches to running VMs (QMP and D-Bus), and each
  VM manager plugs in through a small adapter that lists its VMs and starts them, so it works
  with libvirt, plain QEMU, or any other manager.

## Design

See [ARCHITECTURE.md](ARCHITECTURE.md): video encoding with VA-API (or libvpx on the CPU), WebRTC
with str0m, royalty-free AV1 by default and VP9 4:4:4 for sharp colored text, and the Remote
Desktop Protocol's device redirection formats carried over WebRTC data channels.

## License

Mozilla Public License 2.0, see [LICENSE](LICENSE). In short: you may use this code in any
project, open or proprietary; modifications to this project's files must be published under the
same license. The QEMU patches in [packaging/qemu](packaging/qemu) are under QEMU's license,
GPL-2.0-or-later, and the libvirt patch in [packaging/libvirt](packaging/libvirt) under
libvirt's, LGPL-2.1-or-later.
