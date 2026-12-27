# SPDX-License-Identifier: MPL-2.0
#
# Built from a source tarball of the repository (git archive), with the crates fetched by Cargo:
# the CI's container has the network. The tarball's top directory is %{name}-%{version}.

Name:           qemu-dbus-webrtc
Version:        0.13.0
Release:        1%{?dist}
Summary:        WebRTC console for QEMU virtual machines
License:        MPL-2.0
URL:            https://github.com/ameleo/qemu-dbus-webrtc
Source0:        %{name}-%{version}.tar.gz
# The account, also in the tarball: a source of its own, which %%pre takes in when built.
Source1:        qemu-dbus-webrtc.sysusers
Source3:        qemu-dbus-webrtc.tmpfiles
Source4:        qdw-adapter-libvirt.sysusers

ExclusiveArch:  x86_64

BuildRequires:  cargo >= 1.89
BuildRequires:  rust >= 1.89
BuildRequires:  clang-devel
BuildRequires:  libva-devel
BuildRequires:  libvpx-devel
BuildRequires:  opus-devel
BuildRequires:  pkgconfig
# The host's TPM, for its certificate to a broker (tss-esapi); the library is required by rpm.
BuildRequires:  tpm2-tss-devel
BuildRequires:  systemd-rpm-macros
# The SELinux policy module (the selinux subpackage).
BuildRequires:  selinux-policy-devel
BuildRequires:  bzip2

# The VA driver of the GPU encodes the video: Intel's (iHD, from RPM Fusion) or Mesa's.
Recommends:     (intel-media-driver or mesa-va-drivers)
# The VMs are found through their manager's adapter: libvirt's is a subpackage.
Recommends:     %{name}-adapter-libvirt
# Under SELinux's targeted policy, libvirt's D-Bus display and the service need its module.
Requires:       (%{name}-selinux = %{version}-%{release} if selinux-policy-targeted)
%{?sysusers_requires_compat}

# Rust's release profile: no separate debug information to extract.
%global debug_package %{nil}

%description
qemu-dbus-webrtc serves the console of QEMU virtual machines (screens, sound, keyboard and
pointer, clipboard, printers, cameras, USB devices) over WebRTC, from QEMU's D-Bus display,
with the video encoded on the GPU (AV1, HEVC, VP9 through VA-API) or on the CPU (VP9).

%package selinux
Summary:        SELinux policy module for qemu-dbus-webrtc
BuildArch:      noarch
Requires:       selinux-policy-targeted
%selinux_requires_min

%description selinux
The targeted policy's module for libvirt's D-Bus display, which the distribution's policy does
not cover (each VM's dbus-daemon, the GPU render node of gl='yes'), and a domain of its own for
qemu-dbus-webrtc, with types for its configuration, certificate, state and adapters' socket,
and one each for the libvirt adapter and the GPU metrics service.

%package adapter-libvirt
Summary:        libvirt's VMs for qemu-dbus-webrtc
Requires:       %{name} = %{version}-%{release}
Requires:       libvirt-dbus
%{?sysusers_requires_compat}

%description adapter-libvirt
The VM adapter for libvirt: announces the domains with a D-Bus display to qemu-dbus-webrtc,
follows their changes, starts, resets and powers them off through libvirt-dbus.

%package gpu-metrics
Summary:        GPU metrics for qemu-dbus-webrtc
Requires:       %{name} = %{version}-%{release}

%description gpu-metrics
The metrics of the host's GPUs, for all processes and VMs (encoding, the guests' rendering): the
engines' busy time, the memory in use, frequency, temperature, fans and energy. An optional
service of its own, which holds the capability they take (CAP_PERFMON); qemu-dbus-webrtc puts
them with its own metrics. The engines, the memory and the frequency are for Intel GPUs on the
i915 driver.

%prep
%autosetup -p1

%build
# The commit the tarball comes from, logged by the server at startup.
%{?commit:export QDW_COMMIT=%{commit}}
cargo build --release --locked -p qemu-dbus-webrtc -p qdw-adapter-libvirt -p qdw-gpu-metrics
make -C packaging/selinux -f %{_datadir}/selinux/devel/Makefile qemu-dbus-webrtc.pp
bzip2 -9c packaging/selinux/qemu-dbus-webrtc.pp > qemu-dbus-webrtc.pp.bz2

