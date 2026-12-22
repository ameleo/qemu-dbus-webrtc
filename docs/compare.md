# How it compares

How qemu-dbus-webrtc differs from the other ways of reaching a QEMU VM's desktop. The first three
take the display from QEMU, on the host; a remote desktop server runs in the guest.

| | qemu-dbus-webrtc | VNC (QEMU's server) | SPICE (QEMU's server) | Remote desktop in the guest (RDP…) |
|---|---|---|---|---|
| Runs | On the host | On the host | On the host | In the guest |
| Firmware, boot, OS installation | Shown | Shown | Shown | Not shown: the guest OS must run |
| Guest network | Not needed | Not needed | Not needed | Needed, reachable from the user or a gateway |
| Guest software | None; an agent is optional (clipboard, files, lock, shadowing) | None | None; spice-vdagent is optional (clipboard, resolution) | The protocol's server (built into Windows for RDP) |
| Video | The whole screen in a video codec: AV1, HEVC or VP9, encoded on the host GPU, with congestion control | Compressed rectangles of pixels, no video codec | Compressed rectangles; regions detected as video in MJPEG, or a GStreamer codec such as H.264 | Depends on the protocol |
| Browser client | Yes: WebRTC, no plugin | With noVNC, over WebSocket | spice-html5, with fewer features than the native clients | Depends: often through a gateway |
| Across NATs and firewalls | ICE: STUN, TURN relays | A TCP port to reach, or a tunnel | A TCP port to reach, or a tunnel | Depends: often through a gateway |
| USB devices, cameras, printers | USB redirection (usbredir), cameras as UVC devices, network printers as IPP-over-USB devices | No | USB redirection (usbredir) | Depends on the protocol and the guest |

The video quality of each encoder, against H.264, is measured in
[Video quality](video-quality.md).

SPICE is the closest: it also takes the display on the host and redirects USB devices. It needs
a client to install for its full features, and Red Hat Enterprise Linux 9 no longer supports it.

## Sources

- VNC: the encodings of QEMU's VNC server, `ui/vnc.h` in QEMU's sources (11.1); the
  [RFB protocol](https://github.com/rfbproto/rfbproto/blob/master/rfbproto.rst) defines H.264
  encodings that QEMU's server does not offer.
- SPICE: [GStreamer support for video streaming](https://lists.freedesktop.org/archives/spice-devel/2016-February/026279.html)
  in spice-server; [the `video-codec` option](https://patchew.org/QEMU/20250715063301.145191-1-marcandre.lureau@redhat.com/20250715063301.145191-6-marcandre.lureau@redhat.com)
  of QEMU's `-spice`.
- Red Hat Enterprise Linux 9:
  [considerations in adopting RHEL 9, virtualization](https://docs.redhat.com/en/documentation/red_hat_enterprise_linux/9/html/considerations_in_adopting_rhel_9/assembly_virtualization_considerations-in-adopting-rhel-9).
