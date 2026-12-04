// SPDX-License-Identifier: MPL-2.0

//! The server's metrics, in the OpenMetrics text format at `/metrics` on `[metrics] listen`.
//!
//! The metrics are always counted, which costs a few atomic operations; they are served only
//! when the configuration names an address. The endpoint is plain HTTP without authentication:
//! the administrator chooses where it listens (the loopback, an administration network).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};

use anyhow::{Context, Result};
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use prometheus_client::encoding::{EncodeLabelSet, EncodeMetric, MetricEncoder};
use prometheus_client::metrics::MetricType;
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

/// How the server encodes its video, for every VM: chosen at its start, from its configuration
/// and the GPUs it found.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct VideoLabels {
    /// `av1`, `vp9` or `hevc`.
    pub codec: &'static str,
    /// `420` or `444`.
    pub chroma: &'static str,
    /// `va` (the GPU's, through VA-API) or `libvpx` (on the CPU).
    pub encoder: &'static str,
}

/// The video settings, once known.
static VIDEO: OnceLock<VideoLabels> = OnceLock::new();

/// `qdw_video_info`: an info of the video settings, from when the server set them; no sample
/// before (the registry is made before the configuration is read).
#[derive(Debug)]
struct VideoInfo;

impl EncodeMetric for VideoInfo {
    fn encode(&self, mut encoder: MetricEncoder) -> Result<(), std::fmt::Error> {
        match VIDEO.get() {
            Some(labels) => encoder.encode_info(labels),
            None => Ok(()),
        }
    }

    fn metric_type(&self) -> MetricType {
        MetricType::Info
    }
}

/// The labels of `qdw_session_video`: what a connected client receives.
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct SessionVideoLabels {
    /// The VM's UUID.
    pub vm: String,
    /// `user` or `shadow`.
    pub role: &'static str,
    pub codec: &'static str,
    pub chroma: &'static str,
    /// `8` or `10`.
    pub bit_depth: &'static str,
}

/// The open sessions and their VMs' video depths, for `qdw_session_video`. Its labels are made
/// when it is scraped: a VM's depth changes for all its sessions at once (a viewer that
/// decodes 8 bits only comes or goes), which no series held by a session would follow.
#[derive(Debug, Default)]
struct SessionsVideo {
    /// Each open session's VM and role, by an identifier of this process.
    sessions: Mutex<HashMap<u64, (String, &'static str)>>,
    next: AtomicU64,
    /// Each attached VM's depth: 10 bits per component, or 8.
    ten_bits: Mutex<HashMap<String, bool>>,
}

/// `qdw_session_video`: the sessions open, by VM, role and the video they receive.
#[derive(Debug)]
struct SessionVideoMetric(std::sync::Arc<SessionsVideo>);

impl EncodeMetric for SessionVideoMetric {
    fn encode(&self, mut encoder: MetricEncoder) -> Result<(), std::fmt::Error> {
        // No session before the video settings are known.
        let Some(video) = VIDEO.get() else {
            return Ok(());
        };
        let depths = self.0.ten_bits.lock().unwrap().clone();
        let mut counts: std::collections::BTreeMap<(String, &'static str, &'static str), i64> =
            Default::default();
        for (vm, role) in self.0.sessions.lock().unwrap().values() {
            let depth = if depths.get(vm).copied().unwrap_or(false) {
                "10"
            } else {
                "8"
            };
            *counts.entry((vm.clone(), *role, depth)).or_default() += 1;
        }
        for ((vm, role, bit_depth), count) in counts {
            let labels = SessionVideoLabels {
                vm,
                role,
                codec: video.codec,
                chroma: video.chroma,
                bit_depth,
            };
            encoder.encode_family(&labels)?.encode_gauge(&count)?;
        }
        Ok(())
    }

    fn metric_type(&self) -> MetricType {
        MetricType::Gauge
    }
}

/// A session counted in `qdw_session_video` while this lasts.
pub struct SessionVideo {
    id: u64,
    state: std::sync::Arc<SessionsVideo>,
}

impl Drop for SessionVideo {
    fn drop(&mut self) {
        self.state.sessions.lock().unwrap().remove(&self.id);
    }
}

/// The attachment a VM's series are, and the screens whose series it is to forget with its own.
struct Owner {
    attachment: u64,
    /// The screens of former attachments that ended after this one started.
    left: std::collections::BTreeSet<u32>,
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
    bit_depths: Family<VmLabels, Gauge>,
    sessions_video: std::sync::Arc<SessionsVideo>,
    pub auth_failures: Counter,
    pub auth_wait: Histogram,
    pub unrouted: Counter,
    /// The attachment whose series each VM's are, by UUID: an older attachment that ends after
    /// a newer one started leaves them to it.
    owners: Mutex<HashMap<String, Owner>>,
    attachments: AtomicU64,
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
            bit_depths: Family::default(),
            sessions_video: Default::default(),
            auth_failures: Counter::default(),
            // 1 ms to about 16 s.
            auth_wait: Histogram::new(exponential_buckets(0.001, 2.0, 15)),
            unrouted: Counter::default(),
            owners: Mutex::default(),
            attachments: AtomicU64::new(0),
        };
        let r = &mut registry;
        r.register(
            "video",
            "How the server encodes the video: codec, chroma, encoder",
            VideoInfo,
        );
        r.register(
            "session_video",
            "Viewer sessions open, by VM, role and the video they receive",
            SessionVideoMetric(metrics.sessions_video.clone()),
        );
        r.register(
            "video_bit_depth",
            "Bits per component of the video, by VM: 10 while every viewer decodes them",
            metrics.bit_depths.clone(),
        );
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

