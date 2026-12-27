# Running as a systemd service (Enterprise Linux 10)

Each release provides an RPM for Enterprise Linux 10 (Rocky, Alma, RHEL) on the
[releases page](https://github.com/ameleo/qemu-dbus-webrtc/releases). It installs the
`qemu-dbus-webrtc` service, with systemd sandboxing. The service runs as a dedicated
`qemu-dbus-webrtc` user in these groups:

| Group | For |
|---|---|
| `qemu` | VM QMP sockets and display buses |
| `render` | The GPU |

It is not in the group `libvirt`, which is root on the host, and makes no call to the VM
manager: the VM manager's adapter, a service of its own, lists and starts the VMs (see
[VM managers](configuration.md#vm-managers)).

The configuration file is `/etc/qemu-dbus-webrtc/config.toml`. The RPM installs it from
[config.example.toml](../config.example.toml), whose password hashes are placeholders. The
service refuses to start until each one is a real hash or removed.

1. Install the package and the certificate:

   ```
   dnf install ./qemu-dbus-webrtc-<version>-1.el10.x86_64.rpm
   install -m 0640 -g qemu-dbus-webrtc cert.pem key.pem /etc/qemu-dbus-webrtc/tls/
   ```

2. Hash a password with `qemu-dbus-webrtc hash-password`, then edit
   `/etc/qemu-dbus-webrtc/config.toml`. It has two placeholder `password` values, in `[auth]`
   and in the `alice` `[[account]]` entry. Replace each with a real hash, or remove the entry,
   and list the VMs each account may open (see [Accounts](configuration.md#accounts)).

3. Start the service:

   ```
   systemctl enable --now qemu-dbus-webrtc
   ```

4. For libvirt's VMs, install and start its adapter:

   ```
   dnf install ./qemu-dbus-webrtc-adapter-libvirt-<version>-1.el10.x86_64.rpm
   systemctl enable --now qdw-adapter-libvirt
   ```

   It runs as its own `qdw-adapter-libvirt` user, a member of `qemu-dbus-webrtc-adapters` (which
   reaches the server's socket in `/run/qemu-dbus-webrtc`). It is not in the group `libvirt`
   either: a D-Bus policy ([qdw-adapter-libvirt-dbus.conf](../packaging/adapters/qdw-adapter-libvirt-dbus.conf))
   lets it list the domains, read their definition, state and properties, start, reset and
   power them off, and nothing else. An adapter of another VM manager joins the same group.

5. For the GPUs' metrics, if you monitor the host, install and start their service (see
   [GPU metrics](configuration.md#gpu-metrics)):

   ```
   dnf install ./qemu-dbus-webrtc-gpu-metrics-<version>-1.el10.x86_64.rpm
   systemctl enable --now qdw-gpu-metrics.socket
   ```

**Checking the packages.** The RPMs are signed from 0.12.2 on. Import the key once, then
check the packages before installing them; each line must end with `digests signatures OK`
(`LC_ALL=C` keeps the messages in English, whatever the system's language):

```
rpm --import https://raw.githubusercontent.com/ameleo/qemu-dbus-webrtc/main/packaging/signing/RPM-GPG-KEY-qemu-dbus-webrtc
LC_ALL=C rpmkeys --checksig qemu-dbus-webrtc*.rpm
```

The key's fingerprint is `9C7A 62A1 4505 EC7F F818 ADA3 7B84 EE4C 0C30 F9FF`. `digests OK` alone means that the package is not signed.

With the GitHub CLI, a package can also be traced to the workflow and the commit that built it:

```
gh attestation verify qemu-dbus-webrtc-<version>-1.el10.x86_64.rpm --repo ameleo/qemu-dbus-webrtc
```

Each release also lists what its programs are made of (SBOM, CycloneDX): one `.cdx.json` file for
each, with its Rust dependencies. The system libraries they load are the RPM's own dependencies
(`rpm -qp --requires`).

For libvirt VMs, libvirt must let the service's account onto each VM's private display bus,
which stock libvirt keeps to the QEMU user and root. Rebuild libvirt with the patch in
[packaging/libvirt](../packaging/libvirt), then add to `/etc/libvirt/qemu.conf`:

```
dbus_allowed_users = [ "qemu-dbus-webrtc" ]
```

restart `virtqemud`, and shut down then start the VMs already running. Without the patch, run
the service as root instead (a drop-in with `User=root` and `Group=root`), which gives up the
protection of its own account.

For VMs reached through their QMP socket (an adapter's `qmp` display, or
`[[vm]] qmp`), the socket must be writable by the service user, as `connect()` requires write
access.

**The devices it may open.** The unit lets the service open the GPUs' nodes (`/dev/dri`) and the
TPM `/dev/tpmrm0`, nothing else. A `[broker] tpm` that names another device needs a drop-in
(`systemctl edit qemu-dbus-webrtc`) with its `DeviceAllow=`.

**Behind a broker, no TCP port.** The host then connects to the broker and accepts no TCP
connection. A drop-in can hold it to that:

```
[Service]
SocketBindDeny=tcp
```

Leave it out if the server listens itself, for its own page or for its metrics.

**No core dump.** If the service crashes, systemd logs the crash but keeps no copy of its memory,
which can hold passwords, keys and pictures of the users' screens. To analyse a crash that comes
back, allow core dumps for a while with a drop-in, on a host without real users if possible:

```
[Service]
LimitCORE=infinity
```

`coredumpctl info qemu-dbus-webrtc` then shows the crash. Once done, remove the drop-in, restart
the service and delete its files from `/var/lib/systemd/coredump`.

## The VMs' network

The console does not use the VMs' network: any setup works, and the choice is yours. One thing to
know about QEMU's user-mode network (libvirt's `<interface type='user'>`, QEMU's `-netdev user`):
QEMU opens the guest's connections itself, as a process of the host. By default, the guest then:

- reaches the services that listen on the host's loopback only, at `10.0.2.2` (a database on
  `127.0.0.1`, for example);
- reaches the local network from the host's address: the host's firewall sees these connections
  as the host's own.

## SELinux

Enterprise Linux's targeted policy does not cover libvirt's D-Bus display: each VM's private
`dbus-daemon`, which libvirt starts in the VM's domain (`svirt_t`), may not run, and virtqemud
may not open the GPU render node of `gl='yes'`. With SELinux enforcing, no D-Bus display works,
with or without qemu-dbus-webrtc. The `qemu-dbus-webrtc-selinux` package, installed with the
service where the targeted policy is, adds a module for it
([packaging/selinux](../packaging/selinux/qemu-dbus-webrtc.te)).

The module also confines the service to a domain of its own, `qemu_dbus_webrtc_t`, with these
types:

| Path | Type | The service |
|---|---|---|
| `/usr/bin/qemu-dbus-webrtc` | `qemu_dbus_webrtc_exec_t` | Runs from it |
| `/etc/qemu-dbus-webrtc` | `qemu_dbus_webrtc_conf_t` | Reads |
| `/etc/qemu-dbus-webrtc/tls` | `qemu_dbus_webrtc_cert_t` | Reads (systemd too, for a credential) |
| `/var/lib/qemu-dbus-webrtc` | `qemu_dbus_webrtc_var_lib_t` | Reads and writes |
| `/run/qemu-dbus-webrtc` | `qemu_dbus_webrtc_runtime_t` | Creates the adapters' socket in it |

libvirt's adapter runs in a domain of its own too, `qdw_adapter_libvirt_t`
(`/usr/bin/qdw-adapter-libvirt`, `qdw_adapter_libvirt_exec_t`): it may talk to libvirt-dbus and
connect to the server's socket, nothing else. An adapter run by systemd from `/usr/bin` without
a domain of its own runs as `unconfined_service_t`, which may connect to the socket but may not
send libvirt-dbus a message. A confined adapter of another VM manager gets the socket from the
module's interface:

```
qemu_dbus_webrtc_stream_connect(my_adapter_t)
```

The GPU metrics service has its own as well, `qdw_gpu_metrics_t` (`/usr/bin/qdw-gpu-metrics`,
`qdw_gpu_metrics_exec_t`): it may read the GPUs and their performance counters, and answer the
server on `/run/qdw-gpu-metrics.sock`, nothing else.

The server may listen on the HTTP ports (`http_port_t`: 443, 8443...) and any port from 1024 to 32767,
and connect to the same. A port outside them, for `[listen]` or a broker, needs its type:

```
semanage port -a -t http_port_t -p tcp 4443
```

A binary installed elsewhere than `/usr/bin` runs outside the domain, and is refused its own
files: label it, as `restorecon` does not know it.

```
semanage fcontext -a -t qemu_dbus_webrtc_exec_t '/opt/qemu-dbus-webrtc/qemu-dbus-webrtc'
restorecon /opt/qemu-dbus-webrtc/qemu-dbus-webrtc
```

VM disks outside libvirt's own directories need libvirt's image type, for libvirt to label
them for their VM:

```
semanage fcontext -a -t virt_image_t '/srv/disks(/.*)?'
restorecon -R /srv/disks
```

A denial shows in `ausearch -m avc,user_avc -ts recent` (the VMs' buses log theirs in the
journal, `dbus-daemon`).

## Certificate

`[listen]` names the certificate and private key, in `/etc/qemu-dbus-webrtc/tls/`: root writes
them, the service's group reads them. A host behind a broker has none (the broker refuses them).
The service picks up a renewed certificate on `systemctl restart qemu-dbus-webrtc`. Connected clients reconnect by themselves after the
restart, to a guest session locked as on any departure.

**HTTPS only (HSTS).** The server tells browsers to reach its host name in HTTPS only, for a year
after each visit. Browsers apply this to every port of that name, and no longer let users pass a
certificate error on it. So give the server a name of its own if the same name also serves plain
HTTP pages, and renew the certificate before it expires. Subdomains are not affected, and browsers
ignore it for an IP address or a certificate they do not trust.

**Sealing the key to the TPM.** With a TPM 2.0, the key can be sealed to the machine, so that a
copy of the disk or a backup does not expose it:

```
systemd-creds encrypt --with-key=tpm2 --name=key.pem /etc/qemu-dbus-webrtc/tls/key.pem /etc/qemu-dbus-webrtc/tls/key.pem.cred
shred -u /etc/qemu-dbus-webrtc/tls/key.pem
systemctl edit qemu-dbus-webrtc
```

with this drop-in, so that systemd decrypts the key for the service at each start:

```
[Service]
LoadCredentialEncrypted=key.pem:/etc/qemu-dbus-webrtc/tls/key.pem.cred
```

and, in `config.toml`, the key taken from the service's credentials, whose directory systemd
names after the unit:

```
[listen]
key = "/run/credentials/qemu-dbus-webrtc.service/key.pem"
```

Also delete the original `key.pem` that was copied into `tls/` (`shred -u key.pem`), and any other
copy in clear: sealing only protects the copy the service uses.

**Renewing with certbot.** Copy the renewed files into place, then restart the service. A deploy
hook does it: `/etc/letsencrypt/renewal-hooks/deploy/qemu-dbus-webrtc`, executable. Certbot runs
it for every certificate it renews, so the hook only deploys the server's own (`vdi.example.com`
here):

```
#!/bin/sh
set -e
[ "$RENEWED_LINEAGE" = /etc/letsencrypt/live/vdi.example.com ] || exit 0
install -m 0640 -g qemu-dbus-webrtc "$RENEWED_LINEAGE/fullchain.pem" /etc/qemu-dbus-webrtc/tls/cert.pem
install -m 0640 -g qemu-dbus-webrtc "$RENEWED_LINEAGE/privkey.pem" /etc/qemu-dbus-webrtc/tls/key.pem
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

## Logs

The service logs to the journal, which hands each line on to syslog (rsyslog on Enterprise
Linux, in `/var/log/messages`). Each line carries its syslog priority: `err` for an error,
`warning` for a warning, `info` for information, and `debug` for debugging and tracing. A line keeps its context in its text (`vm=`,
`user=`, `peer=`...), so that a remote syslog server or a SIEM that receives only the message
still has it.

```
journalctl -u qemu-dbus-webrtc -p warning     # warnings and errors only
journalctl -u qemu-dbus-webrtc -g 'wrong user' # refused sign-ins
```

`RUST_LOG` sets the level (`info` by default), for example `RUST_LOG=debug` in a drop-in's
`Environment=`. Run by hand in a terminal, the server prints the usual colored lines instead.

## Audit trail

The service records its users' sign-ins and sessions in the Linux audit trail, which auditd
keeps, as sshd records its own. It takes the `CAP_AUDIT_WRITE` capability, which the packaged
service grants, and nothing else, and the host's user namespace: the kernel refuses the events
of a process in another (a container with its own). The service logs the first failure of each
kind. The capability lets the service write any user record, as it lets sshd: the kernel still
stamps each record with the process's real identity.

| Message | When |
|---|---|
| `USER_AUTH` | A password checked: `res=success` or `res=failed` |
| `USER_ACCT` | A client refused a VM (`op=vm`), watching its session without the right to (`op=shadow`), or without its guest user's consent (`op=consent`): `res=failed` |
| `USER_LOGIN`, `USER_LOGOUT` | A session's start and end: `op=login` for its user, `op=shadow` for a client watching it |
| `USER_DEVICE` | A client's USB device attached to the VM (`op=usb-attach`, `res=failed` when refused) or taken out (`op=usb-detach`): `device` its vendor and product ids and name, as the client gives them, `resrc` the VM's slot. Its cameras and printers too, with the ids of the emulated device; a camera the guest keeps for its client to come back is taken out after the session's end |

Each record but `USER_AUTH` names the VM: `vm` its name, `uuid` its UUID, `?` when the server
does not know it.

```
ausearch -m USER_AUTH,USER_ACCT -sv no -i      # refused sign-ins and accesses
ausearch -m USER_LOGIN,USER_LOGOUT -ts today -i # today's sessions
ausearch -m USER_DEVICE -ts today -i            # today's USB devices
```

`addr` is the client's address as the service sees it: the reverse proxy's behind one, and none
(`?`) behind a connection broker, which keeps the client's in its own records. Behind a broker,
`acct` is the identity the broker gives. When auditd falls behind and the kernel's audit backlog
is full, the kernel holds the service's audit thread (up to its `backlog_wait_time`), which can
delay `systemctl stop`.
