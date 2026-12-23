# Configuration

Settings live in a TOML file, one per host (`--config <file>`). See
[config.example.toml](../config.example.toml) for every setting.

## Command-line options

Command-line options override the file.

| Option | Effect |
|---|---|
| `--codec av1\|vp9\|hevc` | Video codec |
| `--chroma 420\|444` | Chroma subsampling (VP9 and HEVC) |
| `--software` | Encode on the CPU (VP9) |
| `--bitrate <kbit/s>` | Maximum bitrate off the host's own networks (`[bitrate] max`) |
| `--listen <address:port>` | Listening address |
| `--tls <cert.pem> <key.pem>` | Certificate and key, unless set in the file |
| `--dbus <address>`, `--qmp <socket>` | A static VM |
| `--codecs` | List the codecs each GPU, and the CPU, can encode |
| `hash-password` | Hash a password for the configuration |

## Accounts

Clients authenticate with an account before the server starts or attaches to a VM. Each
`[[account]]` has:

- a `user`;
- a `password`, stored as an Argon2id hash;
- the `vms` it may open, by UUID or name, or `"*"` for all;
- optionally `power = true` (may reset the VM) and `shadow = true` (may shadow, with consent).

`[auth] user` and `password` define one more account, for all VMs. A VM that no account names is
open to none. When a client asks for a VM its account does not name, the server answers as if the
host did not run that VM.

`hash-password` takes passwords of at least 15 characters, and refuses common, leaked or easily
guessed ones, saying why (it estimates them with zxcvbn). There is no other composition rule.

After 5 consecutive failed sign-ins, a user name waits before its next attempt: 30 seconds,
doubled at each further failure, up to an hour. At 100 consecutive failures it is disabled until
the server restarts. A successful sign-in starts the count over. Unknown names are counted the
same way, and a refused attempt gets the same answer as a wrong password.

Passwords are checked two at a time, as each check takes 64 MiB. The addresses that sign in
take turns (in IPv6, each /48), so that a flood from one does not hold up the others, and at most
64 sign-ins wait: past that, one from the address with the most is refused, and the page tries
again. Behind a reverse proxy, all the users have the proxy's address: limit the rate of sign-ins
there. A user name takes at most 255 bytes.

A signed-in session, the portal's or a console's, lasts 12 hours (`[auth] session_hours`, from 1
to 720). Then the server ends it, and the page asks for the password again. Signing out of the
portal also ends the consoles opened with that session, in any tab. The portal's sessions are kept
in memory: a restart of the server signs everyone out.

