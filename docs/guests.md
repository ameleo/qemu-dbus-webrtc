# Guest setup notes

## A guest that suspends itself

A guest may suspend itself (S3) when idle, to save the host's energy. By default, QEMU resets its
virtio devices when the guest wakes, which destroys the virtio-gpu's display resources. A Linux
guest's driver expects to find them, and shows nothing more. QEMU reports "Display output is not
active", even for a text console
([QEMU #2520](https://gitlab.com/qemu-project/qemu/-/work_items/2520)).

The fix is QEMU's `x-pcie-pm-no-soft-reset` property. It makes the device advertise
No_Soft_Reset (PCIe power management), so QEMU keeps the device as it is. Three conditions:

- QEMU 9.1 or later. Older versions refuse to start the VM with the property.
- A Linux 6.8 or later guest kernel. Earlier kernels reset the device themselves on resume,
  whatever No_Soft_Reset says.
- The video device must sit behind a PCIe port. QEMU only gives the device this register there,
  not on the root bus, where libvirt places the video device by default.

With libvirt, put the video device on a free `pcie-root-port`'s bus and set the property:

```xml
<domain type='kvm' xmlns:qemu='http://libvirt.org/schemas/domain/qemu/1.0'>
  ...
    <video>
      <model type='virtio' heads='2' primary='yes'>
        <acceleration accel3d='yes'/>
      </model>
      <alias name='ua-gpu'/>
      <address type='pci' domain='0x0000' bus='0x07' slot='0x00' function='0x0'/>
    </video>
  ...
  <qemu:override>
    <qemu:device alias='ua-gpu'>
      <qemu:frontend>
        <qemu:property name='x-pcie-pm-no-soft-reset' type='bool' value='true'/>
      </qemu:frontend>
    </qemu:device>
  </qemu:override>
</domain>
```

Tested with a Fedora guest (GNOME, virtio-vga-gl) and QEMU 11.1: suspended, woken, display back.

A Windows guest does not need this. Its driver (viogpudo) initializes the device again when it
wakes. Tested with Windows 11, virtio-vga on the root bus, without the property.

## A GPU in the guest

A GPU passed through to the VM (VFIO) works alongside the virtio-gpu display the server streams,
with no change to the server. Tested with an Intel Arc A380, no monitor attached, in a Windows 11
guest: Windows ran its applications on the Arc (Chrome's GPU acceleration included), while the
server streamed the virtio-gpu display as usual.

Not taken further:

- With the host's only GPU passed through, the server encoded on the CPU (VP9 with libvpx), which
  then shared the cores with the VM.
- Video playback gained nothing: the guest composes its desktop in software and copies the frames
  to the virtio-gpu display either way. Only heavy 3D should gain; it was not measured.
- One GPU for several VMs needs SR-IOV (Intel Arc Pro B-series, Flex), which the A380 does not
  have. Not tested yet.

## A host without GL

Without GL on the host, the VM's virtio-gpu needs `gl` off. Before QEMU 11.2, it also needs
`blob` off: without GL, QEMU 11.1 hands over file descriptor 0 for a blob resource instead of its
memory.

## USB devices

A user's USB devices (with the native client) reach the guest through `usb-redir` slots, one
device per slot. The VM's definition decides: without slots, a VM takes no USB device, camera nor
printer, whatever a connection broker allows. This is the strictest setting. Otherwise, give the VM
a USB controller and as many slots as devices a user may attach at once, each a `usb-redir` device
whose character device is on the D-Bus display, named `org.qemu.usbredir`:

```xml
<controller type='usb' model='qemu-xhci'/>
<redirdev bus='usb' type='dbus'>
  <source channel='org.qemu.usbredir'/>
</redirdev>
<redirdev bus='usb' type='dbus'>
  <source channel='org.qemu.usbredir'/>
</redirdev>
```

A slot nobody uses is not on the guest's USB bus. Slots may also be added to a running VM
(`virsh attach-device --live`): the server looks them up each time a device comes.

The client's cameras and printers take these slots too, one each: cameras as USB webcams (UVC),
printers as IPP-over-USB printers, both emulated by the server. Give the VM a slot for each
camera and printer a user may bring, besides their USB devices.

To restrict what the guest may take, add a `<redirfilter>`: QEMU checks each device against it,
from the device's own descriptors. For example, YubiKeys, the client's cameras and its printers
only (the filter checks each interface of a composite device: a camera's are video, class
`0x0e`, a printer's are printer, class `0x07`):

```xml
<redirfilter>
  <usbdev vendor='0x1050' allow='yes'/>
  <usbdev class='0x0e' allow='yes'/>
  <usbdev class='0x07' allow='yes'/>
  <usbdev allow='no'/>
</redirfilter>
```

### Printers

The printers a user chooses in the native client reach the guest as USB printers that speak IPP
(IPP over USB), with the real printer's name, identity and options. The guest installs them
with its own driverless printing, nothing to add to the guest image:

- **Windows** 10 21H2 and later, Windows 11: the Microsoft IPP Class Driver creates the queue
  when the printer is plugged in. The Microsoft Store may add the manufacturer's Print Support
  App, as for the same printer plugged in by USB.
- **Linux**: ipp-usb (package `ipp-usb`) publishes the printer to CUPS, which creates a
  driverless queue.

Validated with real printers: a Windows 11 guest prints; a Fedora guest adds the printers and
reads their attributes, a test page through it not yet tried. Not yet tested either: Windows
Server guests, where the Store does not add the Print Support App and the class driver prints
alone. See
[IPP printers](design/ipp-printers.md) for how the server plays the printer.

### Scanners

A printer that also scans, chosen with its scanner in the native client, reaches the guest as
one USB device that prints and scans (eSCL over IPP over USB), in the same slot. The guest
installs the scanner with its own driverless support too:

- **Windows** 11: the Microsoft eSCL Class Driver, built in, adds the scanner.
- **Linux**: ipp-usb publishes the scanner, which SANE reaches through sane-airscan.

Validated with a real HP printer: a Windows 11 guest and a Fedora guest (KDE's Skanpage) scan.

## The pointer

The pointer goes through QEMU's tablet, not the guest agent: the agent is not always there
(before the user logs on, on the Windows secure desktop for Ctrl+Alt+Del and UAC prompts, while
it starts or restarts, in a guest that has none), and the pointer must work everywhere, as on a
physical PC.

QEMU's D-Bus `SetAbsPosition` takes a position in one console's surface, so it only reaches one
screen. With QEMU patch 0005 (`packaging/qemu`), `SetAbsPositionIn` takes a position spread over
the tablet's whole range, and the server uses it: the tablet then reaches every screen. The guest spreads the tablet over its whole desktop, as the user laid the screens out;
the server learns that layout from where the guest then draws its pointer, and follows it when
the user changes it. The guest's layout is the reference, as on a physical PC. The server logs
`pointer places_anywhere=true` when a VM's QEMU has the method.

Give the VM a USB tablet, and no virtio one: QEMU sends the pointer to the absolute device the
guest took last, so with both, it may go to either. The tablet takes a port of the USB
controller, besides the `usb-redir` slots:

```xml
<controller type='usb' model='qemu-xhci' ports='9'/>
<input type='tablet' bus='usb'>
  <address type='usb' bus='0' port='9'/>
</input>
```

The guest takes it with its own HID driver: nothing to install on Linux. Windows maps an absolute
mouse to the primary screen only, so without more, the other screens are out of the tablet's
reach there (the pointer still lands right on the primary screen). A small mouse filter driver
on the tablet (`HID\VID_0627&PID_0001`) that marks its moves as relative to the virtual desktop
(`MOUSE_VIRTUAL_DESKTOP`) lifts that limit; being a driver, it loads at boot, before any agent.

On Linux, the kernel's joystick driver takes an absolute mouse with more than three buttons for
a joystick (`joydev_dev_is_absolute_mouse`), so the tablet, which has five buttons, also gets a
legacy `/dev/input/js*` node.
