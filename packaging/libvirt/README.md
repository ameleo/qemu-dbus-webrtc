# libvirt patch

A patch for libvirt 12.5 that lets the service run under its own account with libvirt VMs. It
is made with `git format-patch` and applies to the libvirt 12.5.0 sources, and on top of
Enterprise Linux 10's package (`libvirt-12.5.0-4.1.el10_3`).

| Patch | Fixes | Status |
|---|---|---|
| 0001 `qemu: Allow extra users to connect to the per-VM D-Bus daemon` | libvirt starts a private `dbus-daemon` for each VM's D-Bus display, whose policy lets in the QEMU user and root only: the service, under its own account, cannot reach the display. The patch adds `dbus_allowed_users` to `qemu.conf`; each user listed gets an `<allow user='...'/>` in that policy. | Local; to be proposed upstream. |

Without it, the service must run as root for libvirt VMs (a drop-in with `User=root`). VMs
reached through their QMP socket (`[[vm]] qmp`, Proxmox VE) do not need it.

## Use

1. Rebuild libvirt with the patch. On Enterprise Linux 10, from the source package:

   ```
   dnf download --source libvirt
   rpm -i libvirt-*.src.rpm
   cp 0001-*.patch ~/rpmbuild/SOURCES/libvirt-qemu-dbus-allowed-users.patch
   ```

   In `~/rpmbuild/SPECS/libvirt.spec`, add the patch after the distribution's own
   (`Patch500: libvirt-qemu-dbus-allowed-users.patch`), mark the release
   (`Release: 4.1%{?dist}.qdw1`), then:

   ```
   dnf builddep ~/rpmbuild/SPECS/libvirt.spec
   rpmbuild -bb --define "dist .el10_3" ~/rpmbuild/SPECS/libvirt.spec
   dnf upgrade ~/rpmbuild/RPMS/*/libvirt*-12.5.0-4.1.el10_3.qdw1.*.rpm
   dnf versionlock add 'libvirt*'
   ```

   `dist` must be `.el10_3`, the installed package's: `.el10` would sort older than it. The
   version lock keeps a distribution update from replacing the patched libvirt.

2. Let the service's account in, in `/etc/libvirt/qemu.conf`:

   ```
   dbus_allowed_users = [ "qemu-dbus-webrtc" ]
   ```

   then `systemctl restart virtqemud`. libvirt writes the bus's policy when a VM starts: a VM
   already running takes it once shut down and started again (a reboot from the guest is not
   enough).

Each user listed gets full access to the VM's bus, as QEMU's own user has.

This patch modifies libvirt, and is under libvirt's license, the GNU Lesser General Public
License, version 2.1 or later, not under this project's Mozilla Public License.
