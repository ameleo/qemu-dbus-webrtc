// SPDX-License-Identifier: MPL-2.0

//! QEMU's character devices on the D-Bus display (`-chardev dbus,name=…`).
//!
//! QEMU exports each one as `org.qemu.Display1.Chardev`, at a path made of the device's id
//! (`/org/qemu/Display1/Chardev_<id>`), with the name it was given. `Register` hands it one end
//! of a socket: QEMU then reads and writes the device's stream on it. It takes one at a time:
//! while one is registered, another `Register` fails; once we close our end, QEMU sees the
//! device closed, and it takes a new one.

use anyhow::Result;
use zbus::OwnedFd;

#[zbus::proxy(interface = "org.qemu.Display1.Chardev", default_service = "org.qemu")]
pub trait Chardev {
    fn register(&self, stream: OwnedFd) -> zbus::Result<()>;
    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;
    /// Whether the guest has the port open (a virtio-serial port: the guest's program opens it
    /// when it starts, and closes it when it stops).
    #[zbus(property, name = "FEOpened")]
    fn fe_opened(&self) -> zbus::Result<bool>;
}

/// The character devices named `name`, in the order of their paths. Looked up anew each time:
/// a device may be added to a running VM.
pub async fn named(vm: &zbus::Connection, name: &str) -> Result<Vec<ChardevProxy<'static>>> {
    let manager = zbus::fdo::ObjectManagerProxy::builder(vm)
        .destination("org.qemu")
        .path("/org/qemu/Display1")
        .build()
        .await?;
    let mut paths: Vec<_> = manager
        .get_managed_objects()
        .await?
        .into_iter()
        .filter(|(_, interfaces)| {
            interfaces
                .keys()
                .any(|i| i.as_str() == "org.qemu.Display1.Chardev")
        })
        .map(|(path, _)| path)
        .collect();
    paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut found = Vec::new();
    for path in paths {
        // Not cached: whether the port is open is asked when needed, never remembered.
        let chardev = ChardevProxy::builder(vm)
            .path(path)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        if chardev.name().await? == name {
            found.push(chardev);
        }
    }
    Ok(found)
}
