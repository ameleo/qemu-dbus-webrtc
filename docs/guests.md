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
