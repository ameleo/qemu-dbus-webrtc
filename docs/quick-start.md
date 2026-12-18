# Quick start

This quick start uses direct access: the host serves its own page and accounts. It is meant
for trials and testing, and is the way to try the project, as no broker is distributed with it.
The recommended deployment puts the hosts behind a connection broker
([configuration.md](configuration.md#connection-broker)).

## Requirements

| | Packages |
|---|---|
| Runtime | libva with the GPU's VA driver (Intel `iHD`, or Mesa for AMD), libvpx, libopus; libvirt-dbus for libvirt's adapter |
| Build | The same libraries' development files, and libclang for the generated bindings |

**QEMU:** a stock QEMU works; no patch is required. The patches in
[../packaging/qemu](../packaging/qemu) fix specific issues:

| Patch | Needed for | Without it | Upstream |
|---|---|---|---|
| 0001 | A 2D virtio-vga with `blob=on` | The picture freezes | Yes, in QEMU 11.2 |
| 0002 | A Windows guest with a GL virtio-gpu | QEMU aborts when the guest reloads its display driver | No |
| 0003 | Windows with several monitors | Windows cannot tell the screens apart | No |
| 0004 | Windows at 3840x2160 | Windows may drop the requested mode | No |
| 0005 | Several monitors | The pointer reaches the first screen only | No |
| 0006 | A guest that drives fewer outputs than it has (Windows' installer) | The pointer stops short of the screen's right edge | No |

**libvirt:** to run the service under its own account rather than root, libvirt needs the patch
in [../packaging/libvirt](../packaging/libvirt) and `dbus_allowed_users = [ "qemu-dbus-webrtc" ]` in
`/etc/libvirt/qemu.conf`.

### Enterprise Linux 10

Enterprise Linux 10's own QEMU (`qemu-kvm` 10.1) has the D-Bus display, but its two modules are
not in the repositories enabled by default. On Rocky Linux and AlmaLinux they are in `devel`,
which is meant for building packages: enable it for this command only.

```
dnf install --enablerepo=devel qemu-kvm-ui-dbus qemu-kvm-audio-dbus
/usr/libexec/qemu-kvm -display help
```

`dbus` is then among the display types. The modules load into that QEMU, but no session has been
tested with it yet: the project is tested with QEMU 11.1. It is built without virgl, so it has no
`virtio-vga-gl`: set `accel3d='no'` below for a Linux guest too, which then draws its desktop on
the CPU.

With SELinux enforcing, the distribution's policy refuses libvirt's D-Bus display. Install the
`qemu-dbus-webrtc-selinux` package of the
[releases page](https://github.com/ameleo/qemu-dbus-webrtc/releases), even to run a server built
from source ([deployment.md](deployment.md#selinux)).

## Prepare a VM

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

A host without GL needs `gl` off: see [guests.md](guests.md#a-host-without-gl). For
USB redirection, add `usb-redir` slots: see [guests.md](guests.md#usb-devices).

## Build and run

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

> **Test environment only.** The next steps listen on every address and run as root: use a
> trusted network, and do not expose the port. The packaged service runs under accounts of its
> own, confined by SELinux ([deployment.md](deployment.md)), and the recommended deployment
> puts the hosts behind a connection broker.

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
   [deployment.md](deployment.md)):

   ```
   mkdir -p /run/qemu-dbus-webrtc
   target/release/qemu-dbus-webrtc --config config.toml
   target/release/qdw-adapter-libvirt
   ```

6. Open `https://<host>:8090/`, sign in, and open a desktop from the list. A VM's console is
   also `https://<host>:8090/vm/<name>/`, where `<name>` is the libvirt domain's name, or its
   UUID (`virsh domuuid <name>` prints it). A domain that is off starts.

The same address opens in the native client,
[qdw-client](https://github.com/ameleo/qdw-client) (Windows, pre-release), which adds USB devices
and printers.

One server handles all the VMs of its host. It finds them through the VM managers' adapters
(libvirt's domains with `<graphics type='dbus'/>`, or another manager's VMs), or a static list
(`[[vm]]`).
