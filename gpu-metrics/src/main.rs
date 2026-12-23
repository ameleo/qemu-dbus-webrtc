// SPDX-License-Identifier: MPL-2.0

//! The host's GPU metrics for qemu-dbus-webrtc: the whole GPU's, for every process and VM,
//! the guests' rendering included.
//!
//! The kernel gives a GPU's busy time and its free memory to a process with `CAP_PERFMON` only.
//! This service holds that capability so that the server, which faces the network, does not. It
//! has no configuration and reads nothing from its clients: on each connection to its Unix
//! socket, which systemd opens (`qdw-gpu-metrics.socket`), it writes the metrics in the
//! OpenMetrics text format, and closes. The server puts them with its own.

mod card;
mod memory;
mod perf;
mod text;

use std::io::Write;
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};

/// The DRM class directory of sysfs.
const DRM: &str = "/sys/class/drm";
/// The perf PMUs in sysfs.
const PMUS: &str = "/sys/bus/event_source/devices";
/// The first file descriptor systemd passes (sd_listen_fds(3), `SD_LISTEN_FDS_START`).
const LISTEN_FD: i32 = 3;
/// How long a client may take to read the metrics.
const WRITE_TIME: Duration = Duration::from_secs(1);

/// A GPU, with what is kept open to read it.
struct Gpu {
    card: card::Card,
    /// Its engines' busy time: empty without a PMU this service knows, or without the right.
    engines: Vec<perf::Engine>,
    memory: Option<memory::Memory>,
}

impl Gpu {
    fn open(card: card::Card) -> Self {
        let gpu = card.address.as_str();
        let engines = perf::open(Path::new(PMUS), &card).unwrap_or_else(|e| {
            warn!(gpu, error = format!("{e:#}"), "no engine busy time");
            Vec::new()
        });
        let memory = memory::Memory::open(&card).unwrap_or_else(|e| {
            warn!(gpu, error = format!("{e:#}"), "no memory use");
            None
        });
        info!(gpu, driver = card.driver, engines = engines.len(), "GPU");
        Self {
            card,
            engines,
            memory,
        }
    }

    fn read(&mut self) -> Result<text::Reading> {
        let mut engines = Vec::new();
        for engine in &mut self.engines {
            engines.push((engine.name.clone(), engine.busy()?));
        }
        Ok(text::Reading {
            gpu: self.card.address.clone(),
            engines,
            memory: match &self.memory {
                Some(memory) => memory.read()?,
                None => Vec::new(),
            },
            sensors: self.card.sensors(),
        })
    }
}

/// Keep `gpus` to the `cards` there are now: a GPU may leave its driver for a VM (passthrough),
/// and come back. Those that stay keep their counters.
fn follow(gpus: &mut Vec<Gpu>, cards: Vec<card::Card>) {
    gpus.retain(|gpu| {
        let stays = cards.contains(&gpu.card);
        if !stays {
            info!(gpu = gpu.card.address, "GPU gone");
        }
        stays
    });
    for card in cards {
        if !gpus.iter().any(|gpu| gpu.card == card) {
            gpus.push(Gpu::open(card));
        }
    }
}

/// The socket systemd listens on for this service.
fn listener() -> Result<UnixListener> {
    let var = |name| std::env::var(name).ok().and_then(|v| v.parse::<u32>().ok());
    if var("LISTEN_PID") != Some(std::process::id()) || var("LISTEN_FDS") != Some(1) {
        bail!("no socket from systemd: start qdw-gpu-metrics.socket, not this program");
    }
    // SAFETY: systemd passed this descriptor to this process (LISTEN_PID), and nothing else
    // here uses it.
    Ok(unsafe { UnixListener::from_raw_fd(LISTEN_FD) })
}

fn main() -> Result<()> {
    // The journal dates the lines, and shows no colours.
    tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    if std::env::args().len() > 1 {
        bail!("qdw-gpu-metrics takes no argument");
    }
    let listener = listener()?;
    let mut gpus = Vec::new();
    follow(&mut gpus, card::cards(Path::new(DRM)));
    if gpus.is_empty() {
        warn!("no GPU found in {DRM}");
    }
    loop {
        let (mut client, _) = listener.accept().context("accepting a connection")?;
        follow(&mut gpus, card::cards(Path::new(DRM)));
        // A GPU that no longer reads, its driver unbound then bound again since the last
        // connection, ends the service: systemd starts it again, and it opens the GPU anew.
        let readings = gpus.iter_mut().map(Gpu::read).collect::<Result<Vec<_>>>()?;
        let text = text::encode(readings);
        let written = client
            .set_write_timeout(Some(WRITE_TIME))
            .and_then(|()| client.write_all(text.as_bytes()));
        if let Err(e) = written {
            debug!(error = %e, "a client left before the end");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::card::tests::Tree;

    /// A GPU that leaves and comes back is read again; one that stays is not opened again.
    #[test]
    fn a_gpu_comes_and_goes() {
        let tree = Tree::new("follow");
        // A driver without counters here: nothing of the test's host is opened.
        let card = || {
            let mut card = tree.card();
            card.driver = "amdgpu".into();
            card
        };
        let mut gpus = Vec::new();
        follow(&mut gpus, vec![card()]);
        assert_eq!(gpus.len(), 1);
        gpus[0].engines.push(perf::Engine::silent("kept"));
        follow(&mut gpus, vec![card()]);
        assert_eq!((gpus.len(), gpus[0].engines.len()), (1, 1));
        follow(&mut gpus, Vec::new());
        assert!(gpus.is_empty());
        follow(&mut gpus, vec![card()]);
        assert_eq!((gpus.len(), gpus[0].engines.len()), (1, 0));
    }
}
