# QEMU patches

Patches for QEMU 11.2.0 that the host running qemu-dbus-webrtc applies. QEMU works without
them, with the issues each one fixes. They are made with `git format-patch` and apply in order
to the QEMU 11.2.0 sources:

```
cd qemu-11.2.0
for p in /path/to/qemu-dbus-webrtc/packaging/qemu/*.patch; do
    patch --fuzz=0 -p1 < "$p" || exit 1
done
```

| Patch | Fixes | Status |
|---|---|---|
| 0003 `virtio-gpu: give each output its own EDID serial number` | All screens have the same EDID identity: Windows cannot tell them apart. | Local. |
| 0004 `hw/display/edid: fit the range limits to the preferred mode` | At the default 75 Hz, a 3840x2160 screen is outside the EDID's horizontal rate limit (168 kHz against 160): Windows can drop the mode asked for. The preferred mode can also fall below either minimum at low refresh rates. | Local. |
| 0005 `ui/dbus: add Mouse.SetAbsPositionIn` | The pointer reaches the first screen only: `SetAbsPosition` takes a position in one console. The server uses the new method when QEMU has it (see `docs/guests.md`). | Local; to be proposed upstream. |
| 0006 `ui/dbus: disable a console's output while it shows a placeholder` | An output the guest does not drive ("Display output is not active.") comes as a 640x480 screen: the server lays it out, and the pointer stops short of the real screen's right edge (Windows' installer with two outputs). QEMU now disables the output instead (`Disable`), which the server already handles. | Local; to be proposed upstream. |

QEMU 11.2.0 includes the DMA-BUF release fix formerly carried as patch 0001
(upstream commit `5378d1da44`).

### Validation

- **0006.** QEMU 11.2.0's virgl reset calls
  `virtio_gpu_disable_scanout()`, which disables GL scanout before replacing
  the surface with a placeholder. Patch 0006 intercepts that placeholder
  before texture export and clears pending damage on each surface switch.
  The upstream texture assertion is active. Reload the Windows viogpu
  driver in a test VM with virgl enabled to validate the reset. Enable
  `-trace enable=dbus_scanout_texture` to see texture IDs. Also check that an
  output disabled in 4K and re-enabled at 1080p receives no updates from the
  previous surface.
- **0003.** Read the EDIDs from each output of the same virtio-gpu inside the
  guest. For example, on Linux, run `edid-decode` on each connected
  `/sys/class/drm/card*-*/edid`. Output 0 retains its original identity.
  Other outputs use the scanout index as the serial. Indices can repeat
  across virtio-gpu devices. The `qemu-edid` utility bypasses virtio-gpu's
  per-output serial assignment.
- **0004.** Inspect the range limits from
  `build/qemu-edid -x 3840 -y 2160 | edid-decode` at the default 75 Hz.
  To validate a lower rate, set the requested refresh in millihertz through D-Bus
  `org.qemu.Display1.UIInfo.Apply` and read the updated EDID in the guest. The utility
  uses the default refresh rate.
- **0005.** Check the first and last pixel of a multi-monitor desktop with
  an absolute pointing device. A one-pixel dimension maps to the midpoint
  of its axis.

These patches modify QEMU, and are under QEMU's license, the GNU General Public License,
version 2 or later, not under this project's Mozilla Public License.
