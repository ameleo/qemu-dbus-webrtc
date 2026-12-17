// SPDX-License-Identifier: MPL-2.0

//! Attachment to a running QEMU virtual machine: QMP, and the D-Bus display (`-display dbus`).

pub mod agent;
pub mod audio;
pub mod chardev;
pub mod display;
pub mod files;
pub mod input;
pub mod qmp;
pub mod usbredir;

use anyhow::{Context, Result};

/// How long QEMU has to take a listener: the D-Bus handshake on the new connection and the
/// call that registers it.
const LISTENER_TIME: std::time::Duration = std::time::Duration::from_secs(10);

/// Build a peer-to-peer connection whose other end `registration` hands QEMU. QEMU
/// authenticates the connection before it answers the registration, so both run at once; the
/// first to fail fails the whole, and a QEMU that answers neither is given up after
/// `LISTENER_TIME`, rather than hold the caller for ever.
async fn take_listener(
    connection: impl std::future::Future<Output = zbus::Result<zbus::Connection>>,
    registration: impl std::future::Future<Output = zbus::Result<()>>,
    what: &str,
) -> Result<zbus::Connection> {
    let both = async {
        tokio::try_join!(
            async { connection.await.context("D-Bus handshake with QEMU") },
            async { registration.await.context("the registration call") },
        )
    };
    let (connection, ()) = tokio::time::timeout(LISTENER_TIME, both)
        .await
        .with_context(|| format!("{what}: QEMU did not answer in time"))?
        .with_context(|| what.to_owned())?;
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refused registration fails at once, without waiting for the handshake.
    #[tokio::test(start_paused = true)]
    async fn a_refused_listener_fails_at_once() {
        let start = tokio::time::Instant::now();
        let error = take_listener(
            std::future::pending(),
            async { Err(zbus::Error::Failure("no".into())) },
            "registering",
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("the registration call"),
            "{error:#}"
        );
        assert_eq!(start.elapsed(), std::time::Duration::ZERO);
    }

    /// A QEMU that answers neither is given up after `LISTENER_TIME`.
    #[tokio::test(start_paused = true)]
    async fn a_silent_qemu_is_given_up() {
        let start = tokio::time::Instant::now();
        let error = take_listener(
            std::future::pending(),
            std::future::pending(),
            "registering",
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("in time"), "{error:#}");
        assert_eq!(start.elapsed(), LISTENER_TIME);
    }
}