Accounts protect access to the server. The guest still requires its own logon. Accounts on the
host (direct access) are meant for trials and testing; the recommended deployment uses a
[connection broker](#connection-broker).

## Network

Most of the time, no port needs forwarding beyond HTTPS. Each session asks a STUN server for its
public address, the client does the same, and both sides open the way through their routers.

| Situation | Setting |
|---|---|
| Default | STUN with Google's server (`stun` in `[listen]`); none with a [connection broker](#connection-broker) |
| No third-party STUN | `stun = ""`: the server and its clients reveal their addresses to nobody |
| STUN is not enough | Forward one UDP port, keeping its number, and set `udp_port = 3478` and `public_address` (the router's public address or a name for it) in `[listen]`. All sessions share that port. 3478 is often open in office firewalls. |
| One port per session | `udp_ports = "40000-40099"` instead of `udp_port` |
| Only TCP or TLS to port 443 gets out | A TURN relay (below) |

## TURN relay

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

## Connection broker

With `[broker]`, the host connects to a connection broker over gRPC in mutual TLS and keeps the
connection open. It announces its VMs and serves the sessions the broker relays to it. The broker
signs users in and checks their access.

The host then needs no inbound port. Without accounts or a certificate of its own, it serves no
page itself. It asks no STUN server unless `stun` names one: the broker's clients reach it
through the deployment's TURN relay, or directly on the host's own network. See
[ARCHITECTURE.md](../ARCHITECTURE.md#connection-broker).

## Metrics

With `[metrics] listen`, the server serves its metrics in the OpenMetrics text format, which
Prometheus reads, at `/metrics`:

```toml
[metrics]
listen = "127.0.0.1:9464"
```

The endpoint is plain HTTP without authentication, and it exposes the UUIDs of the VMs in use:
the server otherwise shows its VMs to no one before they sign in. Keep it on the loopback, or on
an administration network that only the monitoring system reaches. It is off by default, and
also works behind a connection broker.

Behind a connection broker, the broker can also read the same metrics over the host's own
connection to it (a `MetricsRequest` on the control stream), whether `[metrics] listen` is set or
not: a host with no inbound port is monitored through its broker, which adds the labels saying
which host it is.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `qdw_build_info` | info | `version`, `commit` | The server's version |
| `qdw_vms_attached` | gauge | | VMs the server is attached to |
| `qdw_sessions` | gauge | `role` (`user`, `shadow`) | Viewer sessions open |
| `qdw_sessions_started_total` | counter | `role` | Viewer sessions started |
| `qdw_session_video` | gauge | `vm`, `role`, `codec`, `chroma`, `bit_depth` | Viewer sessions open, by the video they receive: every client of a VM receives the same stream, in 10 bits while every one of them decodes it |
| `qdw_media_paths` | gauge | `path` (`host`, `srflx`, `prflx`, `relay`) | Sessions whose media flow, by the kind of the client's candidate they go to; `relay` means through a TURN relay |
| `qdw_guest_updates_total` | counter | `vm`, `console` | Update events from QEMU's D-Bus display. Some setups deliver frames without them (seen with a 2D virtio-vga and `blob=on`), and count none |
| `qdw_encoded_frames_total` | counter | `vm`, `console` | Frames encoded |
| `qdw_dropped_frames_total` | counter | `vm`, `console` | Frames skipped because the encoder was ahead of its bitrate |
| `qdw_encoded_bytes_total` | counter | `vm`, `console` | Bytes out of the encoder |
| `qdw_encode_seconds_total` | counter | `vm`, `console` | Encoding time summed over the frames: divide by `qdw_encoded_frames_total` for the mean |
| `qdw_sent_bytes_total`, `qdw_received_bytes_total` | counter | | Bytes to and from the clients over WebRTC |
| `qdw_nacks_total`, `qdw_plis_total` | counter | | Retransmission (NACK) and keyframe (PLI) requests from the clients |
| `qdw_round_trip_seconds` | histogram | | Round-trip time to the clients, sampled every 5 s per session |
| `qdw_bandwidth_estimate_bits_per_second` | histogram | | Bandwidth estimate (GCC), sampled every 5 s per session |
| `qdw_broker_connected` | gauge | | 1 while the host is connected to its broker |
| `qdw_usb_devices` | gauge | | Client USB devices attached to the VMs |
| `qdw_ipp_printers` | gauge | | Client IPP printers shown in the VMs as USB printers |
| `qdw_guest_agent_connected` | gauge | `vm` | 1 while the VM's guest agent is connected |
| `qdw_auth_failures_total` | counter | | Sign-ins refused for a wrong user or password |
| `qdw_auth_busy_total` | counter | | Sign-ins refused without a check, as too many waited for theirs: a flood of sign-ins |
| `qdw_connections_refused_total` | counter | | Connections to the HTTPS server closed as they came, as too many were open: 512 in all, 256 from one address or IPv6 /48 |
| `qdw_auth_wait_seconds` | histogram | | Time a sign-in waited for its turn to check a password: Argon2 runs a few at once, so a long wait means a flood of sign-ins |
| `qdw_unrouted_datagrams_total` | counter | | Datagrams on the shared UDP port (`udp_port`) that no session claimed, dropped: a scan or a flood shows here |

The per-screen counters are updated every 5 s. The series of a VM (`vm` label) disappear when the
server detaches from it, so that a VM no longer used is not named, and its counters start again
at 0 if it comes back. Behind a connection broker, the broker signs users in: the `qdw_auth_*`
metrics stay at 0.

### GPU metrics

The metrics of the host's GPUs come from an optional service, `qdw-gpu-metrics` (package
`qemu-dbus-webrtc-gpu-metrics`):

```
systemctl enable --now qdw-gpu-metrics.socket
```

The server then adds them to its own, on `/metrics` and to the broker, with nothing to
configure. Without the service, there are none. They cover the whole GPU, for all processes and VMs:
this server's encoding, the guests' rendering (virgl), any other program.

| Metric | Type | Labels | Meaning |
|---|---|---|---|
| `qdw_gpu_engine_busy_seconds_total` | counter | `gpu`, `engine` | Time each engine was busy, since the service started or the GPU appeared: its rate is the engine's load, from 0 to 1 |
| `qdw_gpu_memory_used_bytes`, `qdw_gpu_memory_size_bytes` | gauge | `gpu`, `region` | The GPU's own memory: in use, and in all. None for an integrated GPU, which uses the host's |
| `qdw_gpu_frequency_hertz` | gauge | `gpu`, `gt` | Actual frequency, 0 while the GPU is powered down |
| `qdw_gpu_idle_seconds_total` | counter | `gpu`, `gt` | Time spent powered down (RC6) |
| `qdw_gpu_temperature_celsius` | gauge | `gpu`, `sensor` | Temperature |
| `qdw_gpu_fan_rpm` | gauge | `gpu`, `sensor` | Speed of the fans |
| `qdw_gpu_energy_joules_total` | counter | `gpu`, `sensor` | Energy used: its rate is the power, in watts |

The `gpu` label is the GPU's PCI address. The engines have the names i915 gives them, one for
each hardware unit:

| Engine | Work |
|---|---|
| `rcs0` | 3D rendering (the guests' OpenGL, with virgl) and compute |
| `vcs0`, `vcs1` | Video encoding and decoding |
| `vecs0`, `vecs1` | Video enhancement: colour conversion and other image processing |
| `bcs0` | Copies |
| `ccs0` | Compute |

The engines, the memory, the frequency and the idle time are for Intel GPUs on the i915 driver.
A GPU on another driver, Intel's `xe` included, has the temperature, fans and energy its driver
gives to hwmon (UNTESTED).

Reading a whole GPU takes the `CAP_PERFMON` capability. The service, which has no network and
reads nothing from its clients, holds it so that the server does not. It listens on
`/run/qdw-gpu-metrics.sock`, which only root and the server's group may open.

### Examples

In PromQL:

```
# Encoded bitrate of each screen, in bit/s
8 * rate(qdw_encoded_bytes_total[1m])
# Mean encoding time, in seconds
rate(qdw_encode_seconds_total[1m]) / rate(qdw_encoded_frames_total[1m])
# Share of frames dropped
rate(qdw_dropped_frames_total[5m]) / (rate(qdw_dropped_frames_total[5m]) + rate(qdw_encoded_frames_total[5m]))
# Load of the GPU's video engines, from 0 to 1 each
rate(qdw_gpu_engine_busy_seconds_total{engine=~"vcs.*"}[1m])
# Share of the GPU's memory in use
qdw_gpu_memory_used_bytes / qdw_gpu_memory_size_bytes
# Power of the GPU, in watts
rate(qdw_gpu_energy_joules_total[1m])
# Password guessing: more than 10 refused sign-ins in 5 minutes
increase(qdw_auth_failures_total[5m]) > 10
```

## VM managers

The server finds the VMs through the VM managers' adapters, and in a static list.

An adapter is a process of its own that connects to the server's socket, announces its manager's
VMs and their changes, starts a VM that is off when a client asks for it, and may reset it. For
libvirt, run `qdw-adapter-libvirt` (package `qemu-dbus-webrtc-adapter-libvirt`): it announces the
domains with `<graphics type='dbus'/>` and starts them through libvirt-dbus. With `--no-start`,
it leaves the domains that are off to libvirt. Any other VM manager plugs in with an adapter of
its own: see [design/vm-adapters.md](design/vm-adapters.md).

`[adapters]` sets the socket:

| Setting | Default | Effect |
|---|---|---|
| `enabled` | `true` | Listen for adapters |
| `socket` | `/run/qemu-dbus-webrtc/adapters.socket` | Where; an absolute path |

The socket's directory decides who may connect. The packaged one
([qemu-dbus-webrtc.tmpfiles](../packaging/qemu-dbus-webrtc.tmpfiles)) is set-group-ID, of the
group `qemu-dbus-webrtc-adapters`: its members may connect, nobody else. Without the directory,
the server runs without adapters, unless `socket` is set, when it fails to start.

`[[vm]]` lists VMs of no VM manager, each with its QMP socket (`qmp`, for
`-display dbus,p2p=on`) or the D-Bus bus on which QEMU owns `org.qemu` (`dbus`).

`[libvirt]`, `[proxmox]`, `[[vm]] domain` and `--domain` are no longer supported: the server
refuses to start with them, and names the adapter to run instead.

## When the server attaches

The server attaches to a VM when its first client connects. It detaches 5 s after the last client
leaves, or about a minute after a lost connection, so that the client can reconnect. See
[ARCHITECTURE.md](../ARCHITECTURE.md#attaching-and-detaching).

## Video codecs

| Codec | Option | Chroma | Royalties | Best for | Decoders |
|---|---|---|---|---|---|
| AV1 | default | 4:2:0 | royalty-free | Low bitrates: about 20 % fewer bits than VP9 4:4:4 at equal quality | Chrome, Firefox |
| VP9 | `--codec vp9 --chroma 444` | 4:4:4 | royalty-free | Sharp colored text and thin lines, given enough bandwidth | Chrome (software decoding), the native client; not Firefox |
| VP9 | `--codec vp9` | 4:2:0 | royalty-free | Fallback | All current browsers |
| HEVC | `--codec hevc` | 4:2:0 or 4:4:4 | patent pools; disabled by default | Licensed deployments | Clients with an HEVC decoder (not yet tested in browsers) |

4:2:0 subsampling halves the chroma resolution. Black-on-white text stays sharp, but colored text
and thin colored lines blur. In HEVC 4:4:4, the Arc A380 corrupts the colors of the top 8 rows.
See [ARCHITECTURE.md](../ARCHITECTURE.md#codecs) for measurements and the patent situation.

## Frame rate

`[video] framerate` is the most frames a second each screen sends, from 1 to 240, 60 by
default. The server also asks QEMU for that refresh rate for each guest screen
(`org.qemu.Display1.UIInfo.Apply`), which QEMU puts in the screen's EDID, so that the guest draws
as often. A QEMU without that interface gets the screen's size only (`SetUIInfo`), and its guest
stays at QEMU's 75 Hz. The guest must take the EDID's preferred mode: GNOME on virgl does.

HEVC streams are at most at level 6.2, which allows 4,278,190,080 luma samples a second
(H.265, table A.8): a screen of 7680x4320 or more at more than about 128 frames a second is
beyond it, and the encoder refuses it, so that screen shows nothing. 3440x1440 and 3840x2160 stay
within it up to 240.

**120 is the recommended maximum.** Higher values are supported, but rarely worth their cost:

- A client's monitor shows no more frames than its refresh rate. The others still take guest, GPU
  and network time: set the frame rate to that of the fastest monitors in use.
- The encoder must keep up. When it does not, the frames it has no time for are skipped and the
  latest one is encoded.

Measured on an Arc A380, with a WebGL animation in a Linux guest on virgl:

| Screen | `framerate` | Format | Drawn by the guest | Sent |
|---|---|---|---|---|
| 3440x1440 | 120 | AV1 4:2:0 | 120 fps | 120 fps |
| 3308x1302 | 240 | AV1 4:2:0 | 190 to 240 fps | about 170 fps |
| 3308x1302 | 240 | HEVC 4:2:0 | 190 to 240 fps | about 165 fps |

A frame takes about 6 ms at these sizes, of the 8.3 ms it has at 120 fps and the 4.2 ms at 240.
Smaller screens go higher: 1718x1304 reached 240 fps in AV1. HEVC 4:4:4 takes more, 8 ms a frame at
3440x1440, which leaves little margin at 120.
