# Changelog

This file lists the changes in each release up to 0.8.0. Since then the crate takes the
server's version, and its changes are in the [server's changelog](../../CHANGELOG.md).

## 0.8.0 — 2026-12-15

- `fr.ameleo.Agent.Printer1` / `fr.ameleo.Host.Printer1`, `iface::PRINTER`,
  `iface::HOST_PRINTER`, the `printer` module and `print_link` are removed: the host now shows
  client printers to the guest as IPP-over-USB printers over usb-redir, without the agent.
- `fr.ameleo.Agent.FileTransfer1`, `iface::FILE_TRANSFER` and `FILE_CHUNK_MAX` are removed: no
  host pushes files to the guest's Downloads folder. Files still go through the clipboard
  (`FileClipboard1`).
- `fr.ameleo.Agent.Display1` and `iface::DISPLAY` are removed: no host sets the guest's display
  effects.

## 0.7.0 — 2026-12-10

- `fr.ameleo.Agent.Mouse1`, `iface::MOUSE` and `Button` are removed: the host places the pointer
  with QEMU's own tablet, on every screen, without the agent.

## 0.6.0 — 2026-12-09

- `print_link`: the names follow the agent's, qdw-agent. The pipe is
  `\\.\pipe\qdw-agent-print`, the app's package `Ameleo.QdwAgent.Printers_8ndmhckkynd76` and the
  URI scheme of the virtual printers `qdw-agent`. An agent and a Print Support App must move
  together. The D-Bus interfaces do not change.

## 0.5.0 — 2026-12-09

- `fr.ameleo.Agent.Camera1` and the `camera` and `camera_control` modules are removed: the host
  now shows client cameras to the guest as a USB video class device over usb-redir, without the
  agent.
- `fr.ameleo.Agent.Drive1` / `fr.ameleo.Host.Drive1` and the `drive` module are removed: no host
  redirects client drives any more.
- `Agent1.Reset` no longer mentions cameras and drives.

## 0.4.1 — 2026-12-07

- The crate and its repository are renamed `qdw-agent-protocol`
  (<https://github.com/ameleo/qdw-agent-protocol>), as the agents are `qdw-agent-win` and
  `qdw-agent-linux`. The old URLs redirect. Nothing else changes: the D-Bus interfaces, the
  guest's port, the print pipe and the printer URI scheme keep their names.

## 0.4.0 — 2026-11-28

- `print_link`: the guest-local link between a Windows agent and its Print Support App (the MSIX
  package that holds the virtual printers of the client printers): the named pipe, the package the
  agent accepts and the messages.
- The `companion` module is removed: no agent relays interfaces to a companion service any more.
  The D-Bus interfaces between the host and the agent do not change.

## 0.3.0 — 2026-11-27

- `fr.ameleo.Agent.Consent1` / `fr.ameleo.Host.Consent1`: the signed-in user's consent, asked on
  their desktop, before someone else views the session or takes control of it; an indicator and
  a way to stop while it lasts; consents end with the session's lock or a change of user.

## 0.2.0 — 2026-11-18

- zbus 6. The D-Bus interfaces do not change: a host or an agent on version 0.1 (zbus 5) still
  speaks to one on 0.2.
- The `async-io` feature becomes `default-rt`, zbus 6's own runtime (zruntime).
- The proxies are async only, as zbus 6 generates no blocking ones.

## 0.1.1 — 2026-11-15

- `companion`: the guest-local contract between the agent and a companion service that
  implements more `fr.ameleo.Agent.*` interfaces in its own process. The named pipe and its
  security descriptor, `fr.ameleo.CompanionLink1` (registration, clipboard formats, clipboard
  owners) and `fr.ameleo.Companion1` (host and session state, reset, stop, clipboard). The host
  never sees the companion; nothing changes between the host and the agent.

## 0.1.0 — 2026-11-14

The first release. It defines the D-Bus contract between a QEMU `-display dbus` host and a guest
agent over one virtio-serial port, and provides a zbus proxy for each interface.

- `fr.ameleo.Agent1`: version, channels, session lock state, reset.
- `fr.ameleo.Agent.Mouse1`: absolute pointer on several heads, buttons, both wheels.
- `fr.ameleo.Agent.Clipboard1` / `fr.ameleo.Host.Clipboard1`: text and images, on demand.
- `fr.ameleo.Agent.FileClipboard1` / `fr.ameleo.Host.FileClipboard1`: files and folders, in the
  MS-RDPECLIP format.
- `fr.ameleo.Agent.FileTransfer1`: files dropped from the client.
- `fr.ameleo.Agent.Display1`: display effects.
- `fr.ameleo.Agent.Camera1`: client cameras, H.264, with their controls (MS-RDPECAM).
- `fr.ameleo.Agent.Printer1` / `fr.ameleo.Host.Printer1`: client printers, jobs as OpenXPS.
- `fr.ameleo.Agent.Drive1` / `fr.ameleo.Host.Drive1`: client drives (MS-RDPEFS).
