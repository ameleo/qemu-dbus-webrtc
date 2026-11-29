// SPDX-License-Identifier: MPL-2.0

//! The server's metrics, in the OpenMetrics text format at `/metrics` on `[metrics] listen`.
//!
//! The metrics are always counted, which costs a few atomic operations; they are served only
//! when the configuration names an address. The endpoint is plain HTTP without authentication:
//! the administrator chooses where it listens (the loopback, an administration network).

use std::net::SocketAddr;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::{Histogram, exponential_buckets};
use prometheus_client::metrics::info::Info;
use prometheus_client::registry::{Registry, Unit};
use tracing::{info, warn};

/// The media type of the OpenMetrics text format, version 1.0.0.
const CONTENT: &str = "application/openmetrics-text; version=1.0.0; charset=utf-8";

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct RoleLabels {
    /// `user` (the session's controlling client) or `shadow`.
    pub role: &'static str,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct PathLabels {
    /// The ICE kind of the client's candidate the media go to: `host`, `srflx`, `prflx` or
    /// `relay`.
    pub path: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct VmLabels {
    /// The VM's UUID.
    pub vm: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct ScreenLabels {
    /// The VM's UUID.
    pub vm: String,
    /// The QEMU graphic console of the screen.
    pub console: u32,
}

/// Every metric of the server.
pub struct Metrics {
    registry: Registry,
    vms_attached: Gauge,
    sessions: Family<RoleLabels, Gauge>,
    sessions_started: Family<RoleLabels, Counter>,
    media_paths: Family<PathLabels, Gauge>,
    pub guest_updates: Family<ScreenLabels, Counter>,
    pub frames: Family<ScreenLabels, Counter>,
    pub dropped_frames: Family<ScreenLabels, Counter>,
    pub encoded_bytes: Family<ScreenLabels, Counter>,
    pub encode_time: Family<ScreenLabels, Counter<f64>>,
    pub sent_bytes: Counter,
    pub received_bytes: Counter,
    pub nacks: Counter,
    pub plis: Counter,
    pub round_trip: Histogram,
    pub bandwidth_estimate: Histogram,
    pub broker_connected: Gauge,
    guest_agents: Family<VmLabels, Gauge>,
    pub auth_failures: Counter,
    pub auth_wait: Histogram,
    pub unrouted: Counter,
}

/// The server's metrics.
pub fn metrics() -> &'static Metrics {
    static METRICS: LazyLock<Metrics> = LazyLock::new(Metrics::new);
    &METRICS
}

impl Metrics {
    fn new() -> Self {
        let mut registry = Registry::with_prefix("qdw");
        registry.register(
            "build",
            "The server's version and commit",
            Info::new(vec![
                ("version", env!("CARGO_PKG_VERSION")),
                ("commit", env!("QDW_COMMIT")),
            ]),
        );
        let metrics = Self {
            registry: Registry::default(),
            vms_attached: Gauge::default(),
            sessions: Family::default(),
            sessions_started: Family::default(),
            media_paths: Family::default(),
            guest_updates: Family::default(),
            frames: Family::default(),
            dropped_frames: Family::default(),
            encoded_bytes: Family::default(),
            encode_time: Family::default(),
            sent_bytes: Counter::default(),
            received_bytes: Counter::default(),
            nacks: Counter::default(),
            plis: Counter::default(),
            // 1 ms to about 2 s.
            round_trip: Histogram::new(exponential_buckets(0.001, 2.0, 12)),
            // 250 kbit/s to about 64 Mbit/s.
            bandwidth_estimate: Histogram::new(exponential_buckets(250_000.0, 2.0, 9)),
            broker_connected: Gauge::default(),
            guest_agents: Family::default(),
            auth_failures: Counter::default(),
            // 1 ms to about 16 s.
            auth_wait: Histogram::new(exponential_buckets(0.001, 2.0, 15)),
            unrouted: Counter::default(),
        };
        let r = &mut registry;
        r.register(
            "vms_attached",
            "VMs the server is attached to",
            metrics.vms_attached.clone(),
        );
        r.register(
            "sessions",
            "Viewer sessions open, by role",
            metrics.sessions.clone(),
        );
        r.register(
            "sessions_started",
            "Viewer sessions started, by role",
            metrics.sessions_started.clone(),
        );
        r.register(
            "media_paths",
            "Sessions whose media flow, by the kind of the client's candidate they go to",
            metrics.media_paths.clone(),
        );
        r.register(
            "guest_updates",
            "Update events from QEMU's D-Bus display, by screen",
            metrics.guest_updates.clone(),
        );
        r.register(
            "encoded_frames",
            "Frames encoded, by screen",
            metrics.frames.clone(),
        );
        r.register(
            "dropped_frames",
            "Frames not encoded because the encoder was ahead of its bitrate, by screen",
            metrics.dropped_frames.clone(),
        );
        r.register_with_unit(
            "encoded",
            "Bytes out of the encoder, by screen",
            Unit::Bytes,
            metrics.encoded_bytes.clone(),
        );
        r.register_with_unit(
            "encode",
            "Time from a frame asked for to its encoding handed to the viewers, summed over \
             the frames, by screen",
            Unit::Seconds,
            metrics.encode_time.clone(),
        );
        r.register_with_unit(
            "sent",
            "Bytes sent to the clients over WebRTC",
            Unit::Bytes,
            metrics.sent_bytes.clone(),
        );
        r.register_with_unit(
            "received",
            "Bytes received from the clients over WebRTC",
            Unit::Bytes,
            metrics.received_bytes.clone(),
        );
        r.register(
            "nacks",
            "Retransmission requests (NACK) from the clients",
            metrics.nacks.clone(),
        );
        r.register(
            "plis",
            "Keyframe requests (PLI) from the clients",
            metrics.plis.clone(),
        );
        r.register_with_unit(
            "round_trip",
            "Round-trip time to the clients, sampled every 5 s per session",
            Unit::Seconds,
            metrics.round_trip.clone(),
        );
        r.register(
            "bandwidth_estimate_bits_per_second",
            "Bandwidth estimate (GCC) to the clients, sampled every 5 s per session",
            metrics.bandwidth_estimate.clone(),
        );
        r.register(
            "broker_connected",
            "1 while the host is connected to its broker",
            metrics.broker_connected.clone(),
        );
        r.register(
            "guest_agent_connected",
            "1 while the VM's guest agent is connected, by VM",
            metrics.guest_agents.clone(),
        );
        r.register(
            "auth_failures",
            "Sign-ins refused for a wrong user or password",
            metrics.auth_failures.clone(),
        );
        r.register_with_unit(
            "auth_wait",
            "Time a sign-in waited for its turn to check a password (Argon2, a few at once)",
            Unit::Seconds,
            metrics.auth_wait.clone(),
        );
        r.register(
            "unrouted_datagrams",
            "Datagrams on the shared UDP port that no session claimed, dropped",
            metrics.unrouted.clone(),
        );
        // Every role and path from the start, at 0: a query or an alert on them finds a value
        // before the first session.
        for role in ["user", "shadow"] {
            let labels = RoleLabels { role };
            let _ = metrics.sessions.get_or_create(&labels);
            let _ = metrics.sessions_started.get_or_create(&labels);
        }
        for path in ["host", "srflx", "prflx", "relay"] {
            let _ = metrics
                .media_paths
                .get_or_create(&PathLabels { path: path.into() });
        }
        Self {
            registry,
            ..metrics
        }
    }

    /// Forget the series of the VM `uuid` and its `consoles` (see `forget_vm`).
    fn forget(&self, uuid: &str, consoles: &[u32]) {
        for &console in consoles {
            let screen = ScreenLabels {
                vm: uuid.into(),
                console,
            };
            self.guest_updates.remove(&screen);
            self.frames.remove(&screen);
            self.dropped_frames.remove(&screen);
            self.encoded_bytes.remove(&screen);
            self.encode_time.remove(&screen);
        }
        self.guest_agents.remove(&VmLabels { vm: uuid.into() });
    }

    /// The metrics in the OpenMetrics text format.
    pub fn encode(&self) -> String {
        let mut text = String::new();
        // Writing to a String does not fail.
        prometheus_client::encoding::text::encode(&mut text, &self.registry)
            .expect("encoding the metrics");
        text
    }
}

/// Counts something while it lasts: a gauge raised when made, lowered when dropped.
pub struct Held(Gauge);

impl Held {
    fn new(gauge: Gauge) -> Self {
        gauge.inc();
        Self(gauge)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.dec();
    }
}

/// A VM attached, while this lasts.
pub fn vm_attached() -> Held {
    Held::new(metrics().vms_attached.clone())
}

/// The VM `uuid`'s guest agent connected, while this lasts.
pub fn guest_agent(uuid: &str) -> Held {
    let labels = VmLabels { vm: uuid.into() };
    Held::new(metrics().guest_agents.get_or_create(&labels).clone())
}

/// Forget the series of the VM `uuid` and its `consoles`, once the server detached from it: a
/// VM no longer used is not named to whoever reads the metrics, and a host whose VMs come and
/// go does not keep their series for ever. Its counters start again at 0 if it comes back.
pub fn forget_vm(uuid: &str, consoles: &[u32]) {
    metrics().forget(uuid, consoles);
}

/// The host connected to its broker, while this lasts.
pub fn broker_connected() -> Held {
    Held::new(metrics().broker_connected.clone())
}

/// A viewer session, while this lasts.
pub fn session(shadow: bool) -> Held {
    let labels = RoleLabels {
        role: if shadow { "shadow" } else { "user" },
    };
    let metrics = metrics();
    metrics.sessions_started.get_or_create(&labels).inc();
    Held::new(metrics.sessions.get_or_create(&labels).clone())
}

/// A session's media on a path of this kind, while this lasts.
pub fn media_path(kind: &str) -> Held {
    let labels = PathLabels { path: kind.into() };
    Held::new(metrics().media_paths.get_or_create(&labels).clone())
}

/// Bind `address` now, so that an address taken fails the start, then serve `/metrics` on it.
/// A failure after that is logged: the console goes on without its metrics.
pub async fn serve(address: SocketAddr) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .with_context(|| format!("[metrics] listen: binding {address}"))?;
    info!(listen = %address, "serving the metrics in HTTP");
    let app = axum::Router::new().route("/metrics", axum::routing::get(scrape));
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            warn!(error = %e, "serving the metrics");
        }
    });
    Ok(())
}

