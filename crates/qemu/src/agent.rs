// SPDX-License-Identifier: MPL-2.0

//! The guest agent, reached through a QEMU character device on the D-Bus display.
//!
//! QEMU exports the character device as `org.qemu.Display1.Chardev`; `Register` hands it one end
//! of a socket pair. Over it runs a peer-to-peer D-Bus connection on which the guest agent is
//! the server and we are the client (anonymous authentication). The guest exports its
//! interfaces at `/fr/ameleo/Agent`, we export ours at `/fr/ameleo/Host`.
//!
//! The agent's contract (its port, paths, interfaces and their constants) comes from
//! `qdw-agent-protocol`, the crate the agent itself is built on.

use std::os::unix::net::UnixStream as StdUnixStream;

use crate::chardev::ChardevProxy;
use anyhow::{Context, Result};
use futures_util::StreamExt;

pub use qdw_agent_protocol::{
    AgentProxy, CameraProxy, ClipboardProxy, ConsentProxy, FileClipboardProxy, HOST_PATH,
    MouseProxy, PORT_NAME, PrinterProxy, camera, camera_control, consent, file_contents, iface,
    mime, printer,
};

/// How long the agent has to answer the D-Bus handshake, once the guest opened its port.
const HANDSHAKE_TIME: std::time::Duration = std::time::Duration::from_secs(30);
/// The longest a call to the agent may take: a stuck agent, its port still open, never answers,
/// and the call would hold its caller (a viewer's loop) for ever. Generous: installing a printer
/// in the guest takes seconds.
const CALL_TIME: std::time::Duration = std::time::Duration::from_secs(60);
/// How often the port's state is read again while waiting for it to change: QEMU tells the
/// changes, but a change it does not tell (its D-Bus properties go out in batches, and one
/// undone before its batch is sent may never be) must not leave the wait without end.
const PORT_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// The VM has no agent character device: no agent will ever come.
#[derive(Debug)]
pub struct NoDevice;

impl std::fmt::Display for NoDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the VM has no {PORT_NAME} character device")
    }
}

impl std::error::Error for NoDevice {}

pub struct Agent {
    pub connection: zbus::Connection,
    /// The agent's character device, whose port state is read again now and then.
    chardev: ChardevProxy<'static>,
    /// The changes of the port's properties, followed from before the handshake.
    port: zbus::fdo::PropertiesChangedStream,
}

impl Agent {
    /// Wait until the guest closes the agent's port: the agent stopped. Its connection then
    /// is over, though QEMU keeps our end of the stream open and nothing fails on it: a new
    /// agent waits for a new handshake.
    pub async fn closed(&mut self) {
        wait_port(&self.chardev, &mut self.port, false).await;
    }
}

/// Wait until the port's `FEOpened` is `open`, as QEMU tells it or as read every
/// [`PORT_POLL`], or until the VM's connection ends.
async fn wait_port(
    chardev: &ChardevProxy<'static>,
    port: &mut zbus::fdo::PropertiesChangedStream,
    open: bool,
) {
    let told = port.map(|signal| {
        let args = signal.args().ok()?;
        bool::try_from(args.changed_properties().get("FEOpened")?).ok()
    });
    wait_state(
        told,
        || async { chardev.fe_opened().await.ok() },
        open,
        PORT_POLL,
    )
    .await;
}

/// Wait until a state is `wanted`: as `told` says it changes (`None` for news of something
/// else), or as `read` finds it every `period`. Returns when `told` ends too. `told` is
/// followed while a read is pending: on a D-Bus connection, news left unread would fill their
/// queue and stop the connection from reading anything, the read's own answer included.
async fn wait_state<F>(
    told: impl futures_util::Stream<Item = Option<bool>>,
    mut read: impl FnMut() -> F,
    wanted: bool,
    period: std::time::Duration,
) where
    F: std::future::Future<Output = Option<bool>>,
{
    let mut told = std::pin::pin!(told);
    let mut poll = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // One read at a time; the next tick waits for it to end.
    let mut reading: Option<std::pin::Pin<Box<F>>> = None;
    loop {
        tokio::select! {
            state = told.next() => match state {
                Some(Some(state)) if state == wanted => return,
                Some(_) => {}
                None => return,
            },
            state = async { reading.as_mut().expect("a pending read").await }, if reading.is_some() => {
                reading = None;
                if state == Some(wanted) {
                    return;
                }
            }
            _ = poll.tick(), if reading.is_none() => reading = Some(Box::pin(read())),
        }
    }
}

