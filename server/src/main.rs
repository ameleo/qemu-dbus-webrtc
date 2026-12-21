// SPDX-License-Identifier: MPL-2.0

//! qemu-dbus-webrtc: a WebRTC console for QEMU virtual machines.
//!
//! One server serves every VM of its host: it finds them through their VM manager's adapter (or
//! given by hand), attaches to one when a client asks for it, encodes its screens with
//! the host GPU, and serves them over WebRTC.

mod config;
mod guest;
mod host;
mod logs;
mod metrics;
mod network;
mod session;
mod tls;
mod tools;
mod vms;

use anyhow::Result;
use tracing::{info, warn};

use crate::host::{attestation, broker};

use qdw_screen::encode::Codec;
use qdw_screen::gpus;

/// How long the sessions have to end when the server stops, and the VMs to be detached then
/// (an encoder takes up to two seconds to finish).
const STOP_TIME: std::time::Duration = std::time::Duration::from_secs(1);
const DETACH_TIME: std::time::Duration = std::time::Duration::from_secs(4);
/// How long the users' sessions have to end and their guests to be told, then: a session ends
/// within a few seconds, and the agent has five to answer.
const DEPART_TIME: std::time::Duration = std::time::Duration::from_secs(15);

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let served = runtime.block_on(serve());
    // The sessions still running end with the runtime, their last audit events queued: sent
    // before the process goes.
    drop(runtime);
    host::audit::flush();
    served
}