    /// The VM `uuid`'s series are now the attachment's this returns (see `claim_vm`).
    fn claim(&self, uuid: &str) -> u64 {
        let attachment = self.attachments.fetch_add(1, Ordering::Relaxed) + 1;
        // A former attachment still running keeps the screens it leaves to this one.
        self.owners
            .lock()
            .unwrap()
            .entry(uuid.to_owned())
            .and_modify(|owner| owner.attachment = attachment)
            .or_insert(Owner {
                attachment,
                left: Default::default(),
            });
        attachment
    }

    /// Forget the series of the VM `uuid` and its `consoles`, if they are still `attachment`'s
    /// (see `forget_vm`). Under the owners' lock: a newer attachment claims the VM either before
    /// (and its series stay) or after (and makes them anew).
    fn forget(&self, uuid: &str, attachment: u64, consoles: &[u32]) {
        let mut owners = self.owners.lock().unwrap();
        let left = match owners.get_mut(uuid) {
            // No longer its own: the newer attachment forgets these screens with its own, even
            // if it fails before counting any.
            Some(owner) if owner.attachment != attachment => {
                owner.left.extend(consoles);
                return;
            }
            Some(_) => owners
                .remove(uuid)
                .map(|owner| owner.left)
                .unwrap_or_default(),
            // A newer attachment came and went first: no attachment holds the VM any more, and
            // these screens are nobody's.
            None => Default::default(),
        };
        for console in left.into_iter().chain(consoles.iter().copied()) {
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
        self.bit_depths.remove(&VmLabels { vm: uuid.into() });
        self.sessions_video.ten_bits.lock().unwrap().remove(uuid);
    }

    fn bit_depth(&self, uuid: &str, ten_bits: bool) {
        let labels = VmLabels { vm: uuid.into() };
        self.bit_depths
            .get_or_create(&labels)
            .set(if ten_bits { 10 } else { 8 });
        self.sessions_video
            .ten_bits
            .lock()
            .unwrap()
            .insert(uuid.to_owned(), ten_bits);
    }

    fn session_video(&self, uuid: &str, shadow: bool) -> SessionVideo {
        let state = self.sessions_video.clone();
        let id = state.next.fetch_add(1, Ordering::Relaxed);
        let role = if shadow { "shadow" } else { "user" };
        state
            .sessions
            .lock()
            .unwrap()
            .insert(id, (uuid.to_owned(), role));
        SessionVideo { id, state }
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

/// Sets the video settings `qdw_video_info` says, once: the first call's stay.
pub fn video(settings: &qdw_video::encode::Settings) {
    let _ = VIDEO.set(VideoLabels {
        codec: settings.codec.name(),
        chroma: if settings.full_chroma { "444" } else { "420" },
        encoder: if settings.software { "libvpx" } else { "va" },
    });
}

/// The VM `uuid`'s video depth: 10 bits per component, or 8.
pub fn bit_depth(uuid: &str, ten_bits: bool) {
    metrics().bit_depth(uuid, ten_bits);
}

/// A viewer session of the VM `uuid`, counted in `qdw_session_video` while the result lasts.
pub fn session_video(uuid: &str, shadow: bool) -> SessionVideo {
    metrics().session_video(uuid, shadow)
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
///
/// Only `attachment`'s, from `claim_vm`: a VM attached again before its former attachment ended
/// (its display loop finishes its encoders after the VM stopped, and the server detaches from an
/// idle VM before its loop has ended) keeps the series of its new attachment.
pub fn forget_vm(uuid: &str, attachment: u64, consoles: &[u32]) {
    metrics().forget(uuid, attachment, consoles);
}

/// An attachment to the VM `uuid` starts: the VM's series are now its own, until `forget_vm`.
pub fn claim_vm(uuid: &str) -> u64 {
    metrics().claim(uuid)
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
        metrics
            .bit_depths
            .get_or_create(&VmLabels {
                vm: "b8ff54ee-77f5-43dd-aa19-de8eaed5eb75".into(),
            })
            .set(10);
        test_video();
        let text = metrics.encode();
        for line in [
            "# TYPE qdw_build info",
            "qdw_build_info{version=\"",
            "# TYPE qdw_video info",
            "qdw_video_info{codec=\"hevc\",chroma=\"444\",encoder=\"va\"} 1",
            "# TYPE qdw_video_bit_depth gauge",
            "qdw_video_bit_depth{vm=\"b8ff54ee-77f5-43dd-aa19-de8eaed5eb75\"} 10",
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
    /// The video settings of the tests: the process's, set once, the same in every test.
    fn test_video() {
        video(&qdw_video::encode::Settings {
            codec: qdw_video::encode::Codec::Hevc,
            full_chroma: true,
            bitrate: 10_000,
            ten_bits: false,
            software: false,
            max_bitrate: 40_000,
        });
    }

    #[test]
    fn what_each_session_receives() {
        test_video();
        let metrics = Metrics::new();
        let attachment = metrics.claim("a");
        metrics.bit_depth("a", true);
        let user = metrics.session_video("a", false);
        let shadow = metrics.session_video("a", true);
        let other = metrics.session_video("a", true);
        let line = |role: &str, depth: &str, count: u32| {
            format!(
                "qdw_session_video{{vm=\"a\",role=\"{role}\",codec=\"hevc\",chroma=\"444\",\
                 bit_depth=\"{depth}\"}} {count}"
            )
        };
        let text = metrics.encode();
        assert!(text.contains("# TYPE qdw_session_video gauge"), "{text}");
        assert!(text.contains(&line("user", "10", 1)), "{text}");
        assert!(text.contains(&line("shadow", "10", 2)), "{text}");
        // A client of 8 bits came: every session of the VM receives 8 bits now.
        metrics.bit_depth("a", false);
        drop(other);
        let text = metrics.encode();
        assert!(text.contains(&line("user", "8", 1)), "{text}");
        assert!(text.contains(&line("shadow", "8", 1)), "{text}");
        assert!(!text.contains("bit_depth=\"10\""), "{text}");
        drop((user, shadow));
        metrics.forget("a", attachment, &[0]);
        let text = metrics.encode();
        assert!(!text.contains("qdw_session_video{"), "{text}");
        assert!(metrics.sessions_video.ten_bits.lock().unwrap().is_empty());
    }

    #[test]
    fn a_vm_forgotten() {
        let metrics = Metrics::new();
        let screen = |vm: &str| ScreenLabels {
            vm: vm.into(),
            console: 0,
        };
        metrics.frames.get_or_create(&screen("gone")).inc();
        metrics.frames.get_or_create(&screen("kept")).inc();
        let gone = metrics.claim("gone");
        let _ = metrics.claim("kept");
        let _ = metrics
            .guest_agents
            .get_or_create(&VmLabels { vm: "gone".into() });
        metrics
            .bit_depths
            .get_or_create(&VmLabels { vm: "gone".into() })
            .set(8);
        metrics.forget("gone", gone, &[0, 1]);
        let text = metrics.encode();
        assert!(!text.contains("vm=\"gone\""), "{text}");
        assert!(text.contains("vm=\"kept\""), "{text}");
    }

    /// An attachment that ends after the VM was attached again leaves the new one's series.
    #[test]
    fn a_former_attachment_leaves_the_new_one() {
        let metrics = Metrics::new();
        let labels = VmLabels { vm: "vm".into() };
        let former = metrics.claim("vm");
        let newer = metrics.claim("vm");
        let _ = metrics.guest_agents.get_or_create(&labels);
        metrics.forget("vm", former, &[]);
        assert!(
            metrics
                .encode()
                .contains("qdw_guest_agent_connected{vm=\"vm\"}")
        );
        metrics.forget("vm", newer, &[]);
        assert!(!metrics.encode().contains("vm=\"vm\""));
    }

    /// A newer attachment that ends first leaves no owner: the former one forgets its screens.
    #[test]
    fn the_last_to_end_forgets() {
        let metrics = Metrics::new();
        let screen = ScreenLabels {
            vm: "vm".into(),
            console: 0,
        };
        let former = metrics.claim("vm");
        metrics.frames.get_or_create(&screen).inc();
        let newer = metrics.claim("vm");
        metrics.forget("vm", newer, &[]);
        assert!(metrics.encode().contains("vm=\"vm\""));
        metrics.forget("vm", former, &[0]);
        assert!(!metrics.encode().contains("vm=\"vm\""));
    }

    /// A newer attachment that fails before counting its screens still forgets those of the
    /// former one, which left them to it.
    #[test]
    fn a_failed_attachment_forgets_what_it_was_left() {
        let metrics = Metrics::new();
        let screen = ScreenLabels {
            vm: "vm".into(),
            console: 1,
        };
        let former = metrics.claim("vm");
        metrics.frames.get_or_create(&screen).inc();
        let newer = metrics.claim("vm");
        metrics.forget("vm", former, &[1]);
        assert!(metrics.encode().contains("vm=\"vm\""));
        metrics.forget("vm", newer, &[]);
        assert!(!metrics.encode().contains("vm=\"vm\""));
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