%install
install -D -m 0755 target/release/qemu-dbus-webrtc %{buildroot}%{_bindir}/qemu-dbus-webrtc
install -D -m 0644 packaging/qemu-dbus-webrtc.service %{buildroot}%{_unitdir}/qemu-dbus-webrtc.service
install -D -m 0644 %{SOURCE1} %{buildroot}%{_sysusersdir}/qemu-dbus-webrtc.conf
install -D -m 0755 target/release/qdw-adapter-libvirt %{buildroot}%{_bindir}/qdw-adapter-libvirt
install -D -m 0644 packaging/adapters/qdw-adapter-libvirt.service %{buildroot}%{_unitdir}/qdw-adapter-libvirt.service
install -D -m 0644 %{SOURCE4} %{buildroot}%{_sysusersdir}/qdw-adapter-libvirt.conf
install -D -m 0644 packaging/adapters/qdw-adapter-libvirt-dbus.conf %{buildroot}%{_datadir}/dbus-1/system.d/qdw-adapter-libvirt.conf
install -D -m 0755 target/release/qdw-gpu-metrics %{buildroot}%{_bindir}/qdw-gpu-metrics
install -D -m 0644 packaging/gpu-metrics/qdw-gpu-metrics.service %{buildroot}%{_unitdir}/qdw-gpu-metrics.service
install -D -m 0644 packaging/gpu-metrics/qdw-gpu-metrics.socket %{buildroot}%{_unitdir}/qdw-gpu-metrics.socket
install -D -m 0644 %{SOURCE3} %{buildroot}%{_tmpfilesdir}/qemu-dbus-webrtc.conf
install -D -m 0640 config.example.toml %{buildroot}%{_sysconfdir}/qemu-dbus-webrtc/config.toml
install -d -m 0750 %{buildroot}%{_sysconfdir}/qemu-dbus-webrtc/tls
install -D -m 0644 qemu-dbus-webrtc.pp.bz2 %{buildroot}%{_datadir}/selinux/packages/targeted/qemu-dbus-webrtc.pp.bz2
# The interface, for the policies of other confined adapters (docs/deployment.md).
install -D -m 0644 packaging/selinux/qemu-dbus-webrtc.if %{buildroot}%{_datadir}/selinux/devel/include/distributed/qemu-dbus-webrtc.if

%pre
%sysusers_create_compat %{SOURCE1}

%post
%tmpfiles_create qemu-dbus-webrtc.conf
%systemd_post qemu-dbus-webrtc.service

%preun
%systemd_preun qemu-dbus-webrtc.service

%postun
%systemd_postun_with_restart qemu-dbus-webrtc.service

%pre adapter-libvirt
%sysusers_create_compat %{SOURCE4}

%post adapter-libvirt
%systemd_post qdw-adapter-libvirt.service

%preun adapter-libvirt
%systemd_preun qdw-adapter-libvirt.service

%postun adapter-libvirt
%systemd_postun_with_restart qdw-adapter-libvirt.service

%post gpu-metrics
%systemd_post qdw-gpu-metrics.socket qdw-gpu-metrics.service

%preun gpu-metrics
%systemd_preun qdw-gpu-metrics.socket qdw-gpu-metrics.service

%postun gpu-metrics
%systemd_postun_with_restart qdw-gpu-metrics.service

%pre selinux
%selinux_relabel_pre -s targeted

%post selinux
%selinux_modules_install -s targeted %{_datadir}/selinux/packages/targeted/qemu-dbus-webrtc.pp.bz2

%postun selinux
%selinux_modules_uninstall -s targeted qemu-dbus-webrtc

%posttrans selinux
%selinux_relabel_post -s targeted

%files
%license LICENSE
%doc README.md ARCHITECTURE.md config.example.toml docs
%{_bindir}/qemu-dbus-webrtc
%{_unitdir}/qemu-dbus-webrtc.service
%{_sysusersdir}/qemu-dbus-webrtc.conf
%{_tmpfilesdir}/qemu-dbus-webrtc.conf
%dir %attr(0755,root,root) %{_sysconfdir}/qemu-dbus-webrtc
# Read by the service's account, as the certificate and key in tls/ (named in [listen]).
%config(noreplace) %attr(0640,root,qemu-dbus-webrtc) %{_sysconfdir}/qemu-dbus-webrtc/config.toml
%dir %attr(0750,root,qemu-dbus-webrtc) %{_sysconfdir}/qemu-dbus-webrtc/tls

%files adapter-libvirt
%license LICENSE
%{_bindir}/qdw-adapter-libvirt
%{_unitdir}/qdw-adapter-libvirt.service
%{_sysusersdir}/qdw-adapter-libvirt.conf
%{_datadir}/dbus-1/system.d/qdw-adapter-libvirt.conf

%files gpu-metrics
%license LICENSE
%{_bindir}/qdw-gpu-metrics
%{_unitdir}/qdw-gpu-metrics.service
%{_unitdir}/qdw-gpu-metrics.socket

%files selinux
%license LICENSE
%{_datadir}/selinux/packages/targeted/qemu-dbus-webrtc.pp.bz2
%{_datadir}/selinux/devel/include/distributed/qemu-dbus-webrtc.if

%changelog
* Mon Dec 28 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.13.0-1
- A broker may limit what a session exchanges with its VM
- A local user can no longer cut the libvirt adapter off from the system bus
- The HTTPS server orders the cipher suites, resumes no session and sends HSTS

* Sun Dec 27 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.12.2-1
- The service opens the GPUs' nodes and /dev/tpmrm0 only, and no longer sees other processes
- No core dump of the service is kept
- The packages are signed

* Thu Dec 24 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.12.1-1
- Bounds on what a client's camera makes the server decode and hold