async fn scrape() -> impl IntoResponse {
    ([(CONTENT_TYPE, CONTENT)], metrics().encode())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text is OpenMetrics: typed families, the units' suffixes, `# EOF` last; what is
    /// held is counted until dropped.
    #[test]
    fn the_text() {
        let metrics = Metrics::new();
        let screen = ScreenLabels {
            vm: "b8ff54ee-77f5-43dd-aa19-de8eaed5eb75".into(),
            console: 0,
        };
        metrics.frames.get_or_create(&screen).inc_by(3);
        metrics.encoded_bytes.get_or_create(&screen).inc_by(1500);
        metrics.round_trip.observe(0.02);
        let text = metrics.encode();
        for line in [
            "# TYPE qdw_build info",
            "qdw_build_info{version=\"",
            "# TYPE qdw_encoded_frames counter",
            "qdw_encoded_frames_total{vm=\"b8ff54ee-77f5-43dd-aa19-de8eaed5eb75\",console=\"0\"} 3",
            "# UNIT qdw_encoded_bytes bytes",
            "qdw_encoded_bytes_total{vm=\"b8ff54ee-77f5-43dd-aa19-de8eaed5eb75\",console=\"0\"} 1500",
            "# TYPE qdw_round_trip_seconds histogram",
            "qdw_round_trip_seconds_count 1",
            "qdw_vms_attached 0",
        ] {
            assert!(text.contains(line), "{line} not in:\n{text}");
        }
        assert!(text.ends_with("# EOF\n"), "{text}");
    }

    /// A VM detached: its series go, the other VMs' stay.
    #[test]
    fn a_vm_forgotten() {
        let metrics = Metrics::new();
        let screen = |vm: &str| ScreenLabels {
            vm: vm.into(),
            console: 0,
        };
        metrics.frames.get_or_create(&screen("gone")).inc();
        metrics.frames.get_or_create(&screen("kept")).inc();
        let _ = metrics
            .guest_agents
            .get_or_create(&VmLabels { vm: "gone".into() });
        metrics.forget("gone", &[0, 1]);
        let text = metrics.encode();
        assert!(!text.contains("vm=\"gone\""), "{text}");
        assert!(text.contains("vm=\"kept\""), "{text}");
    }

    #[test]
    fn held_while_it_lasts() {
        let gauge = Gauge::default();
        let held = Held::new(gauge.clone());
        let again = Held::new(gauge.clone());
        assert_eq!(gauge.get(), 2);
        drop(held);
        drop(again);
        assert_eq!(gauge.get(), 0);
    }
}
