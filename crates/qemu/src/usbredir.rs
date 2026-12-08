// SPDX-License-Identifier: MPL-2.0

//! The VM's usb-redir slots: where a client's USB device enters the guest.
//!
//! A slot is a `usb-redir` device on the guest's USB bus whose character device is on the D-Bus
//! display, named [`CHARDEV_NAME`] (libvirt: `<redirdev bus='usb' type='dbus'>` with
//! `<source channel='org.qemu.usbredir'/>`). It stays out of the guest's sight until its
//! character device opens: [`Slot::plug`] opens it, and usb-redir speaks the usbredir protocol
//! on it, as the usb-guest, starting with its hello; the device enters the guest once the other
//! side, the usb-host, has described it. Closing the stream takes the device out, and frees the
//! slot.

use std::os::unix::net::UnixStream as StdUnixStream;

use anyhow::{Context, Result};
use tokio::net::UnixStream;

use crate::chardev::ChardevProxy;

/// The name QEMU's D-Bus display reserves for usbredir streams (`org.qemu.Display1.Chardev`,
/// ui/dbus-display1.xml).
pub const CHARDEV_NAME: &str = "org.qemu.usbredir";

/// A usb-redir slot of the VM.
pub struct Slot {
    chardev: ChardevProxy<'static>,
}

impl Slot {
    /// The slot's id, its character device's: QEMU exports the device at
    /// `/org/qemu/Display1/Chardev_<id>`.
    pub fn id(&self) -> String {
        let path = self.chardev.inner().path().as_str();
        let last = path.rsplit('/').next().unwrap_or(path);
        last.strip_prefix("Chardev_").unwrap_or(last).to_owned()
    }

    /// Open the slot: the stream to its usb-redir device, on which the usbredir protocol runs.
    /// Fails if the slot already has a stream, ours or another program's.
    pub async fn plug(&self) -> Result<UnixStream> {
        let (ours, theirs) = StdUnixStream::pair()?;
        ours.set_nonblocking(true)?;
        let theirs: std::os::fd::OwnedFd = theirs.into();
        self.chardev
            .register(theirs.into())
            .await
            .context("handing the usb-redir slot a stream")?;
        Ok(UnixStream::from_std(ours)?)
    }
}

/// The VM's usb-redir slots, in the order of their paths. Looked up anew each time: a slot may
/// be added to a running VM.
pub async fn slots(vm: &zbus::Connection) -> Result<Vec<Slot>> {
    Ok(crate::chardev::named(vm, CHARDEV_NAME)
        .await?
        .into_iter()
        .map(|chardev| Slot { chardev })
        .collect())
}
