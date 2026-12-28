# Architecture

qemu-dbus-webrtc runs on the host, next to QEMU. It attaches to running VMs through QMP and
QEMU's D-Bus display (`-display dbus`). It encodes the guest display on the host GPU and streams
it to clients over WebRTC.

The server does not manage the VM lifecycle. The VM manager (libvirt, plain QEMU or any other)
starts and stops VMs; its adapter tells the server which VMs it has, and starts one when a
client asks for it.

```mermaid
flowchart LR
    client["Browser or native client"]
    server["qemu-dbus-webrtc"]
    qemu["QEMU"]
    gpu["Host GPU (VA-API)"]
    agent["Guest agent (optional)"]
    client <-- "WebRTC: video, audio, data channels" --> server
    client <-- "WebSocket: signaling" --> server
    server <-- "D-Bus display, QMP" --> qemu
    server -- "frames to encode" --> gpu
    qemu <-- "D-Bus over a character device" --> agent
```

- [Goals](#goals)
- [Source layout](#source-layout)
- [VMs](#vms)
- [Sessions](#sessions)
- [Network](#network)
- [Connection broker](#connection-broker)
- [Video](#video)
- [Codecs](#codecs)
- [Audio](#audio)
- [Display and monitors](#display-and-monitors)
- [Control, shadowing and power](#control-shadowing-and-power)
- [Devices over data channels](#devices-over-data-channels)
- [Metrics](#metrics)

## Goals

- Hardware video encoding on the host (VA-API first: Intel and AMD GPUs, integrated ones
  included), so that one inexpensive GPU serves several consoles, with a CPU fallback.
- Standard WebRTC in any modern browser: no plugin, no client installation required.
- Independence from the VM manager: the server attaches to running VMs (QMP and D-Bus), and each
  VM manager plugs in through a small adapter that lists its VMs and starts them, so it works
  with libvirt, plain QEMU, or any other manager.

## Source layout

| Directory | Crate | Role |
|---|---|---|
| `crates/protocol` | `qdw-protocol` | The `.proto` files and the generated Rust types |
| `crates/qemu` | `qdw-qemu` | QEMU attachment: QMP, D-Bus display and audio, the guest agent |
| `crates/screen` | `qdw-screen` | Per-screen encoding on a dedicated thread, frame dropping |
| `crates/audio` | `qdw-audio` | Opus encoding of the guest audio, microphone decoding |
| `gpu-metrics` | `qdw-gpu-metrics` | The GPU metrics service, optional |
| `server` | `qemu-dbus-webrtc` | The server (modules below) |

The browser page is in [qdw-web](https://github.com/ameleo/qdw-web), a repository of its own:
the server embeds it through its Rust crate, and connection brokers written in Go through its Go
package, each from the version they depend on.

The server's modules:

| Module | Role |
|---|---|
| `vms` | VM managers' adapters, the static list, attaching to a VM, the display loop |
| `session` | HTTPS server and signaling, each viewer's peer connection, input, screen layout, sound |
| `guest` | Features that go through the guest agent: clipboard, consent; and USB devices, cameras and printers, through QEMU |
| `network` | STUN, TURN credentials, the shared UDP port |
| `host` | Accounts, the server's certificate, the connection broker and the host's attested certificate |
| `metrics` | The metrics and their `/metrics` endpoint |

The native client, [qdw-client](https://github.com/ameleo/qdw-client), lives in a separate
repository and implements the same protocol.

## VMs

### Discovery

One server handles all the VMs of its host. It finds them in two places:

| Provider | Finds |
|---|---|
| Adapters | The VMs each VM manager's adapter announces on the server's socket, by UUID and name, with their state, where their display is while they run, and what the adapter can do (start, reset, power off). The adapter tells of each change. See [docs/design/vm-adapters.md](docs/design/vm-adapters.md). |
| Static list | `[[vm]]` entries in the configuration |

```mermaid
sequenceDiagram
    participant A as Adapter
    participant S as Server
    participant M as VM manager
    A->>S: connect, Register(name)
    S->>A: ListVms()
    A-->>S: VMs (uuid, names, state, actions, display)
    M-->>A: a VM changed
    A->>S: VmChanged(vm)
    Note over S: a client asks for a VM that is off
    S->>A: Start(uuid)
    A->>M: start it
    A-->>S: started
    A->>S: VmChanged(vm, display)
    S->>S: attach to the display
```

libvirt's adapter ([adapters/libvirt](adapters/libvirt)) lists the domains with a D-Bus display
through libvirt-dbus, gives the bus of a running one's display from its live definition, and
follows libvirt's domain events.

The server looks a VM up only after the client has authenticated and announced the codecs it
decodes. The list of VMs is never disclosed to anyone else.

### Attachment

The server attaches to QEMU's D-Bus display, either on a bus the adapter names (libvirt's) or
peer-to-peer through the QMP socket it names. It receives:

- scanouts, as DMA-BUFs (`ScanoutDMABUF2`) or shared memory;
- the cursor;
- audio playback and recording.

It sends keyboard, mouse and clipboard events the same way.

## Sessions

### Client protocol

Messages between the server and its clients are Protocol Buffers, defined in
[`crates/protocol/proto/qdw.proto`](crates/protocol/proto/qdw.proto). Clients in any language
can generate their code from it. The browser page embeds a small hand-written codec for the few
messages it needs.

Signaling runs over a WebSocket. It carries the client's hello, the SDP offer and answer, and the
ICE candidates. The server makes the offer.

### Opening a session

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Server
    participant Q as QEMU
    C->>S: WebSocket to /vm/{uuid}/signal
    C->>S: Hello (user, password, codecs it decodes)
    Note over S: Check the password, then the account's access to the VM
    alt Refused
        S-->>C: Error, after 1 s
    else Accepted
        opt First client of this VM
            S->>Q: Attach (QMP, D-Bus display), check the VM's UUID
        end
        S->>C: Offer (SDP)
        C->>S: Answer (SDP)
        C->>S: ICE candidates
        S->>C: ICE candidates
        Note over C,S: ICE, then DTLS
        S->>C: Video and audio (RTP)
        C->>S: Input, clipboard, devices (data channels)
    end
```

The portal is `/portal/`: the VMs the signed-in user may open. A VM's console is
`/portal/desktop/<uuid>/` and its signaling endpoint is `/portal/desktop/<uuid>/signal`; the
native client's is `/vm/<uuid>/signal`, and `/vm/<uuid>/` leads to the console. The VM name can
replace the UUID. The pages are those of [qdw-web](https://github.com/ameleo/qdw-web), which a
connection broker serves too: the server answers the routes of its contract.

### Authentication

With `[auth] method = "password"` (the default), the hello carries a username and password. The
server checks them against the configured accounts (Argon2id hashes). It then checks that the
account may open the requested VM.

The portal signs in the same way, once (`POST /auth/login`), and keeps the session in a cookie
(`HttpOnly`, `Secure`, `SameSite=Strict`, a `__Host-` name): 256 random bits, of which the
server keeps only the SHA-256, in memory. A console opened from the portal sends a hello without
an account, and the cookie stands for it until the session ends. A sign-in or a sign-out from
another site, or from no page, is refused (`Origin`).

Both checks run before the server looks up, starts or attaches to the VM, whatever the VM
manager. This keeps the list of VMs hidden from unauthenticated clients. To avoid leaking
information:

- The server runs one hash check whatever the user, so timing reveals nothing.
- A wrong password is answered after one second.
- A VM the account may not open gets the same answer as a VM the host does not run.

This protects access to the server only. The guest still requires its own logon, and the server
never logs on to Windows. Client certificates and FIDO security keys are planned.

### Audit trail

The server records its users' sign-ins and sessions in the Linux audit trail, as sshd and login
record theirs (`host/audit.rs`). The messages follow libaudit's account messages: their fields
(`op`, `acct`, `exe`, `hostname`, `addr`, `terminal`, `res`) in its order and encoding. Every
record but `USER_AUTH` adds `vm` (the VM's name) and `uuid` (its UUID) after the account, both
defined by the audit field dictionary, `?` when unknown.

| Message | `op` | When |
|---|---|---|
| `USER_AUTH` | `password` | A password checked, accepted or refused |
| `USER_ACCT` (`res=failed`) | `vm` | A client refused a VM: one the host does not run, or its account does not name |
| | `shadow` | A client refused watching a session without the right to |
| | `consent` | A shadow client the guest's side did not let watch: no agent to ask, or its user said no, did not answer, or could not (nobody signed in, the session locked) |
| `USER_LOGIN` | `login`, `shadow` | A session starts: for a shadow client, once the guest's user agreed |
| `USER_LOGOUT` | `login`, `shadow` | The session ends, however it ends: a guard sends it when dropped |
| `USER_DEVICE` | `usb-attach` | A client's USB device attached to the VM, or refused (`res=failed`): `device` is what the client says of it (vendor and product ids, name), `resrc` the slot it took, `?` when none. For a camera or a printer, the ids are the emulated device's |
| | `usb-detach` | The device taken out: by the client, at the session's end, or when QEMU closed the slot. A camera kept in the guest after its session (see [Cameras](#cameras)) is taken out later, under the session that attached it, even if a later session of the same user took it back |

`USER_ACCT` comes after the sign-in when the server has accounts. A shadow client that leaves
before the guest's user answers is not refused: nothing is recorded. `vm` is the name the client
asked for, or QEMU's once the VM is attached (unless the VM has none: QEMU's default "QEMU
<version>" is not taken); `uuid` is known once the server looked the VM up, or when the client
asked for it by UUID.

One thread holds the audit socket (netlink) and sends the events in order, each acknowledged by
the kernel, so that no session waits for it: the kernel may hold a sender while its backlog is
full, up to its `backlog_wait_time` (60 s by default). Its queue holds 1024 events; past that,
events are dropped and counted, and the count is logged once there is room again. When the server
stops, the sessions still running end with its runtime, and it waits up to two seconds for the
queue to empty; a thread the kernel holds can still delay the process's exit. Each kind of
failure is logged once: no `CAP_AUDIT_WRITE` (`EPERM`), or another user namespace than the
host's (`ECONNREFUSED`, a container with its own). With audit off in the kernel, the kernel takes
the events and drops them.

Values are cut at 256 bytes: the account the client signed in with, which it chooses (libaudit
keeps 32 bytes, too few for an identity provider's), or the identity the broker gives
(`<issuer>|<subject>`); `?` without accounts. The address is the client's as the server sees it:
none behind a broker, the reverse proxy's behind one.

### Attaching and detaching

The server attaches to a VM when its first client connects, after checking the VM's UUID. It
detaches when the last client leaves. A VM without clients costs nothing.

| Event | The server detaches |
|---|---|
| The last client leaves on purpose (`Leave`) | after 5 s, enough to reload the page |
| The last client's connection is lost | after about a minute, so the client can reconnect |
| The VM stops (polled every second) | at once |
| The server shuts down | at once, after ending all sessions |

### Ending a session

The server always ends a session with a clean WebSocket close. Clients treat a clean close as a
deliberate end (the native client closes its windows), and a lost connection as a failure to
recover from. An `Ended` message gives the reason when there is one:

- another client took over the session;
- the server is shutting down (and may come back);
- the user stopped a shadow session (see [Shadowing](#shadowing-with-consent)).

Clients also close cleanly when they leave. A client that leaves on purpose (its disconnect
button, its window closed) sends `Leave` first. A session that ends without `Leave` is a lost
connection, which the client may restore.

The server pings each client's WebSocket every 30 s. Signaling stays silent for long stretches,
and a proxy, NAT or firewall on the way may drop a TCP connection it sees idle (nginx's stream
proxy does after ten minutes, by default).

## Network

### ICE

Each session offers:

- host candidates for its UDP sockets (one per host address, loopback excluded), with
  `public_address` added when set;
- the address a STUN server sees for each socket (server-reflexive, RFC 8489; Google's server by
  default, none with a connection broker unless `stun` names one);
- the STUN server, so the client can find its own reflexive address;
- the TURN relays of `[[turn]]` (RFC 8656), if any.

The client uses a relay only when no direct pair works. `?relay` in the page's address forces it.

### Sockets

| Setting | Sockets |
|---|---|
| none | Each session binds its own UDP sockets on random ports |
| `udp_ports = "40000-40099"` | Each session binds its own sockets in this range |
| `udp_port = 3478` | All sessions share the host's sockets on one port |

On the shared port, one task reads each socket and hands each datagram to its session
(`network/mux.rs`):

```mermaid
flowchart TD
    d["Datagram on the shared port"]
    d --> stun{"STUN?"}
    stun -- "Connectivity check" --> ufrag["Session that owns the receiver's username fragment"]
    stun -- "Response to a session's check" --> tx["Session that sent the transaction"]
    stun -- "no (DTLS, RTP)" --> addr["Session that claimed the client's address"]
```

Each session's username fragment is unique. A session claims a client address only once it
answers a valid check from that address (the check's integrity holds) or sends media to it. A
check alone never claims an address. This way, a client cannot take another client's datagrams by
naming that client's address in its answer.

### TURN

The server runs no relay and needs no TURN client: a relayed client's candidates are ordinary
remote candidates. Relay credentials are either fixed, or computed for each session from a
secret shared with the relay (the TURN REST API draft, as coturn's `use-auth-secret`). Computed
credentials are valid for a day.

## Connection broker

With `[broker]`, the host serves its VMs through the broker only, and opens no port. The
configuration refuses anything that would open its own pages (`[auth]`, `[[account]]`,
`[listen]`'s address and certificate) or add a relay of its own (`[[turn]]`).

The host keeps a gRPC connection to the broker, in mutual TLS
([`broker.proto`](crates/protocol/proto/broker.proto)):

- **Certificate:** issued by the broker's ACME server. The key lives in the host's TPM, proven by
  `device-attest-01`. The host renews it two thirds of the way through its validity, beside the
  connection, and tries again until it succeeds. It connects again with the new one once it
  relays no session, or 5 minutes before the old one ends: the broker ends a host's sessions with
  its connection. The TPM's attestation key has a certificate too, renewed the same way.
- **Reconnection:** when the connection drops, the host retries after 1 s, doubling up to 30 s until
  a connection holds for 30 s.

```mermaid
sequenceDiagram
    participant U as User's client
    participant B as Broker
    participant H as Host
    participant Q as QEMU
    H->>B: Control stream: Hello, Inventory
    loop Every 5 s, when the VMs change
        H->>B: Inventory
    end
    opt The broker reads the host's metrics
        B->>H: MetricsRequest
        H->>B: Metrics (OpenMetrics text)
    end
    U->>B: Sign in, open a VM
    Note over B: Authenticate the user, check access
    B->>H: Connect (VM, view-only, rights, exchanges)
    H->>B: Relay stream
    H->>Q: Attach, if first client
    U-)H: Signaling, relayed by the broker over Relay
    U-)H: Media, direct or through a TURN relay
    H->>B: Relay: Close (WebSocket status)
    B-->>H: End of the Relay call
```

For each `Connect`, the host calls `Relay`. The broker carries the user's signaling messages over
it, as a WebSocket would. The host serves the user as one of its own clients and trusts the
broker's authorization (`session::Admission::Broker`): the user may open only the VM that `Connect`
names, view-only when it says so.

`Connect` may also say what the session exchanges between the client and the VM: the clipboard's
text and images, and its files, each way; printing; scanning; USB devices (none, security keys
only, all); cameras; the microphone. What it leaves out is refused, and without `exchanges` the
VM's definition alone decides. The host enforces it and the offer tells the client, which shows
only what is allowed:

- **Clipboard:** what is refused is neither announced to the other side nor read from it. A copy
  the guest may not get also takes back the client's previous one.
- **Printing and scanning:** without scanning, a printer comes without its scanner. Without
  printing, a printer with its scanner still shows in the guest, but the server refuses its jobs
  (`client-error-not-authorized`); one without a scanner is refused.
- **USB devices, cameras:** refused when the client announces them, and recorded as refused in the
  audit trail. A camera kept from the user's previous session is unplugged.
- **Microphone:** the client is never asked for it, and what it sends is dropped.

The VM's definition stays the limit: these rights only take away from it. A VM without `usb-redir`
slots takes no USB device, camera, printer nor scanner, and one without the guest agent's channel
copies nothing, whatever the broker allows. To shut an exchange for good, leave its device out of
the definition: neither the broker nor the server can then open it.

The host says in its `Hello` that it enforces them (`enforces_exchanges`), as an older host would
ignore them.

The host ends a relayed session with a `Close` that carries the WebSocket status. It then waits
for the broker to end the call: dropping the call would cancel the stream and lose the last
messages. Without accounts or a certificate, a host with a broker serves no page itself.

## Video

### Encoding

The crates of [qdw-video](https://github.com/ameleo/qdw-video), a repository of their own, encode
without a media framework, one crate per backend:

- **GPU:** VA-API, in AV1, HEVC or VP9 (`qdw-video-vaapi`).
- **CPU:** libvpx, in VP9, for hosts without a GPU encoder (`qdw-video-software`).

On the GPU, the guest framebuffer is a DMA-BUF, linear or tiled. The encoder imports it as a VA
surface and converts it to YUV in place. With virgl, the framebuffer lives in GPU memory, which the
CPU could only read at one or two frames per second. A framebuffer in memory shared with QEMU is
uploaded to the GPU first.

`qdw-video` writes the AV1 and HEVC headers itself (the VP9 driver writes its own). As a result,
keyframe requests and bitrate changes apply on the next frame, and the streams signal their color
description. Each screen runs at up to `[video] framerate` frames a second (60 by default, 240
at most), on a fixed grid of the frame interval: an update that comes before the next slot waits
for it, so a late timer does not push the following slots back. The encoders measure the guest's
frame rate and spread the bitrate over it.

### One encoder per screen

Each screen has one encoder, whatever the number of viewers. Each viewer has its own session,
fed with the encoded frames of the screens it watches, shared without copying. A viewer that
loses a frame requests a keyframe (PLI), which is forwarded to the encoder.

A client whose window is hidden pauses its video (`VideoPause` on the `control` data channel).
It is removed from the screen's viewers, and a screen without viewers is not encoded. Audio
continues. On resume, a keyframe restores the picture at once.

### Transport and bitrate

The transport is [str0m](https://github.com/algesten/str0m), a Rust WebRTC implementation
(`session/peer.rs`). Each session has a task that owns the str0m state and its UDP sockets.
str0m packetizes the frames, paces them, handles retransmissions (NACK, RTX) and runs the SCTP
data channels.

Bandwidth estimation runs on the server, whatever the client. Each connection estimates its
bandwidth with str0m's Google Congestion Control (GCC), from the client's transport-wide
congestion control feedback. GCC also paces the packets and probes up to the maximum bitrate.

| Parameter | Value |
|---|---|
| Video bitrate | 85 % of the controlling client's estimate, minus the audio |
| Minimum | 4 Mbit/s |
| Start | 10 Mbit/s |
| Maximum | 30 Mbit/s (`--bitrate`); on the host's own networks, the codec's highest level |

A client is on the host's own networks when its media do not go through a relay and its
address is in the network of one of the host's interfaces: the same IPv4 subnet or IPv6
prefix, whatever the kind of its ICE candidate (a client of the host's /64 often comes with a
global IPv6 address, or as a peer reflexive candidate). There the estimate may go up to the
codec's highest level in the Main tier: 160 Mbit/s in AV1, 240 Mbit/s in HEVC, 480 Mbit/s in
HEVC 4:4:4, and 480 Mbit/s in VP9, whose streams say no level (the WebM project's level 6.2,
a convention). The encoders open with that
bound, so the streams' level allows it. The session takes the bound of its path from the first
statistics on (every 5 s), and the maximum until then; a client on another site, even at a
private address, keeps the maximum, as nothing tells its link's capacity.

The bitrate is shared by all viewers. When an encoder runs ahead of its bitrate, a leaky-bucket
frame dropper skips frames rather than letting the sender's queue grow. Bitrate changes apply on
the next frame, without a keyframe.

The data channels share one SCTP association, which GCC does not count and str0m does not pace
(`session/priority.rs`). So that a transfer does not delay the user's input:

- the `pointer`, `control`, `input` and `camera` channels go first, as soon as the association
  takes them;
- the `clipboard`, `ipp` and `usb` channels follow in turn, only while the association holds
  less than what it drains in 40 ms, between 64 KiB and 1 MiB;
- the clipboard's own messages (a copy, a paste request, a lock) go ahead of the data queued
  on its channel, after the user's channels: a paste request the guest waits on does not wait
  behind a large copy.

The drain is what the client acknowledges, measured over 50 ms while a transfer waits for room
and averaged over a few measurements. The 40 ms are a target, not a bound: a message of the
user's channels may find the limit plus one bulk message (about 64 KiB) ahead of it, and the
limit follows a change of the link a few measurements late. Below some 13 Mbit/s acknowledged
(64 KiB in 40 ms) the floor holds, as before: up to some 128 KiB ahead, half a second at
2 Mbit/s. With a fixed 64 KiB, a client acknowledging in bursts every few milliseconds held a
copy to a USB disk near 12 MB/s on a LAN; with the drain, it went at 16.7 MB/s, against 17.3
MB/s with 1 MiB (measured). Past that limit, SCTP's own congestion control paces a transfer. A
transfer is not held to the bandwidth
estimate: on a still screen the estimate falls to its floor at the first delay increase, as it
is cut to 0.85 times the media's received rate, and stays there.

Each client receives on the `control` channel:

- its own bandwidth estimate;
- once per second, each screen's encoding latency on the server (`EncodeLatency`), from which the
  client computes the guest-to-display latency.

### Clients

There are two clients and one protocol: the browser page, and a native client based on
libwebrtc, the WebRTC engine of Chromium and Safari. Both share the same transport behavior
(congestion control feedback, retransmission, jitter buffer, SCTP data channels), so a problem
seen with one is seen with the other.

Decoding is where clients differ. The native client brings its own decoders and supports formats
browsers may not, such as VP9 4:4:4. The codec is negotiated in SDP, from the best one the client
supports down to VP9 4:2:0, which all current browsers decode.

## Codecs

| Codec | Chroma | Royalties | Use |
|---|---|---|---|
| AV1 | 4:2:0 | royalty-free license | Default: most efficient at low bitrates |
| VP9 | 4:4:4 (profile 1) or 4:2:0 (profile 0) | royalty-free license | 4:4:4 for sharp text when bandwidth allows; 4:2:0 as the fallback all browsers decode |
| HEVC (H.265) | 4:4:4 or 4:2:0 | patent pools | Optional, disabled by default |

H.264 is not offered: the project targets current hardware, which the royalty-free codecs cover.

### Why 4:4:4

4:2:0 subsampling keeps the luma at full resolution but halves the chroma resolution.
Black-on-white text stays sharp, but colored text and thin colored lines blur.

Measured on an Intel Arc A380 with a scrolling code editor at fixed quantizers:

- the chroma PSNR of every 4:2:0 codec plateaus around 43 dB, whatever the bitrate, while 4:4:4
  keeps improving;
- at low bitrates, AV1 4:2:0 needs about 20 % fewer bits than VP9 4:4:4 for the same RGB quality.

Hence AV1 when bandwidth is scarce, and VP9 4:4:4 above that. Full chroma uses the codec's own
4:4:4 profile, encoded in hardware. Intel GPUs encode VP9 profile 1, but AV1 in 4:2:0 only.

### Color

RGB is converted to YUV with the BT.601 matrix in limited range, which decoders assume when a
stream does not say otherwise. The AV1 and HEVC streams signal it, with BT.709 primaries and the
sRGB transfer function (the desktop's). So does libvpx's VP9. Intel's VA driver leaves the color
space of its VP9 streams unspecified (measured on the A380), which decoders treat as BT.601.

### Patent royalties

> AV1 and VP9 come with royalty-free patent licenses (from the Alliance for Open Media and
> Google). Third-party pools also claim patents on them, mostly targeting device makers. HEVC is
> covered by patents licensed through patent pools, whose terms can apply to streaming services.
> HEVC is therefore disabled by default, and enabling it is the deployer's decision.
>
> This project does not encode pictures itself. The host GPU's hardware encoder does, through
> VA-API (the project writes the AV1 and HEVC headers that describe the stream), or libvpx for
> VP9 on the CPU. Decoding happens in the user's browser or operating system. Whether a
> deployment needs a patent license depends on its use and jurisdiction. This is not legal
> advice.

## Audio

### Playback

Guest audio is encoded once for all viewers:

| Parameter | Value |
|---|---|
| Codec | Opus, with libopus, on a dedicated thread |
| Bitrate | 128 kbit/s |
| Frames | 10 ms |
| Format | 48 kHz stereo (rubato resamples other rates) |
| Buffer | 20 ms, to absorb QEMU's jitter |

The encoder emits a frame every 10 ms and fills gaps with silence. A WebRTC sender needs audio
flowing before it can make its offer. Frames are timestamped by sample count rather than on
arrival, and these timestamps become the RTP timestamps the receiver uses to place the samples.

Audio shares the screens' media stream (msid), so the client keeps it in sync with the video, as
video calls in the guest require.

Browsers only play audio after a user interaction. The page starts muted and unmutes on the first
click or key press.

### Microphone

The client's microphone comes back on the bidirectional audio track. The server decodes it and
feeds the guest's microphone through QEMU (`AudioInListener`). QEMU reads the samples from its
main loop and waits for them, so the server keeps them ready in the guest's format. It buffers at
most 100 ms to bound the delay. One viewer speaks at a time: the one sending audio, until it has
been silent for one second.

The client opens its microphone only while the guest records:

1. QEMU reports when a guest application opens or closes the microphone (`SetEnabled`).
2. The server tells the user's client (`Microphone` on the `control` channel). It waits two
   seconds before reporting a stop, since applications often close and reopen the microphone
   within moments.
3. The audio track stays negotiated throughout.

In the browser page, a button grants microphone access (browsers require a click and a
permission).

## Display and monitors

### Resolution

The guest resolution follows the user's window:

1. Once the window size has been stable for 300 ms, the server requests it from the guest
   (`UIInfo.Apply`, or `SetUIInfo` on a QEMU without it), rounded to even values between 200
   and 8192 pixels. With `UIInfo.Apply`, it also asks for a refresh rate of `[video] framerate`
   Hz, which QEMU puts in the screen's EDID: the guest then draws as often as the video is
   encoded.
2. A request sent while the guest boots is lost, because its display driver restores the mode
   Windows remembered. If the guest still shows another size 3 s later, the server requests it
   again, up to three times.

The guest keeps the resolution after the user leaves. Each guest screen gets the physical size
of 96 dpi at its resolution, whatever the user's monitor. Windows then stays at 100 % scale, and
only the client scales.

### Several monitors

The native client supports several monitors. It sends its monitor layout with each monitor's
position. The guest gets one screen per monitor, in order, at its size and position (with
offsets), and its other screens are disabled. The guest desktop mirrors the client's layout,
and the pointer moves between screens as on the client.

Each guest screen (one graphic console per head, up to four) has its own encoder and video track.
All tracks share the same payload type and are told apart by their mid. The offer lists the
screens first, in order.

The bitrate is shared between the screens the guest enables and the client displays:

- a screen without guest updates for 2 s keeps 500 kbit/s;
- active screens share the rest in proportion to their area;
- when no screen is active, all screens share it by area.

A screen outside the client's layout is not encoded, even if the guest keeps it enabled (Windows'
viogpu driver ignores disabled screens). It resumes with a keyframe when the client displays it
again.

### Pointer

The pointer goes through QEMU's tablet, with or without the guest agent. With QEMU's
`SetAbsPositionIn` (patch 0005 in `packaging/qemu`), the server places it over the guest's whole
desktop, whose layout it learns from where the guest draws its pointer; without it, the tablet
serves the first screen only. The wheel goes in whole notches. See `docs/guests.md`.

The cursor is not part of the video: virtio-gpu renders it on its own plane. The server sends its
shape, with its screen, to the client, which draws it as its own cursor on that screen only. The
cursor therefore moves without the video's latency.

The browser page displays the first screen. In browsers with the Window Management API (Chrome,
Edge), it can show each screen in its own window on its own monitor.

## Control, shadowing and power

### One controlling client

One client controls the session at a time, as with RDP. Its keyboard and pointer, clipboard,
microphone and printers are connected to the guest, and the guest resolution follows its
window. A new client takes over the session, and the previous one is ended with a reason.

### When the user leaves

When the user leaves, the server tells the guest agent (`Agent1.Reset`). The agent releases what
the client brought (the clipboard) and locks the guest's session if a user
is logged on. Whether and how to lock is the agent's decision, not the server's. Without an
agent, nothing happens.

| Event | The guest is told |
|---|---|
| The client sends `Leave` | at once |
| The server stops | at once |
| The connection is lost | after a minute, unless a client took the session meanwhile |
| Another client takes over | no |
| The VM stops | no |

Telling the guest and a client taking the session run one at a time. A `Reset` therefore never
releases what a client that just took the session brought.

The server cannot tell one person from another. Someone who takes the session within the minute
after a lost connection finds it as the last user left it, as after a takeover.

### Shadowing with consent

Someone else may watch the session (a shadow client, `shadow` in its hello), and control it
alongside the user. This needs:

- the right to shadow: an account's `shadow = true`, or the broker's `Connect.may_shadow`;
- the consent of the user signed in to the guest, given on their own desktop.

The server asks through the guest agent (`fr.ameleo.Agent.Consent1`) and never decides for the
user. Nothing the console's client says stands for that user: the person connected may not be the
one signed in, and the page is the most exposed part.

```mermaid
sequenceDiagram
    participant Sh as Shadow client
    participant S as Server
    participant A as Guest agent
    actor U as User in the guest
    Sh->>S: Hello with shadow
    S->>A: Ask for consent
    S->>Sh: Waiting
    A->>U: Request (defaults to no, expires after 30 s)
    alt User agrees
        U->>A: Yes
        A->>S: Granted
        S->>Sh: Video and audio
        opt Control
            Sh->>S: ControlRequest
            S->>A: Ask for control
            A->>U: Request
            U->>A: Answer
            A->>S: Answer
            S->>Sh: Control (granted or refused)
        end
    else User refuses, nobody signed in, session locked, or no agent
        S->>Sh: Error, refused
    end
```

Nothing of the guest reaches the shadow client before the user agrees. With control granted, its
keyboard and pointer act in the guest alongside the user's. It never gets the clipboard, printers,
cameras or USB devices.

While consent lasts, the agent shows who watches or controls, with a way to stop. Consent ends
when the user stops it, the session locks, or the signed-in user changes. The server then ends
the shadow session (`Ended` with `CONSENT_STOPPED`) or takes control back.

Shadow clients are unlimited in number and independent of the user's session: a takeover or the
user leaving does not end them.

### Power

A user may reset a VM whose guest no longer answers, from the toolbar's power menu. This needs an
account's `power = true`, or the broker's `Connect.power`. Shadow clients and servers without
accounts never get it.

The console offers no gentler action. A guest that answers restarts or shuts down from its own
menu. A gentler action would also depend on the guest following a request: the ACPI power button
(which Windows' power settings may ignore) or the QEMU guest agent.

The server asks the VM's manager:

- its adapter, when the adapter can reset it;
- otherwise QEMU's QMP socket (`system_reset`), when the server attaches through it.

A VM on a D-Bus bus whose adapter cannot reset it cannot be reset.

The offer lists the actions the user may ask for (`power_actions`). The client asks for one
(`Power`). The server accepts it only if listed, and answers once the manager acted or failed
(`PowerDone`). The reason for a failure goes only to the server's log, as it may name the host's
paths.

## Devices over data channels

WebRTC carries video and audio natively, including the browser's camera and microphone
(`getUserMedia`). Everything else goes on reliable, ordered data channels, one per function.

Most channels carry a project format modeled on the matching Remote Desktop Protocol channel,
whose semantics are specified and proven in production. Only RDP channels without a patent listed
in Microsoft's Open Specifications patent map serve as models. For that reason, touch input does
not use MS-RDPEI, which has a listed patent.

| Function | Format | Data channel | Browser | Native client |
|---|---|---|---|---|
| Keyboard, mouse | project format, modeled on RDP | `input` | yes | yes |
| Cursor shape | project format | `pointer` | yes | yes |
| Monitor layout, resize | project format, modeled on MS-RDPEDISP | `control` | one monitor | several |
| Clipboard | project format, modeled on MS-RDPECLIP | `clipboard` | text, images | full, files included |
| Cameras | project format, modeled on MS-RDPECAM; video on WebRTC tracks | `camera` | yes | full |
| USB | usbredir, to QEMU's `usb-redir` | `usb` | no | yes |
| Printers, scanners | IPP and eSCL, relayed to an IPP-over-USB printer and scanner in a `usb-redir` slot | `ipp` | no | yes |

There is no drive redirection: a client drive open to every guest application would let malware
spread too easily between the client and the guest.

The clipboard needs the optional guest agent, which provides what QEMU alone cannot. It speaks
D-Bus over a QEMU character device, and its contract is defined in
[qdw-agent-protocol](crates/agent-protocol).

### Keyboard and mouse

Input follows RDP:

- Keys are sent as scancodes, by position, and the guest applies its own layout.
- Lock key state is synchronized when the client gains focus.
- All pressed keys are released when the client loses focus, and by the server when a viewer
  disconnects.
- Wheel movement is counted in 1/120 of a notch.

### Clipboard

The clipboard follows RDP's model. Whoever copied last owns the clipboard and announces the
formats it holds. The data move only on paste. In the guest, the guest agent owns the clipboard.

A browser page cannot watch the local clipboard. It reads it when it gains focus, and offers it
to the guest if it changed. Browsers only expose the clipboard to pages served over HTTPS, which
the server always uses.

### Cameras

Cameras do not go through the guest agent: each one is a USB webcam (UVC 1.5) that the server
emulates in one of the VM's `usb-redir` slots, so the guest uses its own UVC driver (usbvideo.sys,
uvcvideo).

1. The client announces its cameras with their H.264 formats and controls (numbered as in
   MS-RDPECAM).
2. The server plugs a UVC camera for each one into a free slot, with the client's sizes and
   controls, and tells the client whether it could (`CameraAdded`).
3. When a guest application opens a camera, the server tells the client which track and format
   to use.
4. The client sends H.264 on a WebRTC track. In the H.264 format, the server relays it as
   received. In the NV12 format, which most applications take, it decodes it on the GPU; a
   host whose GPU does not decode H.264 offers H.264 alone.
5. A control changed in the guest goes to the client, and the value the camera took comes back.

A camera whose client went away stays in the guest for 30 seconds: an application that uses it
sees a pause rather than an unplugged camera if the same user comes back with it.

The offer reserves four receive-only H.264 tracks for cameras, which the client turns to send in
its answer. A camera opened while four others stream waits its turn for a track. The client keeps
the camera resolution from the first frame. Otherwise WebRTC would lower it while its bandwidth
estimate ramps up, and the guest decoder, set up for the announced format, would reject the
stream.

### USB

USB devices do not go through the guest agent. QEMU's `usb-redir` device puts the client's device
itself on the guest's USB bus, so the guest uses its own drivers, from the logon screen on. The
server relays the usbredir protocol between a data channel and a QEMU character device, and reads
none of it, except in a session limited to security keys (below).

Browsers cannot do it: WebUSB blocks most device classes, security keys included. USB
redirection therefore needs the native client.

USB redirection exists for what the other channels do not cover, first of all security keys
(FIDO2, with their smart card and OTP functions). Smart cards go the same way, in a USB reader
(the reader of a laptop is a USB device too): there is no separate smart card channel. QEMU's
emulated `usb-ccid` reader would only relay the card, without the key's FIDO2 and OTP functions,
through a second protocol (VSCard) and its own client code. Each USB transfer crosses the network, so a
device that makes many small ones works only on a link with a low latency.

A VM has a fixed number of USB slots: `usb-redir` devices whose character device is on the
D-Bus display, named `org.qemu.usbredir` (see [USB devices](docs/guests.md#usb-devices)). A slot
stays out of the guest's sight until it opens. Whether a VM's users attach USB devices, and which,
is for the VM's definition to say (its slots, and a `<redirfilter>`), not for the server's
configuration. A broker can allow less for a session, never more: no device, or security keys only.
Inside the guest, its own policies apply to these devices as to any USB device: device
installation restrictions, removable storage access, BitLocker To Go.

The offer tells the client how many devices it may attach (`usb_slots`): none for a shadow client
or a VM without slots. The client offers a device (`UsbAttach`), the server opens a free slot (D-Bus `Register` with one end of a socket
pair) and relays the bytes both ways (`UsbData`), in order, in pieces of at most 60 KiB. The client
is the usbredir usb-host, QEMU the usb-guest. Closing the server's end of the socket takes the
device out of the guest and frees the slot: when the client takes the device back (`UsbDetach`),
when its session ends or another client takes it over. A slot that closes on QEMU's side is told
to the client (`UsbDetached`).

No byte is dropped, which would break the stream, and neither way holds more than a budget of
a device's bytes. What QEMU writes waits for the client's connection to take it: past 1 MiB
waiting, the server stops reading the slot, and QEMU waits in turn. What the client sends cannot
wait without holding up its other channels: past 4 MiB waiting for QEMU, the server takes the
device out and tells the client (`UsbDetached`).

The vendor and product ids in `UsbAttach` are the client's word, kept in the audit trail
(`USER_DEVICE`, `op=usb-attach` and `op=usb-detach`) and the logs. What the guest may take is
decided by QEMU's usb-redir filter, which reads the device's own descriptors.

In a session limited to security keys, the server follows the client's usbredir packets and
checks the interfaces the device declares, before QEMU gets them and each time they change: HID
and smart card only, with at least one smart card interface or one HID interface without subclass
nor protocol, as FIDO's is. Any other device is taken out (`UsbDetached`). It relies on what the
client says of the device: it stops a USB stick shared from an ordinary client, not a modified
client that disguises one. A few keyboards and mice have such a HID interface too, and pass.

### Printers and scanners

Printers do not go through the guest agent either. The server shows each printer the client
chose as an IPP-over-USB printer (USB Print Interface Class IPP Protocol Specification 1.0) in
one of the VM's `usb-redir` slots, and relays the guest's IPP requests to the real printer
through the client. The guest installs it with its own driverless support: Windows' Microsoft
IPP Class Driver, Linux's ipp-usb and CUPS. Jobs reach the printer in a format the guest chose
among those the printer lists, untouched. A printer announced with its scanner also shows as a
scanner on the same device: the server relays the guest's eSCL requests to the scanner through
the client, and streams the pages back at the guest's pace. Windows adds it with its Microsoft
eSCL Class Driver, Linux with ipp-usb and SANE. See
[IPP printers](docs/design/ipp-printers.md).

## Metrics

The server counts its metrics all the time, at the cost of a few atomic operations, and serves
them at `/metrics` only with `[metrics] listen`. The endpoint is a separate plain HTTP listener,
apart from the HTTPS pages, so it also works behind a broker. A broker can also ask for the
same text over the host's control stream (`MetricsRequest`, answered by `Metrics`), for a host
that has no inbound port; the host answers from a task of its own, so that a slow broker never
holds its control loop, and one request at a time, each answer given 10 s to be sent, so that a
broker asking faster than its stream drains cannot pile up answers on the host. The OpenMetrics text comes from
`prometheus-client`, the Prometheus project's Rust client. The list of metrics is in
[docs/configuration.md](docs/configuration.md#metrics).

| Source | Metrics | Updated |
|---|---|---|
| A guard held while the thing lasts: raised when made, lowered when dropped | VMs attached, sessions by role, media paths by kind, broker connection, guest agent | at once |
| The sign-in and the shared UDP port | Refused sign-ins, wait for a password check, unrouted datagrams | at once |
| The encoders' rate reports | Per screen: guest updates, frames encoded and dropped, bytes, encoding time | every 5 s |
| str0m's statistics of each session | Bytes sent and received, NACKs, PLIs, round-trip time, bandwidth estimate | every 5 s |
| `qdw-gpu-metrics`, if it runs | Each GPU's engines, memory, frequency, temperature, fans, energy | when scraped |

The kernel tells how busy a GPU is, and how much of its memory is in use, only to a process with
`CAP_PERFMON`. The server faces the network, so it does not have it: `qdw-gpu-metrics`, a service
of its own, does. On each connection to its Unix socket, it writes its metrics and closes; it
reads nothing. The server connects when it is scraped, checks that the answer holds
`qdw_gpu_*` metrics only and is whole, and puts it with its own text. An answer that fails or
takes more than 2 s is left out, and the server's metrics are served without it.

str0m reports totals since the session started. The server keeps each session's last totals and
adds the difference to the host's counters, so the counters survive the sessions.

When the server detaches from a VM, the end of its display loop removes the VM's series: the
per-screen counters and its guest agent's gauge. Each attachment claims the VM's series when it
starts, and removes them only if they are still its own: a VM attached again before its former
display loop ended (the loop finishes its encoders after the VM stopped) keeps the new
attachment's series.

Every `role` and `path` label exists from the start, at 0, so that a query or an alert finds a
value before the first session.