async fn serve() -> Result<()> {
    logs::init();
    if std::env::args().nth(1).as_deref() == Some("--codecs") {
        print!("{}", gpus::report(&gpus::gpus()));
        return Ok(());
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if tools::run(&args)? {
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("enroll") {
        return enroll(&args[1..]).await;
    }
    let mut config = config::parse_args()?;
    // The users' sign-ins and sessions, in the audit trail.
    host::audit::init();
    info!(
        version = env!("CARGO_PKG_VERSION"),
        commit = env!("QDW_COMMIT"),
        "starting qemu-dbus-webrtc"
    );
    let found = gpus::gpus();
    let vm = &mut config.vm;
    // Without a GPU, encode on the CPU: VP9, unless another codec was asked for.
    if found.is_empty() && !vm.settings.software {
        info!("no GPU encoder: encoding on the CPU");
        vm.settings.software = true;
    }
    if vm.settings.software && !vm.codec_given {
        vm.settings.codec = Codec::Vp9;
    }
    // On the host's own networks, the codec's highest level bounds the bitrate, not [bitrate]
    // max; the encoders open with it, so that the stream's level allows it.
    vm.bitrates.lan = vm.settings.codec_ceiling().max(vm.bitrates.max);
    vm.settings.max_bitrate = vm.bitrates.lan;
    info!(
        wan_kbit_per_second = vm.bitrates.max,
        lan_kbit_per_second = vm.bitrates.lan,
        "most video bitrate"
    );
    // Fail now, saying why, rather than at the first frame.
    gpus::check(&found, &vm.settings)?;
    metrics::video(&vm.settings);
    // The one UDP port for every session, bound now: one already taken fails the start, not
    // the first session.
    if let Some(port) = vm.network.udp_port {
        let addresses = session::peer::host_addresses()?;
        if network::mux::shared(port).sockets(&addresses).is_empty() {
            anyhow::bail!("[listen] udp_port: no address of the host could take UDP port {port}");
        }
    }

    // With a broker, the host serves its VMs through it only, and opens no port at all: the
    // broker relays its users (the configuration refuses anything else beside [broker]).
    let pages = if config.serves_pages() {
        Some((config.tls()?, config.auth()?))
    } else {
        info!("a broker: the host serves its VMs through it only");
        None
    };
    if let Some(address) = config.metrics {
        metrics::serve(address).await?;
    }
    if let Some((socket, named)) = &config.adapters {
        match vms::adapters::listen(socket) {
            Ok(listener) => {
                info!(socket = %socket.display(), "VM adapters connect here");
                tokio::spawn(config.providers.adapters.clone().accept(listener));
            }
            Err(e) if *named => return Err(e.context("[adapters] socket")),
            Err(e) => info!(error = %format!("{e:#}"), "no VM adapters"),
        }
    }
    let vms = vms::Vms::new(config.providers, config.vm);
    info!(providers = ?vms.providers(), "finding the VMs");
    if let Some(settings) = config.broker {
        tokio::spawn(broker::keep(settings, vms.clone()));
    }
    let mut serving = match pages {
        Some((tls, auth)) => serve_pages(config.listen, tls, auth, vms.clone()).await?,
        // Nothing to serve: only a signal stops the server.
        None => tokio::spawn(std::future::pending()),
    };
    // Stopped (Ctrl+C, or systemd): the sessions end cleanly, each telling its client the server
    // stops, before the process goes. Only a crash leaves the clients without a word.
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = terminate.recv() => {}
        // Not serving (the address taken, the certificate unreadable): a server that serves
        // nothing fails, and its service manager sees it.
        served = &mut serving => {
            let error = match served {
                Ok(Ok(())) => anyhow::anyhow!("the viewer pages stopped"),
                Ok(Err(e)) => e,
                Err(e) => anyhow::anyhow!("the viewer pages failed: {e}"),
            };
            vms.stop();
            return Err(error.context("serving the viewer pages"));
        }
    }
    info!("stopping: the sessions end");
    vms.stop();
    tokio::time::sleep(STOP_TIME).await;
    // The users gone, and their guests told.
    if tokio::time::timeout(DEPART_TIME, vms.departed())
        .await
        .is_err()
    {
        warn!("the guests were not all told their users left in time");
    }
    // Then the VMs, their encoders finished: nothing is left playing.
    if tokio::time::timeout(DETACH_TIME, vms.detach_all())
        .await
        .is_err()
    {
        warn!("the VMs were not all detached in time");
    }
    info!("stopped");
    Ok(())
}

/// Serve the VMs' own pages on `listen`, with `tls` and `auth`.
async fn serve_pages(
    listen: std::net::SocketAddr,
    tls: session::Tls,
    auth: config::Auth,
    vms: std::sync::Arc<vms::Vms>,
) -> Result<tokio::task::JoinHandle<Result<()>>> {
    if matches!(auth, config::Auth::None) && !listen.ip().is_loopback() {
        warn!(%listen, "[auth] method is none: anyone who reaches this address sees the VMs");
    }
    let rustls = session::load_tls(&tls).await?;
    Ok(tokio::spawn(session::serve(listen, rustls, vms, auth)))
}

/// `qemu-dbus-webrtc enroll --config <file> [<enrollment kid>]`: the host's certificate from its
/// broker's ACME server ([broker] acme_directory). The first time, with the enrollment token
/// the broker's administrator made (`ameleo-broker --enroll-host`): its key identifier here,
/// its key asked on the terminal, kept out of the command line. Later, without it, the account
/// already bound renews the certificate.
async fn enroll(args: &[String]) -> Result<()> {
    const USAGE: &str = "usage: qemu-dbus-webrtc enroll --config <file.toml> [<enrollment kid>]";
    let (path, kid) = match args {
        [option, path] if option == "--config" => (path, None),
        [option, path, kid] if option == "--config" => (path, Some(kid.clone())),
        _ => anyhow::bail!(USAGE),
    };
    let config = config::parse(vec!["--config".into(), path.clone()])?;
    let Some(mut settings) = config.attestation else {
        anyhow::bail!("[broker] acme_directory is not set: no certificate to get from the broker");
    };
    if let Some(kid) = kid {
        let key = rpassword::prompt_password("enrollment key: ")?;
        let key = base64::Engine::decode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            key.trim().trim_end_matches('='),
        )
        .map_err(|_| anyhow::anyhow!("the enrollment key is base64url"))?;
        settings.enrollment = Some((kid, key));
    }
    attestation::enroll(&settings).await
}