/// Connect to the guest agent. `host` adds our interfaces (the calls the guest makes) to the
/// connection, at [`HOST_PATH`]. Returns once the guest has opened the agent's port and the
/// agent answered the handshake, so not before the guest runs it; fails with [`NoDevice`] when
/// the VM has no agent device.
pub async fn connect(
    vm: &zbus::Connection,
    host: impl FnOnce(zbus::connection::Builder<'static>) -> zbus::connection::Builder<'static>,
) -> Result<Agent> {
    let chardev = find_chardev(vm).await?;
    let mut port = zbus::fdo::PropertiesProxy::builder(vm)
        .destination("org.qemu")
        .path(chardev.inner().path().to_owned())
        .build()
        .await?
        .receive_properties_changed()
        .await?;
    if !chardev.fe_opened().await? {
        wait_port(&chardev, &mut port, true).await;
    }
    let (ours, theirs) = StdUnixStream::pair()?;
    let connection = host(
        zbus::connection::Builder::unix_stream(ours)
            .p2p()
            .auth_mechanism(zbus::connection::AuthMechanism::Anonymous)
            .method_timeout(CALL_TIME),
    )
    .build();
    // The handshake goes through QEMU once it holds the other end: both at once. An agent that
    // opened its port but never answers (stuck, or of another version) is given up after
    // `HANDSHAKE_TIME`: the caller tries again, rather than wait for ever.
    let theirs: std::os::fd::OwnedFd = theirs.into();
    let handshake = async { tokio::join!(connection, chardev.register(theirs.into())) };
    let (connection, registered) = tokio::time::timeout(HANDSHAKE_TIME, handshake)
        .await
        .context("the guest agent did not answer the D-Bus handshake")?;
    registered.context("handing the agent's character device a stream")?;
    let connection = connection.context("D-Bus handshake with the guest agent")?;
    Ok(Agent {
        connection,
        chardev,
        port,
    })
}

/// The character device of the agent: QEMU names its object after the device's id, so look it
/// up by its name.
async fn find_chardev(vm: &zbus::Connection) -> Result<ChardevProxy<'static>> {
    crate::chardev::named(vm, PORT_NAME)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| NoDevice.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A change QEMU does not tell is found by reading the state again.
    #[tokio::test(start_paused = true)]
    async fn an_untold_change_is_read() {
        let told = futures_util::stream::pending();
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            let n = reads.get();
            async move { Some(n >= 3) }
        };
        tokio::time::timeout(
            Duration::from_secs(60),
            wait_state(told, read, true, Duration::from_secs(5)),
        )
        .await
        .expect("the change was never found");
        assert_eq!(reads.get(), 3);
    }

    /// A change QEMU tells ends the wait at once, without reading.
    #[tokio::test(start_paused = true)]
    async fn a_told_change_ends_the_wait() {
        let told = futures_util::stream::iter([None, Some(false), Some(true)])
            .chain(futures_util::stream::pending());
        let read = || async { panic!("read while told") };
        tokio::time::timeout(
            Duration::from_secs(1),
            wait_state(told, read, true, Duration::from_secs(5)),
        )
        .await
        .expect("the told change was missed");
    }

    /// News keep being followed while a read is pending: one that never answers does not
    /// hold up the wait.
    #[tokio::test(start_paused = true)]
    async fn news_are_followed_during_a_read() {
        let told = futures_util::stream::once(async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Some(true)
        })
        .chain(futures_util::stream::pending());
        let reads = std::cell::Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            std::future::pending::<Option<bool>>()
        };
        tokio::time::timeout(
            Duration::from_secs(60),
            wait_state(told, read, true, Duration::from_secs(5)),
        )
        .await
        .expect("the news were not followed during the read");
        // The read still pending at 10 s, no other was started.
        assert_eq!(reads.get(), 1);
    }

    /// The VM's connection gone, the wait ends.
    #[tokio::test(start_paused = true)]
    async fn the_end_of_the_news_ends_the_wait() {
        let told = futures_util::stream::empty();
        let read = || async { Some(false) };
        tokio::time::timeout(
            Duration::from_secs(1),
            wait_state(told, read, true, Duration::from_secs(5)),
        )
        .await
        .expect("waited past the end");
    }
}
