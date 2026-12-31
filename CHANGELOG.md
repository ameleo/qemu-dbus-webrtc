# Changelog

What each release brings. The packages are on the
[releases page](https://github.com/ameleo/qemu-dbus-webrtc/releases).

## Unreleased

### Fixed

- **No picture from a VM whose screen is tiled.** With Venus (`venus=true` on the virtio GPU), a
  Linux guest's framebuffer can come in one of the GPU's tiled layouts: the server refused it, and
  the client's screen stayed black. The GPU encoder now reads it where it is.
- **The pointer was off at first with a second monitor at the left.** The server took the guest's
  screens to be side by side in order, and corrected it after a few moves. It now starts from the
  places of the user's monitors.
- **The desktop stayed visible once the guest had turned its screen off.** The client kept the last
  picture it got. The server now sends a black one when a screen has been off for half a second.

## 0.13.0 — 2026-12-27

A broker can limit what each session exchanges with its VM. Hosts that use the libvirt adapter
should update: a local user could cut it off.

### Added

- **A broker can limit what a session exchanges** between the client and the VM: the clipboard and
  its files, each way, printing, scanning, USB devices (none, security keys only, all), cameras
  and the microphone. The host enforces it and tells the client. Nothing changes with a broker
  that does not send these rights, nor without a broker. See
  [ARCHITECTURE.md](ARCHITECTURE.md#connection-broker).

### Security

- **The HTTPS server chooses the cipher suite**, AES-256-GCM first, instead of following the
  client's order, and resumes no TLS session: every connection makes a new key exchange.
- **Browsers keep to HTTPS.** Every answer of a server reached directly carries
  `Strict-Transport-Security`, for a year. Browsers apply it to every port of the server's name,
  and then refuse to pass a certificate error: see [deployment.md](docs/deployment.md).
- **A local user of the host could cut the libvirt adapter off from the system bus** with a single
  message ([RUSTSEC-2026-0724](https://rustsec.org/advisories/RUSTSEC-2026-0724), in zbus).
  serde_json, url and curve25519-dalek also move to versions without known vulnerabilities.

## 0.12.2 — 2026-12-27

The packaged service is more confined, and what a release holds can be checked. The server itself
does not change.

### Added

- **Signed packages.** The RPMs are signed, and the release carries the public key.
  [deployment.md](docs/deployment.md) says how to check them.
- **Provenance and SBOMs.** GitHub attests which workflow and commit built each package, and each
  release lists its programs' Rust dependencies (CycloneDX).

### Security

- **No core dump of the service is kept.** When the service crashed, systemd could keep a copy of
  its memory, which can hold passwords, keys and pictures of the users' screens. Delete those of
  earlier versions, if any, from `/var/lib/systemd/coredump`.
- **The service opens the GPUs and the TPM only.** Its unit refuses the host's other devices, and
  hides the other accounts' processes from it.

### Changed

- A `[broker] tpm` that names another device than `/dev/tpmrm0` now needs a drop-in of the unit
  with its `DeviceAllow=`.

### Documentation

- What a guest reaches through QEMU's user-mode network, `SocketBindDeny=tcp` for hosts behind a
  broker, and a longer security standards page.

## 0.12.1 — 2026-12-24

What a client's camera can make the server decode is now bounded. Hosts that offer cameras should
update.

### Security

- **A client's camera can no longer fill the server's memory.** The server decodes the camera's
  H.264 for the guest's NV12 format. A signed-in client could send one message of a few
  kilobytes that decodes to hundreds of pictures, all held at once: 3.3 kB took 910 MiB. The
  decoder (qdw-video 0.4.1) now takes one picture per access unit, and bounds its slices and its
  parameter sets.
- **A camera's stream can no longer change its format or its parameter sets behind the checks.**
  Such a stream could hand the GPU's driver a slice past the end of its picture, or pictures in
  a format the decoder was not set up for.

### Fixed

- **Some cameras' pictures come out without delay.** A stream that never reorders its pictures but
  does not say so outright was held back by up to 16 pictures.
- **A camera that changes its crop in mid-stream** no longer has its last pictures before the
  change cut to the new size.

## 0.12.0 — 2026-12-24

A review of the whole server: what clients, guests and unauthenticated connections can make it
hold is now bounded, and a host's certificate is renewed without ending sessions. An optional
service gives the GPU's metrics, clients on the host's own network get a higher bitrate, and
`--record` is removed.

### Added

- **A VM can have a label, shown rather than its name.** An adapter may give each VM a `label`,
  which the portal shows and the broker's inventory carries (`Vm.label`); it is never used to
  find the VM, which goes by its UUID. libvirt's adapter takes the domain's `<title>`: under
  OpenNebula, whose domains are named `one-<ID>`, that is the VM's own name.
- **GPU metrics, from an optional service.** `qdw-gpu-metrics` (package
  `qemu-dbus-webrtc-gpu-metrics`) reads the whole GPU's activity, the guests' rendering
  included: each engine's busy time, the memory in use, frequency, temperature, fans and
  energy. It holds the capability this takes (`CAP_PERFMON`), so that the server does not, and
  opens no port: the server adds the `qdw_gpu_*` metrics to its own, on `/metrics` and through
  the broker. The engines, the memory and the frequency are for Intel GPUs on the i915 driver.

### Changed

- **A client on the host's own network goes up to the codec's highest level.** `[bitrate] max`
  now bounds the clients off the host's networks only. A client whose media do not go through
  a relay, at an address in the network of one of the host's interfaces (same IPv4 subnet or
  IPv6 prefix), may go up to 160 Mbit/s in AV1, 240 Mbit/s in HEVC, 480 Mbit/s in HEVC 4:4:4
  or VP9. The AV1 and HEVC streams therefore say the codec's highest level, which a decoder
  must take: the native Windows client and Chrome's web client decode them; other decoders
  are UNTESTED.

### Removed

- **`--record` and `[video] record`.** They wrote each screen's video to a file, a development
  aid that recorded the user's screen without telling them. A command line or a configuration
  that still has one is refused at start: remove it.

### Fixed

- **A print request or answer with a value that no longer fits is refused.** Rewritten for the
  printer or the guest, a value over 65,535 bytes had a wrong length, which garbled the rest.
- **Signing out of the portal ends its consoles.** Those already open stayed so until the session's
  lifetime was over. A console signed in with its own user and password is not affected.
- **A name that several VMs share no longer tells their UUIDs to a user who may not open them.**
  The refusal listed them before the user's rights were checked.
- **`[auth] method = "none"` with a user or a password is refused at start**, as is an account
  whose password hash is not a whole Argon2 one. The first ignored them and let anyone in; no
  password opened the second.
- **A camera opened while four others stream starts once one of them stops.** It never did, until
  the guest's application opened it again.
- **The cameras are in the audit trail**, as the other USB devices and the printers are.
- **The server no longer crashes as it stops while a camera is redirected.** It exited while the
  camera's decoder was still closing the GPU's driver. It now waits for the decoder.
- **The guest reaches the client's scanner only, not the rest of its web server.** A request to
  `/eSCL/../` went to the client, whose HTTP library may resolve it to any page of the printer,
  its settings included. Such a path is now answered 404.
- **A client's camera can no longer take the host's GPU memory.** The decoder took the picture
  size that the H.264 stream announces. One with a side over 1920 pixels is now
  refused.
- **A camera no longer stays frozen when a keyframe request is lost.** It was made once. It is now
  made again every second until a keyframe comes.
- **A frozen guest no longer freezes the session at each copy on the client.** The session waited
  up to a minute for the guest's agent to answer. What the agent is told now waits apart, in
  order.
- **Copying something else on the client no longer spoils the files the guest is pasting.** The
  guest's next reads were taken for files of the new list: the paste failed, or got another
  file's content. The files the guest locked now stay those of their own list, and a read
  without a lock is refused once the client copied something else.
- **The connections of direct access are bounded.** The server holds at most 512, 256 from one
  address or IPv6 /48, and closes one that sends no request within 10 seconds, or, in HTTP/1,
  none for 30 seconds after the last. `qdw_connections_refused_total` counts those closed as they came.
- **Failed sign-ins under made-up names no longer reset another user's wait.** The server follows
  10,000 names, and forgot the oldest, accounts included. It now keeps the accounts' failures.
- **A client that stops taking its messages no longer has the server hold them without limit.**
  Its session now ends once 65,536 of them, or 64 MiB, wait.
- **Listing the VMs no longer takes the display from the session of a VM given by its QMP socket.**
  Under a broker, or while a portal page is open, the server lists its VMs every 5 seconds. It
  read such a VM's UUID by attaching to its display, and QEMU keeps one such client only: the
  session lost the screen, the keyboard and the mouse. The UUID and the name are now read over
  QMP. libvirt's VMs were not concerned; an adapter's VM with a QMP display and no name was, when
  a VM was looked up by its name.
- **A guest's print request cut in small pieces no longer holds up the server.** The time to parse
  it grew as the square of its size. It now grows as its size, and a document sent in tiny chunks
  goes to the client in whole messages, no longer one for each.
- **Several large print requests at once no longer keep a CPU core busy, some for ever.** One that
  waited for the client's connection to take the others tried again without end.
- **A client can no longer fill the server's memory before it signs in.** A WebSocket took
  messages of 64 MiB, held without limit the answers to a client that did not read them, and a
  refused user name was remembered whatever its length. Messages are now limited to 1 MiB, as
  through the broker, and user names to 255 bytes.
- **A flood of sign-ins from one address no longer holds up the others.** The password checks were
  first come, first served, without limit. The addresses now take turns, and at most 64 sign-ins
  wait. `qdw_auth_busy_total` counts those refused. Behind a reverse proxy, which gives all the
  users one address, limit the rate of sign-ins there.
- **The guest can no longer make up the type of its clipboard's data.** It went with every 60 KiB
  of the data, whatever its length: some 100 MB could become tens of GB in the server. Only the
  types asked for are taken.
- **Renewing the host's certificate no longer ends the sessions a broker relays.** The host left
  its connection as soon as the renewal was due, which ended them all, and, while the renewal
  failed, again every minute until it succeeded or the certificate ended. It now renews beside
  the connection, tries again after 1 to 15 minutes, and changes certificates when no session is
  open, or 5 minutes before the old one ends.
- **A host with a TPM can renew its certificate past a year.** The certificate of its attestation
  key was kept for ever, but ends after the time the broker gives it. It is now renewed as well,
  and made again when the TPM was cleared or the broker refuses it, as after the host was removed
  and enrolled again.
- **A host certificate that no longer serves is replaced at once,** when a cleared TPM does not
  load its key or a renewal was cut between the two files, instead of failing every connection
  until the next renewal. A TPM that is not ready when the server starts is tried again, and a
  replaced `ca_bundle` is read at each renewal.
- **A host its broker refuses says why, and no longer connects every second.** A broker that takes
  the connection, then ends it as the host was removed or enrolled again elsewhere, was tried
  again after 1 s for ever, its reason logged at the debug level only. The reason is now a
  warning, and the wait doubles up to 30 s.
- **A maximum bitrate beyond the codec's highest level no longer blanks the screen** (qdw-video
  0.3.1): the encoder refused to open, at 200 Mbit/s in AV1 or 500 Mbit/s in HEVC 4:4:4; the
  bitrate is now brought down to the codec's ceiling.
- **Every guest frame goes out at high frame rates.** The next frame was timed from the last
  one actually sent, and the timer fires about 1 ms late, so updates were merged: at 240 Hz
  about 212 of 240 frames a second were sent. Frames now go out on a fixed grid of the frame
  interval, and all 240 are sent.

## 0.11.0 — 2026-12-21

Each screen's frame rate is a setting, up to 240 frames a second, and the guest is asked for
that refresh rate; transfers to USB devices go faster, holding what the link drains in 40 ms;
the QEMU patches move to QEMU 11.2.0.

### Added

- **`[video] framerate`:** the most frames a second each screen sends, from 1 to 240, 60 by
  default (it was fixed at 60). The server also asks QEMU for that refresh rate for each guest
  screen (`org.qemu.Display1.UIInfo.Apply`, which QEMU puts in the screen's EDID), so that the
  guest draws as often; on a QEMU without that interface, `SetUIInfo` as before, and the guest
  keeps QEMU's 75 Hz. With the default, a guest screen's EDID therefore says 60 Hz instead of
  QEMU's 75 Hz, which the encoders did not send anyway.

### Changed

- **QEMU 11.2.0:** the patches in `packaging/qemu` now apply to QEMU 11.2.0. The DMA-BUF release
  fix (0001) is in QEMU 11.2.0. The patch that kept a GL virtio-gpu reset from aborting QEMU
  (0002) is dropped: 0006 now disables the output before the texture export, so QEMU's own
  assertion stays. 0004 also lowers the range limits' minima for a preferred mode below them,
  and 0006 clears the GL damage on each surface switch.

- **No STUN by default with a connection broker:** a host with `[broker]` no longer asks
  Google's STUN server for its public address. Its clients reach it through the deployment's
  TURN relay, or directly on the host's own network, so that address is of no use, and the host
  contacts no third party. `stun = "host:port"` in `[listen]` still names one.

- **Transfers are no longer held to the bandwidth estimate.** The clipboard, printer and USB
  channels went within a budget of what the estimate left the media. On a still screen the
  estimate falls to its floor (4 Mbit/s by default) at the first delay increase and stays
  there, so a copy to a USB disk went at some 0.4 MB/s on a LAN. Without the budget it goes at
  5 MB/s, and the video lost fewer frames during it. The user's channels still go first.

- **Transfers may hold what the link drains in 40 ms.** A transfer entered the association
  only while it held less than 64 KiB, which held a copy to a USB disk near 12 MB/s on a LAN.
  It now may hold what the client acknowledges in 40 ms, measured while the transfer waits for
  room, from 64 KiB to 1 MiB: the same copy goes at 16.7 MB/s. A pointer or keyboard message
  finds some 40 ms of a transfer ahead of it, plus one bulk message, the limit following a
  change of the link a few measurements late; below some 13 Mbit/s the 64 KiB floor holds, as
  before. The latency of the pointer and the video during a copy, and the behaviour on a WAN
  link, are UNTESTED.

### Fixed

- **What ends a session ends it whatever the session waits on.** A client that stopped reading
  its WebSocket held its session up, and kept receiving the screen and the sound after another
  user took the session over, the guest's user withdrew their consent, or its sign-in expired.
  Through a broker, a client that kept a data channel busy delayed the withdrawal of its access.
  All of these are now watched beside the session, the media stop before the client is told, and
  a client has 10 seconds to take a signalling message.
- **An input message is bounded:** 1024 events, and 20 wheel notches on each axis. A message could
  make some two million calls to QEMU. The right to control the guest is checked before each
  event, not only before the message.
- **What a client sends and its session has not read yet is bounded:** 96 MiB on the data
  channels and 2 MiB of signalling through a broker, past which the session ends. Its cameras'
  frames are dropped, until a keyframe, while more than 1 MiB waits. It could fill the server's memory while the session waited on the VM.
- **A client's camera no longer freezes when a keyframe request is lost:** the server asks again
  every second until the keyframe comes.
- **The clipboard's reads and pastes are bounded per viewer.** A read of the guest's clipboard
  for a client now holds its bytes until the data channel takes the answer, within two whole
  clipboards (64 MiB). A request beyond that is answered at once with nothing: before, each
  request of a few bytes could leave up to 32 MiB waiting on a client that did not read them.
  Reads end with the session. A paste the guest gave up after 10 seconds is forgotten, with what
  the client had sent for it, and anything that still comes for it is dropped. At most 16
  requests wait for a client at once, and their answers hold at most 64 MiB together.
- **A file list a viewer copies is bounded:** at most 100 000 entries, counted before the list
  is decoded. The 32 MiB limit was on the message only: an entry takes a few bytes of it, and
  592 once written for Windows, so a list could take gigabytes of the server's memory. Building
  the list no longer compares each path with each directory left out, reads no more of a path
  than fits a FILEDESCRIPTORW, and no longer copies the list twice.
- **A QMP command has one deadline:** 10 seconds for the whole answer. Events that keep coming,
  or a reply that trickles in, no longer hold it, and its thread, for ever.
- **QEMU has 10 seconds to take a display, sound or microphone listener**, and a refusal fails
  at once: a QEMU that never completed the handshake held the VM's attachment for ever.
- **The sound resampler refuses an FFT beyond 65536 frames:** rubato sizes it from the rates'
  ratio, and a rate QEMU announced near 2³² Hz would have taken tens of gigabytes.
- **The sound kept its timing past 2³² frames** (about 497 days of encoding): the deadline
  wrapped to the start, and the encoding thread spun without a frame.
- **A framebuffer mapping no longer leaks when its DMA-BUF descriptor cannot be duplicated**
  (out of descriptors): it is duplicated before the mapping.

## 0.10.0 — 2026-12-17

A server reached directly serves the portal: one sign-in lists the VMs the account may open,
their state kept live, and opens their console or the native client.

### Added

- **The portal, on a server reached directly:** `https://<host>:8090/` signs in with the
  server's accounts and lists the VMs the account may open, their state kept live; a console
  opens from it, without asking for the password again. It is
  [qdw-web](https://github.com/ameleo/qdw-web)'s portal, the one a connection broker serves:
  the server answers the routes of its contract (`/auth/session`, `/auth/login`,
  `/auth/logout`, `/api/portal/vms` and its events). The session is a cookie (`HttpOnly`,
  `Secure`, `SameSite=Strict`) the server keeps in memory, for `[auth] session_hours`.
- **The portal's "Native app" button, on a server reached directly:** each desktop gives the
  native client's link, `qdwc://connect?server=https://<host>&vm=<uuid>` (qdw-web 0.3.0's
  `native_url`); the client connects to the server's `/vm/<uuid>/signal` and asks for the
  password.

### Changed

- **A VM's console is `/portal/desktop/<uuid>/`**; `/vm/<uuid>/` leads there. The native
  client's signalling stays `/vm/<uuid>/signal`.
- **qdw-web 0.3.0**: the pages' files are bytes, the console loads `ui.js` beside `app.js`, and
  the portal follows the desktops' `native_url`.
- **The console page is in a repository of its own,
  [qdw-web](https://github.com/ameleo/qdw-web)**, with its history: the server depends on its
  Rust crate (v0.1.0, the same page as 0.9.0's), and a connection broker written in Go on its Go
  package, rather than reading the files of `crates/web` from a checkout.

## 0.9.0 — 2026-12-16

The broker can withdraw access during a session, a narrow link no longer slows the picture at
the start of a motion, and the web client's connection quality holds still.

### Added

- **The broker may withdraw a user's access during a session:** it sends a `Close` with
  `REVOKED` on the relay stream (broker.proto's `Close.reason`), when the user's sign-in cannot
  be renewed, their account is disabled or their right to the VM is withdrawn. The host tells
  the client (`Ended REVOKED`), ends the session at once and tells the guest its user left, with
  no wait. A relay stream that ends without it is still a lost connection, kept for a minute
  for the client to come back. The web client shows that the access was withdrawn and offers no
  reconnection.

### Changed

- **The web client's connection quality holds still:** its figures cover the last 5 seconds
  instead of the last one, a better level shows only once it has held for 5 seconds (a worse
  one at once), and a second with no frame decoded no longer blanks the dot and the latency. A
  picture with no frame decoded for 2 seconds shows as poor, the picture stalled.
### Fixed

- **A narrow link no longer makes the picture sluggish when it starts moving:** on overuse,
  str0m's bandwidth estimate fell far below the lowest bitrate the encoder sends (to about 100
  kbit/s under a 4 Mbit/s floor), and its pacer, which follows the estimate, held the frames
  back until it climbed again. The estimate now stops at `[bitrate] min` (4000 kbit/s by
  default), from str0m with `Bwe::set_min_estimate` (our fork until it is released). A still
  desktop is not padded up to it.

## 0.8.1 — 2026-12-16

The guest agent's protocol crate in this repository, for the agents to pin on a release.

### Changed

- **The guest agent's contract moves into this repository:** `qdw-agent-protocol` is now
  [crates/agent-protocol](crates/agent-protocol), still under the MIT or Apache 2.0 license, and
  takes the server's version. Agents point to this repository's tags; the D-Bus interfaces do
  not change.

## 0.8.0 — 2026-12-15

Scanners without the guest agent, and the user's input and the video ahead of transfers.

### Added

- **Scanners without the guest agent:** a printer the client announces with its scanner's eSCL
  root (Mopria eSCL) shows in the guest as a printer and a scanner, on the same IPP-over-USB
  device and usb-redir slot. The server relays the guest's requests under `/eSCL` to the
  scanner through the client (new `IppHttpRequest`, `IppResponseHead`, `IppResponseData`,
  `IppResponseEnd` and `IppResponseAck` messages on the `ipp` channel), and streams the scanned
  pages back at the guest's pace. Validated with the native client and a real HP printer from
  a Windows 11 guest (Microsoft eSCL Class Driver) and a Fedora guest (ipp-usb, Skanpage)
  ([docs/design/ipp-printers.md](docs/design/ipp-printers.md)).

### Changed

- **Data channel priority:** the data channels share one SCTP association, which the bandwidth
  estimate does not count. The pointer, control, input and camera channels now go first; the
  clipboard, printer and USB channels follow in turn, within a budget of what the estimate
  leaves once the video and the sound took theirs (1 Mbit/s at least), and only while the
  association holds less than 64 KiB. The clipboard's own messages (a copy, a paste request)
  go ahead of its data. During a large clipboard copy, pointer updates waited up to 341 ms and
  the estimate fell to its floor; they now wait at most about 12 ms and the estimate holds. A
  transfer goes no faster than what the estimate leaves it
  ([ARCHITECTURE.md](ARCHITECTURE.md#transport-and-bitrate)).
- **Web client bitrate:** the details panel's bitrate counts all the page receives (every
  screen, the sound and the data channels), to compare with the bandwidth estimate; the video
  of the screen shown moves to the technical rows.

### Fixed

- **Guest with its screens off:** a guest that turned its screens off when idle sent no frame,
  and a client waits for one before it takes input, so nothing woke it. When the user's session
  starts and no screen shows, the server presses and releases Shift, as one would at a physical
  PC. A shadow client leaves the guest as it is.

## 0.7.0 — 2026-12-15

Printers without the guest agent, and a map of the VM's USB slots for the client.

### Added

- **Printers without the guest agent:** each printer the client chose is an IPP-over-USB printer
  (USB Print Interface Class IPP Protocol Specification 1.0) that the server plays in one of the
  VM's `usb-redir` slots, on the new `ipp` data channel. The server relays the guest's IPP
  requests to the real printer through the client, and rewrites only the URIs that name the
  printer. The guest installs it with its own driverless support: Windows' Microsoft IPP Class
  Driver, Linux's ipp-usb and CUPS. Jobs reach the printer in a format the guest chose among
  those it lists, untouched. A VM needs a slot per printer, and a `<redirfilter>` must let in
  the printer class (`0x07`). Validated with the native client and real printers from Windows
  11 and Fedora guests; not yet with `ipps://` printers or Windows Server guests
  ([docs/design/ipp-printers.md](docs/design/ipp-printers.md)). The `qdw_ipp_printers` metric
  counts them.
- **Device map:** the user's client gets the VM's `usb-redir` slots and what holds each one
  (`DeviceMap` on the control channel: USB devices, cameras, IPP printers, and cameras kept for
  a client that comes back), when the channel opens and whenever it changes. The client can
  show how many slots are free before it announces a device.

### Changed

- **`qdw-agent-protocol` 0.8.0**, without the printer, file transfer and display interfaces,
  none of which the server used.

### Fixed

- **Web client NumLock:** a guest sign-in or desktop switch that changed NumLock while the page
  kept focus left the keypad typing arrows instead of digits, or the reverse. The page now
  sends its lock state again before a keypad key, at most every 500 ms.

### Removed

- **Printers through the guest agent:** the `printer` data channel (OpenXPS jobs to a virtual
  printer of the guest agent) and the server's side of `fr.ameleo.Agent.Printer1` and
  `fr.ameleo.Host.Printer1` are gone. Printers reach the guest without the agent, on the `ipp`
  data channel, as IPP-over-USB printers ([docs/design/ipp-printers.md](docs/design/ipp-printers.md)).

## 0.6.0 — 2026-12-14

VM managers through adapters, cameras and a pointer on every screen without the guest agent, the
service confined by SELinux under its own account.

### Added

- **Cameras without the guest agent:** each client camera is a USB webcam (UVC 1.5) that the
  server emulates in one of the VM's `usb-redir` slots, so the guest uses its own UVC driver.
  It offers the client's H.264 as it comes and, when the host's GPU decodes H.264, NV12, with
  the client's controls. A camera whose client went away stays in the guest for 30 seconds, for the same user
  to come back with it. A VM needs a slot per camera, and a `<redirfilter>` must let in the video
  class (`0x0e`). `CameraAdded` now says whether a slot took the camera.
- **Pointer on every screen without the guest agent:** QEMU patch 0005
  ([packaging/qemu](packaging/qemu)) adds `org.qemu.Display1.Mouse.SetAbsPositionIn`, which
  places QEMU's tablet anywhere on the guest's desktop. The server finds it by introspection
  (`pointer places_anywhere=true`) and places the pointer in the screen layout it learns from
  where the guest draws its pointer; without the patch, the pointer reaches the first screen
  only, as before. Give the VM a USB tablet and no virtio one; a Windows guest needs a mouse
  filter on the tablet (`HID\VID_0627&PID_0001`) to reach its screens other than the primary
  ([docs/guests.md](docs/guests.md)).
- **SELinux:** a `qemu-dbus-webrtc-selinux` package, installed with the service under the
  targeted policy, with a policy module for libvirt's D-Bus display (which the distribution's
  policy does not cover: each VM's `dbus-daemon`, the GPU render node) and for the service on
  the VMs' buses. The service runs confined, in a domain of its own
  (`qemu_dbus_webrtc_t`), with types for its configuration, certificate and state. Tested
  enforcing with a Windows and a Linux guest, in broker and direct mode, with a key sealed to
  the TPM; not with a TPM-held broker key (`[broker] tpm`), whose rule is untested.
- **Security standards:** [docs/security-standards.md](docs/security-standards.md) maps the
  project against ANSSI's TLS, authentication, GNU/Linux, administration and post-quantum
  recommendations and NIST SP 800-63B, with the gaps.
- **libvirt patch:** stock libvirt lets only the QEMU user and root onto a VM's private display
  bus, so the service under its own account cannot reach libvirt VMs. The patch in
  [packaging/libvirt](packaging/libvirt) adds `dbus_allowed_users` to `qemu.conf`. On an
  upgrade with libvirt VMs, install a patched libvirt and set
  `dbus_allowed_users = [ "qemu-dbus-webrtc" ]`, or run the service as root (see
  [deployment](docs/deployment.md)).
- **QEMU patch 0006:** an output the guest does not drive is disabled over D-Bus instead of
  shown as a 640x480 screen, which put the pointer off in Windows' installer.

### Changed

- **VM managers through adapters:** the server no longer finds libvirt's or Proxmox VE's VMs
  itself. Each VM manager plugs in through an adapter, a process of its own that connects to
  the server's socket (`[adapters]`, `/run/qemu-dbus-webrtc/adapters.socket`), announces the
  VMs and their changes, starts them and may reset them, over D-Bus peer to peer
  ([docs/design/vm-adapters.md](docs/design/vm-adapters.md), the `qdw-adapter` crate for Rust).
  libvirt's adapter is `qdw-adapter-libvirt` (package `qemu-dbus-webrtc-adapter-libvirt`), under
  its own account and SELinux domain; it starts a domain that is off unless run with
  `--no-start`. `[libvirt]`, `[proxmox]`, `[[vm]] domain` and `--domain` are refused: on an
  upgrade, remove them, and install and enable the adapter. The service no longer calls
  libvirt-dbus, and its D-Bus policy (`qemu-dbus-webrtc-libvirt.conf`) is gone.
- **Service:** out of the group `libvirt`, which is root on the host. The unit
  no longer passes `--tls`, which a host behind a broker refuses: `[listen]` names the
  certificate and key, which the service's group reads. On an upgrade, make them readable:
  `chgrp qemu-dbus-webrtc /etc/qemu-dbus-webrtc/tls/*.pem && chmod 0640 /etc/qemu-dbus-webrtc/tls/*.pem`,
  and name them in `[listen]` if the configuration relied on `--tls`. A TPM-sealed key now goes
  through `[listen] key` (see [deployment](docs/deployment.md#certificate)).
- **Sign-ins:** `hash-password` takes passwords of 15 characters or more and refuses common,
  leaked or predictable ones. After 5 consecutive failed sign-ins a user name waits (30 seconds,
  doubling up to an hour); at 100 it is disabled until the server restarts. A signed-in session
  lasts `[auth] session_hours` (12 by default), then the page asks for the password again
  (`Ended` reason `EXPIRED`). Existing hashes keep working.
- **The broker learns each VM's power state** as its adapter reports it (running, off, paused,
  starting, stopping: `VmState`, field 5 of the inventory's `Vm`), as soon as an adapter changes
  it instead of at the next periodic check. VMs from the configuration leave it unspecified;
  brokers that do not read it still have `running` and `startable`.
- **The pointer no longer goes through the guest agent**, only through QEMU's tablet, with
  `qdw-agent-protocol` 0.7.0, which drops `fr.ameleo.Agent.Mouse1`. The wheel moves in whole
  notches, also with an agent connected: fine (touchpad) scrolling is gone.

### Removed

- The guest agent's camera interface (`fr.ameleo.Agent.Camera1`), with qdw-agent-protocol 0.5.0.
- The guest agent's mouse interface (`fr.ameleo.Agent.Mouse1`), with qdw-agent-protocol 0.7.0.

### Fixed

- **Guest agent reconnection:** the server also reads the agent port's state every 5 seconds
  while waiting for it to open or close, so a missed QEMU signal no longer leaves the agent
  disconnected, and the port's signals are followed while that read is pending.
- **Web client camera:** zoom, pan, tilt, exposure and white balance reach the guest, in the
  protocol's units, within the browser's ranges; a negative value set by the guest no longer
  reaches the camera as a huge number.
- **Pointer with an agent lacking `Mouse1`:** moves, clicks and the wheel were dropped silently.

## 0.5.0 — 2026-12-08

USB devices of the client in the guest, client drive redirection removed, a reworked console bar.

### Added

- **USB redirection** (native client): a client's USB device in the guest, with the guest's own
  drivers, first of all security keys (FIDO2, smart card, OTP). The server relays the usbredir
  stream, unread, between the new `usb` data channel and the VM's QEMU `usb-redir` slots, whose
  character device is on the D-Bus display, named `org.qemu.usbredir`. The VM's definition
  decides: how many slots it has, and which devices its `<redirfilter>` lets in; the guest's own
  policies then apply. Only the user of the session attaches devices, not a shadow client
  (`SessionDescription.usb_slots`). New messages: `UsbClientMessage` and `UsbServerMessage`. Each
  attach and detach goes to the audit trail (`USER_DEVICE`, `op=usb-attach`, `op=usb-detach`),
  and the metric `qdw_usb_devices` counts the devices attached. Neither way holds more than a
  budget of a device's bytes: past 1 MiB for the client the server stops reading the slot, past
  4 MiB for QEMU it takes the device out (`UsbDetached`).

### Changed

- **The console's bar** folds behind a tab, out of the keyboard's way while folded; a reset
  button replaces the power menu; the details panel shows the quality, the rows and the
  technical rows apart. Opened from the broker's portal, the page links back to the desktops and
  returns there on leave.
- **The guest agent's contract** comes from `qdw-agent-protocol` v0.4.1 (renamed from
  `ameleo-display-protocol`), with the same D-Bus interfaces; the agents are now `qdw-agent-win`
  and `qdw-agent-linux`.

### Removed

- **Client drive redirection**: a client drive open to every guest application lets malware
  spread too easily between the client and the guest. The `drive` data channel and the `Drive*`
  messages are gone, and the server no longer serves `fr.ameleo.Host.Drive1` nor calls the
  agent's `Drive1`. Clients built against the protocol must drop their drive code.

## 0.4.2 — 2026-12-06

Host metrics read through the connection broker.

### Added

- **The broker can read the host's metrics over the host's own connection to it**
  (`MetricsRequest`, answered by `Metrics`, on the control stream): the same OpenMetrics text as
  `/metrics`, whether `[metrics] listen` is set or not, so that a host with no inbound port is
  monitored through its broker. The host answers one request at a time, each answer given 10 s
  to be sent.

## 0.4.1 — 2026-12-05

AltGr from Windows clients into Linux guests, post-quantum TLS, the video encoders in a repository
of their own, fuzz testing of what the clients and the guests send.

### Added

- **A metric of the viewer sessions by the video they receive**, `qdw_session_video`: per VM,
  role, codec, chroma and bit depth.
- **Fuzz targets** for what comes from outside: the clients' messages and their fragments, the
  guest's file lists and sample formats, the microphone's Opus packets, QEMU's framebuffer
  updates, the values written to the audit trail. Continuous integration runs them on each pull
  request and every night.

### Changed

- **TLS on aws-lc-rs, with a hybrid post-quantum key exchange** (X25519MLKEM768 first, X25519
  for the peers without it): the page, the host's link to its broker and its ACME client.
- **The video encoders moved to their own repository**,
  [qdw-video](https://github.com/ameleo/qdw-video), taken at 0.2.0: frames and settings
  validated once, HEVC and AV1 headers that keep their levels' limits, VP9 surfaces aligned as
  VA-API asks. The bitrate now stays within `max_bitrate`, the most the stream told decoders.

### Fixed

- **AltGr from a Windows client into a Linux guest**: `@`, `€` and the other AltGr characters
  were not typed. Windows sends AltGr as a fake left Ctrl followed by right Alt; the page drops
  that Ctrl, so a Linux guest no longer sees a Ctrl shortcut.
- **A file list from the guest with a path that leaves the copied set** (empty, absolute, through
  `..`, or with a colon: a drive or a stream on Windows) is refused instead of being passed to
  the client that writes the files.

## 0.4.0 — 2026-11-30

One UDP port for every session, metrics, the audit trail, consent before shadowing, resetting
a VM from the page; the server's own ACME client removed.

### Added

- **The users' sign-ins and sessions in the Linux audit trail**, as sshd records its own:
  `USER_AUTH` for each password checked, `USER_ACCT` for a VM, shadowing or the guest user's
  consent refused, `USER_LOGIN` and `USER_LOGOUT` around each session. The packaged service takes
  `CAP_AUDIT_WRITE` for it, and only that capability.
- **Metrics** in the OpenMetrics text format (Prometheus), at `/metrics` on `[metrics] listen`,
  off by default: VMs attached, sessions by role and media path, per-screen encoding (guest
  updates, frames, dropped frames, bytes, encoding time), bytes to and from the clients, NACKs,
  PLIs, round-trip time and bandwidth estimate, the broker connection, the guest agent. For
  security: refused sign-ins, the wait for a password check, and datagrams no session claimed on
  the shared UDP port. A VM's series disappear when the server detaches from it.
- **The guest told when its user leaves** (`Agent1.Reset`): its agent lets go of what the client
  brought and locks the guest's session. At once on a disconnect or a closed page, a minute after
  a lost connection the client has not restored, not on a takeover. Clients say they leave with
  the new `Leave` message; the page sends it.
- **Resetting the VM** from the page's toolbar, confirmed first, for a guest that no longer
  answers, by the users allowed to: an account's `power = true`, or the broker for the users it
  relays (`Connect.power`). Through libvirt, or QEMU's QMP socket. The offer lists it
  (`power_actions`); the client asks with `Power`, answered by `PowerDone`.
- **Shadowing with the guest's user's consent:** a shadow client needs the right to (an
  account's `shadow = true`, or the broker's `Connect.may_shadow`) and the consent of the user
  signed in to the guest, asked on their desktop by the guest agent (`fr.ameleo.Agent.Consent1`,
  ameleo-display-protocol 0.3); it may ask for control too, asked again. New messages: `Waiting`,
  `ControlRequest`, `Control`, `Ended CONSENT_STOPPED`.

- **The media's path told to the broker:** a host behind a broker says which way each
  session's media go, once its ICE agent chose the pair and whenever it changes: the client's
  own address, its NAT's (STUN, or found by the checks), or a TURN relay's (broker.proto's
  `RelayMessage.path`). The broker records what each connection costs.
- **One UDP port for every session** (`[listen] udp_port`, 3478 advised): a router or a
  firewall forwards that port alone to the host, whatever the number of sessions, rather than a
  range of one port per session (`udp_ports`, still there). The server sorts each datagram to
  its session by ICE username fragment, STUN transaction or client address.

### Changed

- **Logs under systemd carry their syslog priority** (`<4>` for a warning, read by journald), so
  that the journal and syslog tell warnings and errors from the rest, and have no colors or time
  of their own. Each line keeps its fields in its text, for a syslog server that receives only
  the message.
- A VM whose last client ended its session without a `Leave` (a lost connection, or a client
  that does not send it yet) stays attached a minute, for the client to come back, rather than
  five seconds.
- Shadow clients no longer end when the console's user leaves, but when the guest's user stops
  them; anyone who may open a VM no longer may watch it.
- ameleo-display-protocol 0.4, which drops the Windows agent's companion link; the interfaces
  between the host and the guest agent are unchanged.

### Removed

- `[acme]`: the server no longer gets its own certificate from an ACME CA, nor answers HTTP-01
  challenges on port 80. Give it the certificate as files, from an ACME client of your own
  (certbot, step...), and restart it once renewed; a configuration with `[acme]` is refused,
  saying so. A host behind a broker is not concerned: its certificate to the broker comes from
  the broker's ACME server, as before.

### Fixed

- **A session that lost its client to another session on the shared UDP port** takes it back at
  its next answered connectivity check. Before, once another session had claimed the client's
  address (after a check spoofed from it, or when that session ended), the client's datagrams
  never came back to its own session.
- A session broken by its VM stopping (shut down from the guest) before the server saw the VM
  stop ended as a failure of the server, which the page retries: it started the VM again. It now
  ends normally.
- A QEMU that stopped accepting on its QMP socket held the thread connecting to it (attaching to
  the VM, resetting it) for ever: the connection now waits at most ten seconds, as the exchange
  that follows.
- A client's own WebSocket carries nothing once its session is set up, and a proxy or a router
  on the way could drop it as idle (nginx's stream proxy after ten minutes), which ended the
  session: the server now pings it every 30 seconds, and lets go of a client that has not
  answered a ping for 90.

## 0.3.0 — 2026-11-18

Serving through a connection broker, with the host's certificate in its TPM; relaying through
TURN; the console page in a crate of its own; screens shown as soon as decoded.

### Added

- **Serving through a connection broker.** With `[broker]`, the host connects out to the
  broker over gRPC and keeps the connection, opened again when it drops: it needs no inbound
  port. It announces its VMs, and serves the connections the broker asks for, the broker having
  signed the user in and checked their access. A host serves through its broker or directly,
  not both: with `[broker]`, its own pages, accounts and certificate are refused.
- **The host's certificate, its key in the TPM.** `qemu-dbus-webrtc enroll` gets the host's
  certificate from the broker's ACME server (RFC 8555), with an enrollment token: the key is
  made in the host's TPM and proven by `device-attest-01` (draft-ietf-acme-device-attest), and
  the host authenticates to the broker with it (mutual TLS). It renews it by itself. A host
  without a TPM keeps its key in a file, when the broker enrolled it so. The package needs
  tpm2-tss.
- **TURN relays.** `[[turn]]` names TURN servers (coturn, or a service), with a shared secret
  (time-limited credentials) or fixed credentials: the page relays its media through them when
  no direct path works (only TCP or TLS out). An offer may require the relay (`relay_only`), as
  a broker that is the only exposed machine does; `?relay` on the page asks for it too.
- **The QEMU patches the hosts run with**, in `packaging/qemu`.

### Changed

- **Screens shown as soon as decoded.** The server asks for no playout delay on the screens
  (RTP's playout-delay extension): Chrome held each frame some 70 ms in its jitter buffer, now
  about none. The sound keeps its buffer. The connection details show the browser's share:
  receiving, buffering and decoding a frame.
- **The quality dot** follows the latency and the packets lost only: a desktop that stops
  moving no longer turns it red.
- **The guest's screens get 96 dpi**, whatever the client's monitor: Windows stays at 100 %
  scale, without the viogpu driver's workaround.
- **The console page is a crate of its own, `qdw-web`**, in files with no inline script or
  style (`index.html`, `app.js`, `app.css`), and a fixed Content Security Policy: a broker
  serves the page it is built with, never one a host would send.
- **zbus 6**, and ameleo-display-protocol 0.2.0: an agent on zbus 5 and the protocol's 0.1
  speaks the same D-Bus interfaces.

## 0.2.0 — 2026-11-16

A web page for daily use, accounts per VM, clients outside the host's network, and guests on a
plain virtio-vga.

### Added

- **A web page for daily use.** A toolbar comes down from a tab at the top: the VM's name, a
  quality dot and the latency, then the microphone, the camera, all monitors, full screen,
  Ctrl+Alt+Del, the connection details and disconnecting. Cards over the screen for connecting,
  signing in, and the end of a session. The page connects again by itself after a lost
  connection (up to five tries), and speaks English or French, as the browser does.
- **Connection details a user understands:** the quality and what holds it back (data lost on
  the network, a slow or unsteady network, slow decoding on this computer, a busy server, low
  bandwidth), the responsiveness, the picture, the bitrate, the codec and whether the graphics
  card decodes it, the sound. The figures stay under "Technical details", folded.
- **All monitors in the browser** (Chrome and Edge, the Window Management API): one guest
  screen on each monitor, at its size and place; the other windows go full screen on a click,
  or at once for the sites Chrome's `AutomaticFullscreenAllowedForUrls` policy names. A guest
  window dragged from one monitor to the next follows the pointer.
- **Keys in full screen:** every key goes to the guest, the Windows key and Alt+Tab included
  (Keyboard Lock API); holding Esc leaves. In a window, the Windows keys stay local.
- **Files dropped on the page** go to the guest clipboard, for a paste there.
- **Accounts per VM:** `[[account]]` entries, each with its user, its password's Argon2id hash
  and the VMs it may open, by UUID or name, or `"*"`. A VM that no account names is open to
  none, and to a user it does not name the server answers as for a VM the host does not run.
  `[auth] user` and `password` stay an account for every VM.
- **Clients outside the host's network.** Each session asks a STUN server for the public
  address its router gives it, and gives the page the same server: both sides open the way
  through most routers, with no port to forward. Google's server by default; `[listen] stun`
  names another, `""` none. Where STUN does not get through, `udp_ports` and `public_address`
  for forwarded ports. TURN is not supported yet.
- **Plain virtio-vga with blob scanouts:** a guest's framebuffer, a udmabuf given without a
  modifier, is imported by the GPU as it is, and its import kept for when the guest flips back
  to it. For a Windows guest playing a video, the server's share of a CPU went from 18 % to 9 %
  (i915 no longer empties every CPU's caches at each flip). With QEMU 11.1, this mode needs
  QEMU's commit 5378d1da44 ("ui/dbus: disable scanout iff dmabuf is current"), in QEMU's
  master: without it, the picture freezes.

### Fixed

- **OpenGL framebuffers upside down.** A `virtio-vga-gl` guest without blob scanouts (Windows
  and Linux boot screens included) showed upside down: QEMU's `y0_top` flag, which says the rows
  go from the bottom despite its name, was not read. The GPU now turns such a picture over in
  the pass that converts it.
- **A screen layout the guest missed was not asked again** after a screen went off: with a
  Fedora guest, two screens asked for could show one.

## 0.1.3 — 2026-11-15

A clipboard fix, and the guest agents published.

### Fixed

- **Locked clipboard files stay readable after a new guest copy.** When the guest pasted files
  copied on a client, and copied something else before the paste ended, its reads of the locked
  files failed: the server sent them to the current clipboard owner, and there was none. As
  MS-RDPECLIP 2.2.4.1 requires, the data the guest locks now stays readable from the viewer it
  was locked on until it is unlocked, whatever the guest copies in the meantime.

### Changed

- The README says why the project exists, and links to the guest agents,
  `ameleo-display-agent-linux` and `ameleo-display-agent-win`, and to the D-Bus contract they
  implement, `ameleo-display-protocol`.

## 0.1.2 — 2026-11-14

Variable bitrate encoding, which fixes the frame rate collapsing to 4 fps after a still screen,
most visible with Linux guests.

### Fixed

- **Frame rate collapse after a still screen.** Intel's constant bitrate mode pads every frame
  up to bitrate / frame rate. On a still screen the measured frame rate drops to the still-frame
  rate (4 fps), so the encoder sent up to 25 Mbit/s of filler data, then oversized frames once
  motion resumed, which the frame dropper skipped, keeping the stream at 4 fps. GPU encoding now
  uses variable bitrate (VBR), which adds no filler, and dropped frames count in the measured
  frame rate. Measured on an Arc A380, HEVC 4:4:4 at 3440×1440: 0.5 Mbit/s on a still screen
  instead of 25, and 47–53 fps on a simulated 10 Mbit/s WAN link with a GNOME guest.

### Changed

- The guest agent's D-Bus contract now comes from `ameleo-display-protocol`, shared with the
  agent, instead of a copy in the server. Nothing changes on the wire.
- Identical scanouts (sent by virgl with every frame) are logged at debug level; only changes
  are logged at info level.
- The server logs its version and git commit at startup.
- Documentation rewritten in conventional technical English; automatic Windows logon dropped from
  the roadmap in favor of client certificates and FIDO security keys.

## 0.1.1 — 2026-11-14

Behaviour on a narrow or congested link. Measured on a simulated link of 10 Mbit/s with 30 ms of
delay and 0.5 % of losses, HEVC 4:4:4 at 3440×1440: the round trip went from 854 ms to 73 ms, the
client's sound buffer from 1.2 s to 113 ms, and the video from frozen to 18 frames a second with
no keyframe asked.

### Fixed

- **The sender's queue no longer fills on a narrow link.** At its coarsest, an encoder may still
  produce more than its target (HEVC 4:4:4 at 3440×1440 stays above about 6 Mbit/s at 24 frames
  a second); what the link could not take waited up to 1.7 s, delaying the picture and the
  sound. Frames are now dropped while the encoder is ahead of its bitrate, as libwebrtc's frame
  dropper does: fewer frames, but recent ones.
- **The video leaves room on the link:** it aims at 85 % of what the bandwidth estimate leaves
  after the sound, for the encoders' overshoot and the retransmissions.
- **A bandwidth estimate is never lost.** One that came within 500 ms of the last bitrate change
  was dropped, and a steady estimate is not sent again: the video could stay at its starting
  bitrate (10 Mbit/s on a 30 Mbit/s link), or above a link that had narrowed.

### Added

- The rates report gives the bandwidth estimate, the bitrate asked of each screen beside what
  it produced, and the frames dropped, every 5 s.

## 0.1.0 — 2026-11-14

The first release: the console of QEMU virtual machines over WebRTC, from QEMU's D-Bus display,
for Enterprise Linux 10 as an RPM and a systemd service.

- **Video encoded on the host's GPU** straight through VA-API, without a media framework: AV1
  (the default), HEVC and VP9, in 4:2:0 or 4:4:4, in 10 bits for AV1 and HEVC where the clients
  decode it; or VP9 on the CPU with libvpx. Up to 60 frames a second per screen, from the
  DMA-BUF QEMU shares when the VM has GL. A keyframe or a new bitrate takes effect with the next
  frame. The time a frame takes on the server is sent to the clients (`EncodeLatency`).
- **WebRTC in Rust (str0m):** Google Congestion Control sets the bitrate, frames go out in
  bursts paced to the estimate, lost packets are sent again (NACK, RTX); the sound is kept in
  step with the video.
- **Sound** in Opus with libopus, and the client's **microphone**.
- **Several monitors:** one guest screen per client monitor, at its size and place, up to
  four; idle screens and screens the client does not show cost little or nothing.
- **Keyboard and mouse** by scancode, the guest's pointer drawn by the client; **pause** of a
  hidden window; one user at a time, with **shadow** clients that only watch.
- With a guest agent (see `ameleo-display-protocol`) in a Windows guest: **clipboard** (text, images, files),
  **drives**, **printers** and **cameras** of the client.
- **Security:** HTTPS only, a user and an Argon2id password hash, ACME certificates. As a
  service, it runs under an account of its own, confined by systemd, its certificate's key
  handed to it by systemd (optionally sealed by a TPM 2.0).
- **VM managers:** libvirt (through libvirt-dbus), Proxmox VE (not tried yet), or VMs given by
  hand.