* Thu Dec 24 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.12.0-1
- New subpackage gpu-metrics: the GPU's metrics, from an optional service
- --record and [video] record are removed: a configuration that has one is refused
- Bounds on what clients, guests and unauthenticated connections make the server hold
- The host's certificate is renewed without ending the sessions a broker relays
- Clients on the host's own network go up to the codec's highest level

* Mon Dec 21 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.11.0-1
- [video] framerate, from 1 to 240, and the guest's refresh rate through UIInfo.Apply
- Transfers hold what the link drains in 40 ms, from 64 KiB to 1 MiB, not the estimate
- The QEMU patches apply to QEMU 11.2.0; no STUN by default with a broker
- Bounds on clipboard reads, file lists and QMP answers

* Thu Dec 17 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.10.0-1
- A server reached directly serves qdw-web's portal, signed in by a session cookie
- The portal's native client button links to the server (qdwc://connect?server=)
- A VM's console moves to /portal/desktop/<uuid>/; qdw-web 0.3.0

* Wed Dec 16 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.9.0-1
- The broker may withdraw a user's access during a session (Close REVOKED)
- The bandwidth estimate stops at the encoder's floor (str0m from the Ameleo fork)
- The web client's connection quality figures cover the last 5 seconds

* Wed Dec 16 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.8.1-1
- The guest agent protocol crate moves into the server repository

* Tue Dec 15 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.8.0-1
- Printer scanners (eSCL) relayed to the guest, without the guest agent
- User input and the video ahead of data channel transfers
- Web client bitrate counts all the page receives
- Guest with its screens off woken when its user connects

* Tue Dec 15 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.7.0-1
- Client IPP printers as IPP-over-USB printers, without the guest agent
- Map of the VM's USB slots sent to the user's client
- Printers through the guest agent removed
- Web client NumLock resynchronised before keypad input

* Mon Dec 14 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.6.0-1
- VM managers through adapters; qdw-adapter-libvirt in its own subpackage
- VM power states reported to the broker as they change
- Client cameras as emulated UVC webcams, without the guest agent
- Pointer on every screen through QEMU's tablet (QEMU patch 0005)
- Service under its own account, confined by SELinux; the selinux subpackage
- Stricter password sign-ins, with throttling and a session lifetime

* Tue Dec 08 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.5.0-1
- USB redirection to the VM's usb-redir slots (security keys first)
- Client drive redirection removed
- Reworked console bar and details panel

* Sun Dec 06 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.4.2-1
- The host's metrics read by the connection broker over the control stream

* Sat Dec 05 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.4.1-1
- AltGr from a Windows client into a Linux guest (@, € and the others typed)
- TLS on aws-lc-rs with a hybrid post-quantum key exchange
- The video encoders from qdw-video 0.2.0; the bitrate kept within max_bitrate
- A guest's file list with a path out of the copied set refused
- A metric of the viewer sessions by the video they receive

* Mon Nov 30 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.4.0-1
- One UDP port for every session ([listen] udp_port)
- Metrics in the OpenMetrics format, off by default ([metrics] listen)
- Sign-ins and sessions in the Linux audit trail; the service takes CAP_AUDIT_WRITE
- Logs with their syslog priority under systemd
- Shadowing with the guest's user's consent; resetting the VM from the page
- The guest agent told when its user leaves; the media's path told to the broker
- The server's own ACME client removed: give it the certificate as files

* Wed Nov 18 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.3.0-1
- Serving through a connection broker, the host connecting out
- The host's certificate from the broker's ACME server, its key in the TPM
- TURN relays, and offers that require one
- Screens shown as soon as decoded; quality dot without the freezes; 96 dpi screens
- The console page in the qdw-web crate, with a fixed policy
- zbus 6

* Mon Nov 16 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.2.0-1
- Web page redone: toolbar, connection details, reconnection, English and French
- All monitors in Chrome and Edge, file drop, every key to the guest in full screen
- Accounts, each with the VMs it may open
- Clients outside the host's network: STUN (Google's by default), or forwarded UDP ports
- Plain virtio-vga with blob scanouts, imported by the GPU and kept between flips
- OpenGL framebuffers encoded the right way up; missed screen layouts asked again

* Sun Nov 15 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.1.3-1
- Keep the client files the guest locked readable after the guest copies something else
- Documentation: why the project exists, and links to the guest agents and their protocol

* Sat Nov 14 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.1.2-1
- Encode in variable bitrate on the GPU: no more filler data on still screens nor frame rate
  collapse to 4 fps
- Take the guest agent's D-Bus contract from ameleo-display-protocol
- Log identical scanouts at debug level, and the version and commit at startup

* Sat Nov 14 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.1.1-1
- On a narrow link, drop frames while the encoder is ahead of its bitrate, rather than let
  the sender's queue delay the picture and the sound
- Aim the video at 85 % of what the bandwidth estimate leaves after the sound
- Take a bandwidth estimate that came within 500 ms of the last bitrate change
- Log the estimate, the bitrate asked of each screen and the frames dropped

* Sat Nov 14 2026 Mickaël Bourneuf <mickael.bourneuf@ameleo.fr> - 0.1.0-1
- First release
