# qemu-dbus-webrtc

A WebRTC remote console for QEMU virtual machines. It runs on the host, attaches to running VMs
through QEMU's `-display dbus` interface, and streams the display, keyboard, mouse and audio to a
web browser or a native client.

No guest software is required. An optional guest agent adds clipboard, file transfer, drive,
printer and camera redirection.

| Windows 11 | Fedora 44, KDE Plasma |
|---|---|
| [![A Windows 11 VM in Chrome (video)](https://i.ytimg.com/vi/KdQXhpSnNgw/mqdefault.jpg)](https://youtu.be/KdQXhpSnNgw) | [![A Fedora 44 VM with KDE Plasma in Chrome (video)](https://i.ytimg.com/vi/ol17aShZBco/mqdefault.jpg)](https://youtu.be/ol17aShZBco) |
| *A Windows desktop in Chrome, recorded at 60 fps (YouTube).* | *A Linux desktop in Chrome, recorded at 60 fps (YouTube).* |

**Status: early development.** Tested with Windows 11 and Fedora guests on an Intel Arc A380.

## Why

I wanted a console that shows the whole life of a virtual machine, from power-on: the firmware,
the boot menu, the "Working on updates" screens. Remote desktops only connect once the guest OS
runs, so they cannot tell whether a VM is stuck or installing an update.

Recent changes in VMware's licensing pushed many users towards Proxmox VE, libvirt or plain
QEMU. They find everything there but a console suited to long-distance use. VNC sends the screen
as compressed rectangles of pixels, with no video codec, which takes a lot of bandwidth for video
and moving windows. SPICE needs a client to install, and Red Hat Enterprise Linux has dropped it.

I develop this project in my spare time, with the help of AI coding assistants; commits say so
with an `Assisted-by` trailer. I decide what goes in, test every change on real hardware, and
answer for it, but I do not master every line: reviews from experienced developers are
especially welcome. The project is young: it runs day to day on my setup, but is not yet
recommended for production. To give feedback or contribute, see
[CONTRIBUTING.md](CONTRIBUTING.md).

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
  users. It goes through libvirt or QEMU's QMP socket.
- **Browsers:** Chrome and Firefox, with packet loss recovery (NACK/RTX). Clients are told when
  they cannot decode the stream (Firefox does not support VP9 4:4:4).
- **Input:** keyboard by scancode, so the guest applies its own layout. The client draws the
  cursor, so it moves without the video's latency.
- **Audio** (Opus), and the microphone while a guest application records.
- **Pause:** a hidden client window receives no video and costs no encoding. Audio continues.
- **HTTPS only.** Browsers also require HTTPS for clipboard, microphone and camera access.

### With the guest agent

The guest agent implements the
[ameleo-display-protocol](https://github.com/ameleo/ameleo-display-protocol) D-Bus interface.

- **Clipboard:** text and images, in both directions.
- **File copy and paste** in both directions, with Explorer's progress dialog (native client).
- **Drive redirection:** client folders or disks as guest drive letters, as in RDP (native
  client).
- **Printer redirection:** client printers in the guest, with their driver's options and settings
  dialog. Jobs print on the client (native client on Windows).
- **Camera redirection:** client cameras in the guest, with their controls (brightness, focus,
  zoom). A camera streams H.264 only while a guest application uses it.
- **Session lock** when the user leaves: at once on a disconnect, or a minute after a lost
  connection that the client did not restore.
- **Shadowing with consent:** an allowed user can watch the session (`?shadow` in the URL), and
  control it too, once the user signed in to the guest agrees on their own desktop. The agent
  shows who watches, with a way to stop.

Agents, both under the GPL version 3:

- [ameleo-display-agent-linux](https://github.com/ameleo/ameleo-display-agent-linux) for Linux
  guests;
- [ameleo-display-agent-win](https://github.com/ameleo/ameleo-display-agent-win) for Windows
  guests. Client drives also need Dokany, and client printers need the agent's Print Support App
  (see its README).

### Clients

- **The web page** served by the server. It speaks English or French, following the browser.
  Its toolbar slides down from the top: microphone, camera, all monitors, full screen,
  Ctrl+Alt+Del, connection details, disconnect. Files and folders dropped on it go to the guest's
  clipboard. It reconnects by itself after a lost connection.
- **A native client** based on libwebrtc, in development.

The client protocol is defined in Protocol Buffers
([qdw.proto](crates/protocol/proto/qdw.proto)), so other clients can be built from it.

### Codecs

| Codec | Option | Chroma | Royalties | Best for | Decoders |
|---|---|---|---|---|---|
| AV1 | default | 4:2:0 | royalty-free | Low bitrates: about 20 % fewer bits than VP9 4:4:4 at equal quality | Chrome, Firefox |
| VP9 | `--codec vp9 --chroma 444` | 4:4:4 | royalty-free | Sharp colored text and thin lines, given enough bandwidth | Chrome (software decoding), the native client; not Firefox |
| VP9 | `--codec vp9` | 4:2:0 | royalty-free | Fallback | All current browsers |
| HEVC | `--codec hevc` | 4:2:0 or 4:4:4 | patent pools; disabled by default | Licensed deployments | Clients with an HEVC decoder (not yet tested in browsers) |

4:2:0 subsampling halves the chroma resolution. Black-on-white text stays sharp, but colored text
and thin colored lines blur. In HEVC 4:4:4, the Arc A380 corrupts the colors of the top 8 rows.
See [ARCHITECTURE.md](ARCHITECTURE.md#codecs) for measurements and the patent situation.

## Quick start

### Requirements

| | Packages |
|---|---|
| Runtime | libva with the GPU's VA driver (Intel `iHD`, or Mesa for AMD), libvpx, libopus; libvirt-dbus for libvirt VMs |
| Build | The same libraries' development files, and libclang for the generated bindings |

VMs must use `-display dbus` (with libvirt: `<graphics type='dbus'/>`).
[packaging/qemu](packaging/qemu) has the QEMU patches the author's hosts run with.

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

3. Create an account. Hash its password with `qemu-dbus-webrtc hash-password`, then write a
   configuration file:

   ```toml
   [listen]
   address = "0.0.0.0:8090"
   certificate = "cert.pem"
   key = "key.pem"

   [[account]]
   user = "alice"
   password = "$argon2id$v=19$m=19456,t=2,p=1$..."
   vms = ["*"]
   ```

4. Start the server:

   ```
   target/release/qemu-dbus-webrtc --config config.toml
   ```

5. Open `https://<host>:8090/vm/<uuid>/`. The VM's name can replace the UUID.

One server handles all the VMs of its host. It finds them through libvirt (domains with
`<graphics type='dbus'/>`), Proxmox VE (untested), or a static list.

## Configuration

Settings live in a TOML file, one per host (`--config <file>`). See
[config.example.toml](config.example.toml) for every setting.

### Command-line options

Command-line options override the file.

| Option | Effect |
|---|---|
| `--codec av1\|vp9\|hevc` | Video codec |
| `--chroma 420\|444` | Chroma subsampling (VP9 and HEVC) |
| `--software` | Encode on the CPU (VP9) |
| `--bitrate <kbit/s>` | Maximum bitrate |
| `--listen <address:port>` | Listening address |
| `--tls <cert.pem> <key.pem>` | Certificate and key, unless set in the file |
| `--record <path prefix>` | Record each screen's stream to a file |
| `--domain <name>`, `--dbus <address>`, `--qmp <socket>` | A static VM |
| `--codecs` | List the codecs each GPU, and the CPU, can encode |
| `hash-password` | Hash a password for the configuration |

### Accounts

Clients authenticate with an account before the server starts or attaches to a VM. Each
`[[account]]` has:

- a `user`;
- a `password`, stored as an Argon2id hash;
- the `vms` it may open, by UUID or name, or `"*"` for all;
- optionally `power = true` (may reset the VM) and `shadow = true` (may shadow, with consent).

`[auth] user` and `password` define one more account, for all VMs. A VM that no account names is
open to none. When a client asks for a VM its account does not name, the server answers as if the
host did not run that VM.

Accounts protect access to the server. The guest still requires its own logon. For many users or
hosts, use a [connection broker](#connection-broker).

### Network

Most of the time, no port needs forwarding beyond HTTPS. Each session asks a STUN server for its
public address, the client does the same, and both sides open the way through their routers.

| Situation | Setting |
|---|---|
| Default | STUN with Google's server (`stun` in `[listen]`) |
| No third-party STUN | `stun = ""`: the server and its clients reveal their addresses to nobody |
| STUN is not enough | Forward one UDP port, keeping its number, and set `udp_port = 3478` and `public_address` (the router's public address or a name for it) in `[listen]`. All sessions share that port. 3478 is often open in office firewalls. |
| One port per session | `udp_ports = "40000-40099"` instead of `udp_port` |
| Only TCP or TLS to port 443 gets out | A TURN relay (below) |

### TURN relay

For networks where no direct path works, clients can relay the media through a TURN server
(`[[turn]]`). The server runs no relay itself: use coturn or a TURN service.

- One relay serves all hosts.
- The media stay encrypted end to end, so the relay cannot read them. But all the media go
  through it: place it near the hosts, with enough bandwidth for the sessions it relays.
- Clients use it only when no direct path works. Add `?relay` to the page's address to force it,
  for testing.

With a secret shared with the relay (coturn's `use-auth-secret`), each session gets its own
credentials, valid for a day. The secret stays on the hosts.

```toml
[[turn]]
urls = ["turns:turn.example.com:443?transport=tcp", "turn:turn.example.com:3478"]
secret = "the static-auth-secret of coturn"
```

Credentials let a client relay to any address the relay allows, for a day. Restrict the relay to
the hosts, or a signed-in user could reach the rest of the network through it. With coturn:

```
use-auth-secret
static-auth-secret=<the same secret>
realm=vdi.example.com
# Relay only to the hosts (here 192.168.1.0/24), nowhere else.
denied-peer-ip=0.0.0.0-255.255.255.255
denied-peer-ip=::-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff
allowed-peer-ip=192.168.1.0-192.168.1.255
no-multicast-peers
no-cli
```

The hosts can then stay on a private network for the media. Only the relay, and the page and
signaling (through a reverse proxy), need to be reachable from the internet. With `stun = ""` on
the hosts, outside clients always go through the relay.

### Connection broker

With `[broker]`, the host connects to a connection broker over gRPC in mutual TLS and keeps the
connection open. It announces its VMs and serves the sessions the broker relays to it. The broker
signs users in and checks their access.

The host then needs no inbound port. Without accounts or a certificate of its own, it serves no
page itself. See [ARCHITECTURE.md](ARCHITECTURE.md#connection-broker).

### When the server attaches

The server attaches to a VM when its first client connects. It detaches 5 s after the last client
leaves, or about a minute after a lost connection, so that the client can reconnect. See
[ARCHITECTURE.md](ARCHITECTURE.md#attaching-and-detaching).

## Running as a systemd service (Enterprise Linux 10)

Each release provides an RPM for Enterprise Linux 10 (Rocky, Alma, RHEL) on the
[releases page](https://github.com/ameleo/qemu-dbus-webrtc/releases). It installs the
`qemu-dbus-webrtc` service, with systemd sandboxing. The service runs as a dedicated
`qemu-dbus-webrtc` user in these groups:

| Group | For |
|---|---|
| `qemu` | VM QMP sockets and display buses |
| `libvirt` | libvirt-dbus |
| `render` | The GPU |

The configuration file is `/etc/qemu-dbus-webrtc/config.toml`.

```
dnf install ./qemu-dbus-webrtc-<version>-1.el10.x86_64.rpm
install -m 0600 cert.pem key.pem /etc/qemu-dbus-webrtc/tls/
systemctl enable --now qemu-dbus-webrtc
```

libvirt VMs need no further setup. For VMs reached through their QMP socket (Proxmox VE,
`[[vm]] qmp`), the socket must be writable by the service user, as `connect()` requires write
access.

### Certificate

The certificate and private key stay readable by root only. systemd passes them to the service
(`LoadCredential=`). The service picks up a renewed certificate on
`systemctl restart qemu-dbus-webrtc`. Connected clients reconnect by themselves after the
restart, to a guest session locked as on any departure.

**Sealing the key to the TPM.** With a TPM 2.0, the key can be sealed to the machine, so that a
copy of the disk or a backup does not expose it:

```
systemd-creds encrypt --with-key=tpm2 --name=key.pem /etc/qemu-dbus-webrtc/tls/key.pem /etc/qemu-dbus-webrtc/tls/key.pem.cred
shred -u /etc/qemu-dbus-webrtc/tls/key.pem
systemctl edit qemu-dbus-webrtc
```

with this drop-in:

```
[Service]
LoadCredential=
LoadCredential=cert.pem:/etc/qemu-dbus-webrtc/tls/cert.pem
LoadCredentialEncrypted=key.pem:/etc/qemu-dbus-webrtc/tls/key.pem.cred
```

**Renewing with certbot.** Copy the renewed files into place, then restart the service. A deploy
hook does it: `/etc/letsencrypt/renewal-hooks/deploy/qemu-dbus-webrtc`, executable. Certbot runs
it for every certificate it renews, so the hook only deploys the server's own (`vdi.example.com`
here):

```
#!/bin/sh
set -e
[ "$RENEWED_LINEAGE" = /etc/letsencrypt/live/vdi.example.com ] || exit 0
install -m 0600 "$RENEWED_LINEAGE/fullchain.pem" /etc/qemu-dbus-webrtc/tls/cert.pem
install -m 0600 "$RENEWED_LINEAGE/privkey.pem" /etc/qemu-dbus-webrtc/tls/key.pem
systemctl restart qemu-dbus-webrtc
```

With the key sealed to the TPM, the hook seals the new key instead of copying it:

```
systemd-creds encrypt --with-key=tpm2 --name=key.pem "$RENEWED_LINEAGE/privkey.pem" /etc/qemu-dbus-webrtc/tls/key.pem.cred
```

Certbot still keeps its own copy of the key in clear under `/etc/letsencrypt/`, which a disk
copy or backup holds. Sealing then only protects the key the service uses.

Certbot runs a deploy hook once, right after the renewal. If the hook fails (see
`/var/log/letsencrypt/letsencrypt.log`), certbot does not run it again before the next renewal,
and the server keeps its old certificate, which may expire first. Once the cause is fixed, run
the hook by hand:

```
RENEWED_LINEAGE=/etc/letsencrypt/live/vdi.example.com /etc/letsencrypt/renewal-hooks/deploy/qemu-dbus-webrtc
```

## Guest setup notes

### A guest that suspends itself

A guest may suspend itself (S3) when idle, to save the host's energy. By default, QEMU resets its
virtio devices when the guest wakes, which destroys the virtio-gpu's display resources. A Linux
guest's driver expects to find them, and shows nothing more. QEMU reports "Display output is not
active", even for a text console
([QEMU #2520](https://gitlab.com/qemu-project/qemu/-/work_items/2520)).

The fix is QEMU's `x-pcie-pm-no-soft-reset` property. It makes the device advertise
No_Soft_Reset (PCIe power management), so QEMU keeps the device as it is. Two conditions:

- QEMU 9.1 or later. Older versions refuse to start the VM with the property.
- The video device must sit behind a PCIe port. QEMU only gives the device this register there,
  not on the root bus, where libvirt places the video device by default.

With libvirt, put the video device on a free `pcie-root-port`'s bus and set the property:

```xml
<domain type='kvm' xmlns:qemu='http://libvirt.org/schemas/domain/qemu/1.0'>
  ...
    <video>
      <model type='virtio' heads='2' primary='yes'>
        <acceleration accel3d='yes'/>
      </model>
      <alias name='ua-gpu'/>
      <address type='pci' domain='0x0000' bus='0x07' slot='0x00' function='0x0'/>
    </video>
  ...
  <qemu:override>
    <qemu:device alias='ua-gpu'>
      <qemu:frontend>
        <qemu:property name='x-pcie-pm-no-soft-reset' type='bool' value='true'/>
      </qemu:frontend>
    </qemu:device>
  </qemu:override>
</domain>
```

Tested with a Fedora guest (GNOME, virtio-vga-gl) and QEMU 11.1: suspended, woken, display back.

A Windows guest does not need this. Its driver (viogpudo) initializes the device again when it
wakes. Tested with Windows 11, virtio-vga on the root bus, without the property.

### A GPU in the guest

A GPU passed through to the VM (VFIO) works alongside the virtio-gpu display the server streams,
with no change to the server. Tested with an Intel Arc A380, no monitor attached, in a Windows 11
guest: Windows ran its applications on the Arc (Chrome's GPU acceleration included), while the
server streamed the virtio-gpu display as usual.

Not taken further:

- With the host's only GPU passed through, the server encoded on the CPU (VP9 with libvpx), which
  then shared the cores with the VM.
- Video playback gained nothing: the guest composes its desktop in software and copies the frames
  to the virtio-gpu display either way. Only heavy 3D should gain; it was not measured.
- One GPU for several VMs needs SR-IOV (Intel Arc Pro B-series, Flex), which the A380 does not
  have. Not tested yet.

### A host without GL

Without GL on the host, the VM's virtio-gpu needs `gl` off. Before QEMU 11.2, it also needs
`blob` off: without GL, QEMU 11.1 hands over file descriptor 0 for a blob resource instead of its
memory.

## Goals

- Hardware video encoding on the host (VA-API first: Intel and AMD GPUs, integrated ones
  included), so that one inexpensive GPU serves several consoles, with a CPU fallback.
- Standard WebRTC in any modern browser: no plugin, no client installation required.
- Independence from the VM manager: the server attaches to running VMs (QMP and D-Bus) and does
  not manage their lifecycle, so it works with Proxmox VE, libvirt or plain QEMU.

## Design

See [ARCHITECTURE.md](ARCHITECTURE.md): video encoding with VA-API (or libvpx on the CPU), WebRTC
with str0m, royalty-free AV1 by default and VP9 4:4:4 for sharp colored text, and the Remote
Desktop Protocol's device redirection formats carried over WebRTC data channels.

## License

Mozilla Public License 2.0, see [LICENSE](LICENSE). In short: you may use this code in any
project, open or proprietary; modifications to this project's files must be published under the
same license. The QEMU patches in [packaging/qemu](packaging/qemu) are under QEMU's license,
GPL-2.0-or-later.
