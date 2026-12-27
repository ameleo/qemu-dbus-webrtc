# Features

What the server and its clients do, in detail. The [README](../README.md) gives the
overview.

## Without guest software

- **Hardware video encoding** with VA-API, in AV1, HEVC or VP9, without a media framework.
  - Zero-copy from the DMA-BUF QEMU exports when the VM uses GL; from shared memory otherwise
    (`gl=off`, 2D virtio-vga).
  - One encoder per screen, shared by all viewers, up to 60 fps by default (`[video] framerate`:
    120 at most recommended, 240 supported), driven by guest updates.
  - Nothing is encoded without viewers, nor for screens the client does not display.
  - Keyframe requests and bitrate changes apply on the next frame.
  - 10-bit encoding (AV1, HEVC) for clients that support it, to avoid banding in gradients.
- **Software fallback:** VP9 with libvpx, in 4:2:0 or 4:4:4 (`--software`). It is selected
  automatically when the host has no hardware encoder.
- **Congestion control:** the bitrate follows a Google Congestion Control (GCC) estimate, between
  4 and 30 Mbit/s, or up to the codec's highest level for a client on the host's own network.
  On a constrained link, frames are dropped rather than queued.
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
  many devices it takes, and which ([guests.md](guests.md#usb-devices)).
- **Camera redirection:** client cameras in the guest as USB webcams (UVC 1.5), with their
  controls (brightness, focus, zoom), without the guest agent. Each camera takes one of the VM's
  USB slots. The guest gets the client's H.264, or NV12 when the host's GPU decodes H.264. A
  camera streams only while a guest application uses it.
- **Printer and scanner redirection** (native client): printers the client reaches over IPP
  appear in the guest as IPP-over-USB printers, installed by the guest's own driverless support
  (Microsoft IPP Class Driver on Windows, ipp-usb and CUPS on Linux). A printer's eSCL scanner
  comes with it, on the same device (Microsoft eSCL Class Driver on Windows). Each printer takes
  one of the VM's USB slots ([design/ipp-printers.md](design/ipp-printers.md)).
- **Metrics** for Prometheus, in the OpenMetrics text format: sessions, media paths, encoding,
  network (`[metrics] listen`, off by default); the GPUs', with an optional service.

## With the guest agent

The guest agent implements the
[qdw-agent-protocol](https://github.com/ameleo/qemu-dbus-webrtc/tree/main/crates/agent-protocol) D-Bus interface.

- **Clipboard:** text and images, in both directions.
- **File copy and paste** in both directions, with Explorer's progress dialog (native client).
- **Session lock** when the user leaves: at once on a disconnect, or a minute after a lost
  connection that the client did not restore.
- **Shadowing with consent:** an allowed user can watch the session (`?shadow` in the URL), and
  control it too, once the user signed in to the guest agrees on their own desktop. The agent
  shows who watches, with a way to stop.

The agents for Windows and Linux guests are in
[qdw-agent](https://github.com/ameleo/qdw-agent), under the GPL version 3.

## Clients

- **The web page** served by the server. It speaks English or French, following the browser.
  Its toolbar slides down from the top: microphone, camera, all monitors, full screen,
  Ctrl+Alt+Del, connection details, disconnect. Files and folders dropped on it go to the guest's
  clipboard. It reconnects by itself after a lost connection.
- **A native client** based on libwebrtc, [qdw-client](https://github.com/ameleo/qdw-client), in
  development; Windows first.

The client protocol is defined in Protocol Buffers
([qdw.proto](../crates/protocol/proto/qdw.proto)), so other clients can be built from it.
