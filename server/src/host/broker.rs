// SPDX-License-Identifier: MPL-2.0

//! The host's side of a connection broker (`qdw_protocol::broker`, `proto/broker.proto`): the
//! broker is the deployment's entry point, where users sign in and open their VMs, and the host
//! reaches it, never the other way round, so that it needs no inbound port.
//!
//! The host keeps one gRPC connection to the broker, opened again when it drops. On its control
//! stream it says who it is and lists its VMs whenever they change; the broker asks it for
//! connections there. It sends no console page: the broker serves its own. For each connection,
//! the host opens a relay stream, which carries the user's signalling as a WebSocket would
//! (`session::Socket::Relayed`), and serves it as it serves its own clients, the broker having
//! checked the user and their access to the VM.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow};
use qdw_protocol::broker::v1::broker_client::BrokerClient;
use qdw_protocol::broker::v1::{
    BrokerMessage, Close, Connect, ConnectFailed, Hello, HostMessage, Inventory, Metrics, Path,
    RelayMessage, Vm, broker_message, close, connect_failed, host_message, relay_message,
};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Endpoint};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::host::attestation::identity::{Identity, Resolver};
use crate::host::attestation::renewal;
use crate::host::exchanges::Exchanges;
use crate::session::{self, inbox};
use crate::vms::Vms;

/// How often the host looks for changes in its VMs, to tell the broker.
const INVENTORY_INTERVAL: Duration = Duration::from_secs(5);
/// How long the host waits before connecting again: doubled after each failure, up to the
/// longest.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LONGEST: Duration = Duration::from_secs(30);
/// How long before its certificate ends the host leaves a connection for one with the new
/// certificate, whatever sessions it carries.
const LAST_MOMENT: Duration = Duration::from_secs(5 * 60);
/// The HTTP/2 pings that tell a connection lost without a close (RFC 9113 6.7).
const KEEPALIVE: Duration = Duration::from_secs(10);
/// How long connecting to the broker may take.
const CONNECT_TIME: Duration = Duration::from_secs(10);
/// A user's signalling messages waiting for the session, at most, in bytes: a hello, an answer
/// and candidates take tens of KiB, and the broker takes up to 1 MiB in one message.
const RELAY_WAITING: usize = 2 * 1024 * 1024;
/// How long the broker has to end a relayed connection the host closed.
const CLOSE_TIME: Duration = Duration::from_secs(2);
/// Messages waiting for the broker on a stream: the signalling is a few messages a second.
const QUEUE: usize = 64;
/// The longest a metrics answer waits for room in the queue to the broker: past it, the answer
/// is dropped and the next request may be answered.
const METRICS_SEND_TIME: Duration = Duration::from_secs(10);

/// How the host reaches its broker.
#[derive(Clone)]
pub struct Settings {
    /// "https://broker.example.com:8443".
    pub url: String,
    /// The host's identifier, unique among the broker's hosts.
    pub host_id: String,
    /// The roots that authenticate the broker, instead of the system's.
    pub ca_bundle: Option<PathBuf>,
    /// How the host gets its certificate, with which it authenticates to the broker.
    pub attestation: crate::host::attestation::Settings,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("url", &self.url)
            .field("host_id", &self.host_id)
            .field("ca_bundle", &self.ca_bundle)
            .finish_non_exhaustive()
    }
}

type Client = BrokerClient<Channel>;

/// Stay connected to the broker until the server stops.
pub async fn keep(settings: Settings, vms: Arc<Vms>) {
    let mut stopping = vms.stopping();
    let served = async {
        let identity = Arc::new(identity(&settings.attestation).await);
        let (renewed_tx, renewed) = watch::channel(());
        let renewal = renewal::keep(
            settings.attestation.clone(),
            identity.clone(),
            renewed_tx,
            vms.stopping(),
        );
        tokio::join!(renewal, stay_connected(&settings, &identity, &vms, renewed));
    };
    tokio::select! {
        () = served => {}
        _ = stopping.wait_for(|stopping| *stopping) => {}
    }
}

/// The host's identity: its TPM may not be there yet as the host starts.
async fn identity(settings: &crate::host::attestation::Settings) -> Identity {
    let mut wait = RETRY_FIRST;
    loop {
        match Identity::new(settings) {
            Ok(identity) => return identity,
            Err(e) => {
                warn!(error = %format!("{e:#}"), retry_in = ?wait, "no identity for the broker");
            }
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(RETRY_LONGEST);
    }
}

/// Connect to the broker, again whenever the connection ends. `renewed` tells when the host has
/// a new certificate.
async fn stay_connected(
    settings: &Settings,
    identity: &Identity,
    vms: &Arc<Vms>,
    mut renewed: watch::Receiver<()>,
) {
    let mut wait = RETRY_FIRST;
    loop {
        let start = Instant::now();
        match connected(settings, identity, vms, &mut renewed).await {
            Ok(End::Renewed) => {
                info!("connecting to the broker again, with the host's new certificate");
                wait = RETRY_FIRST;
                continue;
            }
            Ok(End::Lost(reason)) => {
                wait = next_wait(wait, start.elapsed());
                warn!(url = settings.url, reason, retry_in = ?wait, "connection to the broker lost");
            }
            Err(e) => {
                warn!(url = settings.url, error = %format!("{e:#}"), retry_in = ?wait, "broker not reached");
            }
        }
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            // A new certificate may be what was missing.
            Ok(()) = renewed.changed() => {}
        }
        wait = (wait * 2).min(RETRY_LONGEST);
    }
}

/// How long to wait after a connection that lasted `lasted`, `wait` being next: from the first
/// wait again only if it held for a while. A broker that refuses the host (removed, enrolled
/// elsewhere) may take the connection first, and end it at once.
fn next_wait(wait: Duration, lasted: Duration) -> Duration {
    if lasted >= RETRY_LONGEST {
        RETRY_FIRST
    } else {
        wait
    }
}

/// How a connection to the broker ended, once the host was connected.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// It dropped, or the broker ended it: why.
    Lost(String),
    /// The host ended it, to connect again with its new certificate.
    Renewed,
}

/// Whether to leave the connection for one with the new certificate, the one in use ending at
/// `expires`. The broker ends the sessions it relays with the connection that asked for them,
/// so the change waits until there is none; but the broker ends the connection when its
/// certificate does.
fn leave_for_new_certificate(sessions: usize, now: SystemTime, expires: SystemTime) -> bool {
    sessions == 0 || now + LAST_MOMENT >= expires
}

/// Connect to the broker and serve it until the connection ends; an error when it could not
/// connect.
async fn connected(
    settings: &Settings,
    identity: &Identity,
    vms: &Arc<Vms>,
    renewed: &mut watch::Receiver<()>,
) -> Result<End> {
    // Before the certificate is read: one that comes after is a new one.
    renewed.mark_unchanged();
    let (client, expires) = client(settings, identity).await?;
    // Held by each session relayed.
    let sessions = Arc::new(());
    let (to_broker, outgoing) = mpsc::channel(QUEUE);
    let hello = host_message::Message::Hello(Hello {
        host_id: settings.host_id.clone(),
        version: env!("CARGO_PKG_VERSION").into(),
        enforces_exchanges: true,
    });
    let mut listed = inventory(vms).await;
    for message in [hello, host_message::Message::Inventory(listed.clone())] {
        to_broker
            .send(HostMessage {
                message: Some(message),
            })
            .await?;
    }
    let mut from_broker = client
        .clone()
        .control(ReceiverStream::new(outgoing))
        .await
        .context("opening the control stream")?
        .into_inner();
    info!(
        url = settings.url,
        host_id = settings.host_id,
        "connected to the broker"
    );
    let _connected = crate::metrics::broker_connected();
    // One metrics answer at a time: a request that comes while the last answer still waits to
    // be sent is dropped, so that a broker asking faster than its stream drains cannot pile up
    // tasks and encoded texts on the host.
    let metrics_answer = Arc::new(tokio::sync::Semaphore::new(1));
    let mut check = tokio::time::interval(INVENTORY_INTERVAL);
    check.tick().await;
    loop {
        tokio::select! {
            message = from_broker.message() => match message {
                Ok(Some(BrokerMessage { message: Some(broker_message::Message::Connect(connect)) })) => {
                    let span = info_span!("relayed", vm = connect.vm_uuid, connection = connect.connection);
                    let relayed = relay(client.clone(), connect, vms.clone(), to_broker.clone());
                    let session = sessions.clone();
                    tokio::spawn(
                        async move {
                            let _session = session;
                            relayed.await
                        }
                        .instrument(span),
                    );
                }
                Ok(Some(BrokerMessage { message: Some(broker_message::Message::MetricsRequest(request)) })) => {
                    // The same text as `/metrics`; encoded and sent from a task of its own, so that
                    // a full queue to the broker never holds the control loop.
                    let Ok(permit) = metrics_answer.clone().try_acquire_owned() else {
                        debug!(id = request.id, "metrics request dropped: the last answer still waits");
                        continue;
                    };
                    let to_broker = to_broker.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let text = crate::metrics::text().await;
                        let metrics = host_message::Message::Metrics(Metrics { id: request.id, text });
                        let answer = HostMessage { message: Some(metrics) };
                        if tokio::time::timeout(METRICS_SEND_TIME, to_broker.send(answer)).await.is_err() {
                            debug!(id = request.id, "metrics answer dropped: the broker did not take it");
                        }
                    });
                }
                // A message of a newer broker that this host does not know.
                Ok(Some(_)) => {}
                Ok(None) => return Ok(End::Lost("the broker ended the stream".into())),
                Err(status) => {
                    let reason = format!("{:?}: {}", status.code(), status.message());
                    return Ok(End::Lost(reason));
                }
            },
            _ = async {
                tokio::select! {
                    _ = check.tick() => {},
                    () = vms.inventory_changed() => {},
                }
            } => {
                if renewed.has_changed().unwrap_or(false)
                    && leave_for_new_certificate(
                        Arc::strong_count(&sessions) - 1,
                        SystemTime::now(),
                        expires,
                    )
                {
                    return Ok(End::Renewed);
                }
                let now = inventory(vms).await;
                if now != listed {
                    listed = now;
                    let message = host_message::Message::Inventory(listed.clone());
                    if to_broker.send(HostMessage { message: Some(message) }).await.is_err() {
                        return Ok(End::Lost("the stream to the broker closed".into()));
                    }
                }
            }
        }
    }
}

/// A gRPC client of the broker, connected in TLS: the broker authenticated by its certificate,
/// the host by its own (TLS client authentication), its key in the TPM. HTTP/2 (ALPN). And when
/// the host's certificate ends.
async fn client(settings: &Settings, identity: &Identity) -> Result<(Client, SystemTime)> {
    let mut roots = rustls::RootCertStore::empty();
    match &settings.ca_bundle {
        Some(path) => {
            use rustls::pki_types::pem::PemObject;
            let pem = tokio::fs::read(path)
                .await
                .with_context(|| format!("reading {}", path.display()))?;
            for certificate in rustls::pki_types::CertificateDer::pem_slice_iter(&pem) {
                roots.add(certificate?)?;
            }
        }
        None => {
            for certificate in rustls_native_certs::load_native_certs().certs {
                let _ = roots.add(certificate);
            }
        }
    }
    let (certified, expires) = identity.certified_key()?;
    let mut config = rustls::ClientConfig::builder_with_provider(crate::tls::provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_client_cert_resolver(Arc::new(Resolver(certified)));
    config.alpn_protocols = vec![b"h2".to_vec()];
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config));
    let connector = tower::service_fn(move |uri: tonic::codegen::http::Uri| {
        let tls = tls.clone();
        async move {
            let invalid =
                |what: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, what.to_owned());
            let host = uri
                .host()
                .ok_or_else(|| invalid("the broker's URL has no host"))?
                .to_owned();
            let port = uri.port_u16().unwrap_or(443);
            let tcp = tokio::net::TcpStream::connect((host.trim_matches(['[', ']']), port)).await?;
            tcp.set_nodelay(true)?;
            let name =
                rustls::pki_types::ServerName::try_from(host.trim_matches(['[', ']']).to_owned())
                    .map_err(|_| invalid("the broker's host is no name"))?;
            let stream = tls.connect(name, tcp).await?;
            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
        }
    });
    // tonic refuses an https:// address it does not do the TLS of itself: the connector does
    // it, given the address as http://; the requests keep the https:// origin.
    let plain = settings
        .url
        .strip_prefix("https://")
        .map(|rest| format!("http://{rest}"))
        .context("the broker's URL is https://")?;
    let origin: tonic::codegen::http::Uri = settings.url.parse().context("the broker's URL")?;
    let channel = Endpoint::from_shared(plain)
        .context("the broker's URL")?
        .origin(origin)
        .connect_timeout(CONNECT_TIME)
        .http2_keep_alive_interval(KEEPALIVE)
        .keep_alive_timeout(KEEPALIVE)
        .keep_alive_while_idle(true)
        .connect_with_connector(connector)
        .await
        .context("connecting")?;
    Ok((BrokerClient::new(channel), expires))
}

/// The host's VMs, as the broker hears of them.
async fn inventory(vms: &Vms) -> Inventory {
    Inventory {
        vms: vms
            .inventory()
            .await
            .into_iter()
            .map(|vm| Vm {
                uuid: vm.uuid,
                names: vm.names,
                label: vm.label.unwrap_or_default(),
                running: vm.running,
                startable: vm.startable,
                state: vm.state.into(),
            })
            .collect(),
    }
}

/// Serve a connection the broker asks for: open its relay stream, then the session, as for a
/// client of the host's own.
async fn relay(
    mut client: Client,
    connect: Connect,
    vms: Arc<Vms>,
    control: mpsc::Sender<HostMessage>,
) {
    let (to_broker, outgoing) = mpsc::channel(QUEUE);
    let named = RelayMessage {
        message: Some(relay_message::Message::Connection(
            connect.connection.clone(),
        )),
    };
    let _ = to_broker.send(named).await;
    let incoming = match client.relay(ReceiverStream::new(outgoing)).await {
        Ok(response) => response.into_inner(),
        Err(status) => {
            warn!(%status, "relay stream not opened");
            let failed = ConnectFailed {
                connection: connect.connection,
                reason: connect_failed::Reason::Unspecified.into(),
                detail: status.message().to_owned(),
            };
            let _ = control
                .send(HostMessage {
                    message: Some(host_message::Message::ConnectFailed(failed)),
                })
                .await;
            return;
        }
    };
    let socket = session::Socket::Relayed(Relayed::new(to_broker, incoming));
    let vm = connect.vm_uuid.clone();
    if let Err(e) = session::open(socket, &vms, admission(connect), &vm, vms.stopping()).await {
        warn!(error = %format!("{e:#}"), "relayed session ended");
    }
}

/// Who the user of a connection the broker asks for is, and what they may do there.
fn admission(connect: Connect) -> session::Admission<'static> {
    let (who, account) = connect
        .user
        .map(|u| {
            let name = if u.name.is_empty() {
                u.id.clone()
            } else {
                u.name
            };
            (name, u.id)
        })
        .unwrap_or_default();
    session::Admission::Broker {
        account,
        shadow: connect.shadow,
        rights: session::Rights {
            power: connect.power,
            may_shadow: connect.may_shadow,
            exchanges: Exchanges::from_broker(connect.exchanges.as_ref()),
            who,
        },
    }
}

/// The broker withdrew the user's access (`Close` with `REVOKED`): the session ends at once.
#[derive(Debug)]
pub struct Revoked;

impl std::fmt::Display for Revoked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the broker withdrew the user's access")
    }
}

impl std::error::Error for Revoked {}

/// What a message of the broker's side of a relay stream says: a WebSocket message of the
/// user's, nothing for the session (`None`), or the end of the user's access.
fn from_broker(message: RelayMessage) -> Result<Option<Vec<u8>>> {
    match message.message {
        Some(relay_message::Message::Data(bytes)) => Ok(Some(bytes)),
        Some(relay_message::Message::Close(c)) if c.reason() == close::Reason::Revoked => {
            Err(Revoked.into())
        }
        _ => Ok(None),
    }
}

/// Whether `e` is, or was caused by, the broker withdrawing the user's access.
pub fn revoked(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<Revoked>())
}

/// A user's signalling, relayed by the broker: one WebSocket message per relay message.
pub struct Relayed {
    /// `None` once the host's side ended (`close`).
    to_broker: Option<mpsc::Sender<RelayMessage>>,
    /// The user's messages, or what broke the stream.
    incoming: inbox::Receiver<Result<Vec<u8>>>,
    /// Turns true when the broker withdraws the user's access.
    revoked: watch::Receiver<bool>,
    /// Reads the broker's side of the stream until it ends.
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for Relayed {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// Read the broker's side of a relay stream as it comes, whatever the session waits on: the end
/// of the user's access is seen at once, not after the messages before it.
async fn read(
    mut stream: impl tokio_stream::Stream<Item = Result<RelayMessage, tonic::Status>> + Unpin,
    messages: inbox::Sender<Result<Vec<u8>>>,
    revoked: watch::Sender<bool>,
) {
    use tokio_stream::StreamExt;
    while let Some(message) = stream.next().await {
        let taken = match message.map(from_broker) {
            Ok(Ok(Some(bytes))) => {
                let length = bytes.len();
                messages.send(Ok(bytes), length)
            }
            Ok(Ok(None)) => Ok(()),
            Ok(Err(_revoked)) => {
                revoked.send_replace(true);
                break;
            }
            Err(status) => {
                let _ = messages.send(Err(status.into()), 0);
                return;
            }
        };
        if taken.is_err() {
            break;
        }
    }
    // The session ends. The stream is still read to its end: dropped, it would be cancelled, and
    // the host's last messages lost (`close`).
    while let Some(Ok(_)) = stream.next().await {}
}

impl Relayed {
    pub(crate) fn new(
        to_broker: mpsc::Sender<RelayMessage>,
        stream: impl tokio_stream::Stream<Item = Result<RelayMessage, tonic::Status>>
        + Send
        + Unpin
        + 'static,
    ) -> Self {
        let (messages, incoming) = inbox::channel(RELAY_WAITING);
        let (revoked_tx, revoked) = watch::channel(false);
        Self {
            to_broker: Some(to_broker),
            incoming,
            revoked,
            reader: tokio::spawn(read(stream, messages, revoked_tx).in_current_span()),
        }
    }

    /// Resolves when the session must end, whatever it waits on: the broker withdrew the user's
    /// access ([`Revoked`]), or the user's messages come faster than they are read.
    pub fn cut(&self) -> impl Future<Output = anyhow::Error> + Send + use<> {
        let mut revoked = self.revoked.clone();
        let overflowed = self.incoming.overflowed();
        async move {
            let revoked = async {
                // Without its sender, the stream ended otherwise.
                if revoked.wait_for(|revoked| *revoked).await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                () = revoked => Revoked.into(),
                () = overflowed => anyhow!("too many signalling messages unread"),
            }
        }
    }

    pub async fn send(&mut self, bytes: Vec<u8>) -> Result<()> {
        let to_broker = self
            .to_broker
            .as_ref()
            .ok_or_else(|| anyhow!("the session ended"))?;
        to_broker
            .send(RelayMessage {
                message: Some(relay_message::Message::Data(bytes)),
            })
            .await
            .map_err(|_| anyhow!("the broker ended the connection"))
    }

    /// Tells the broker the way the session's media go.
    pub async fn path(&mut self, path: Path) -> Result<()> {
        let to_broker = self
            .to_broker
            .as_ref()
            .ok_or_else(|| anyhow!("the session ended"))?;
        to_broker
            .send(RelayMessage {
                message: Some(relay_message::Message::Path(path)),
            })
            .await
            .map_err(|_| anyhow!("the broker ended the connection"))
    }

    /// The next message; `None` when the user's WebSocket closed, [`Revoked`] when the broker
    /// withdrew the user's access.
    pub async fn receive(&mut self) -> Result<Option<Vec<u8>>> {
        tokio::select! {
            biased;
            e = self.cut() => Err(e),
            message = self.incoming.recv() => message.transpose(),
        }
    }

    /// The session ends: the user's WebSocket closes with `code`. The host's side of the stream
    /// ends after the Close, and the broker ends its own: until then, the call stays, as
    /// dropping it would cancel the stream (RST_STREAM, RFC 9113 8.1) and lose the messages not
    /// yet delivered, the last ones, which say why the session ended.
    pub async fn close(&mut self, code: u16) {
        let Some(to_broker) = self.to_broker.take() else {
            return;
        };
        let ended = async {
            let _ = to_broker
                .send(RelayMessage {
                    message: Some(relay_message::Message::Close(Close {
                        code: code.into(),
                        ..Default::default()
                    })),
                })
                .await;
            drop(to_broker);
            let _ = (&mut self.reader).await;
        };
        if tokio::time::timeout(CLOSE_TIME, ended).await.is_err() {
            debug!("the broker did not end the relayed connection in time");
        }
    }
}

/// The settings, refused when they cannot work.
pub fn settings(
    url: String,
    host_id: String,
    ca_bundle: Option<PathBuf>,
    attestation: crate::host::attestation::Settings,
) -> Result<Settings> {
    if !url.starts_with("https://") {
        anyhow::bail!("the broker's URL is https://host:port: the host talks to it in TLS only");
    }
    if host_id.trim().is_empty() {
        anyhow::bail!("no host_id");
    }
    Ok(Settings {
        url,
        host_id,
        ca_bundle,
        attestation,
    })
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;

    use qdw_protocol::broker::v1::MetricsRequest;
    use qdw_protocol::broker::v1::broker_server::{Broker, BrokerServer};
    use qdw_protocol::v1::{ClientMessage, Hello as ClientHello, ServerMessage};
    use qdw_protocol::{Message, v1};
    use tokio_stream::{Stream, StreamExt};
    use tonic::transport::{Identity, Server, ServerTlsConfig};
    use tonic::{Request, Response, Status, Streaming};

    use super::*;

    type Messages<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

    /// What the test broker saw of the host.
    #[derive(Default)]
    struct Seen {
        hello: Option<Hello>,
        /// Whether the second message was the inventory.
        inventory: bool,
        /// A third message soon after: the host sends nothing more until its VMs change.
        more: bool,
    }

    /// A broker that takes the host's Hello and inventory, asks for two connections, and plays
    /// their users: a hello that decodes nothing, then the host's answer. The first uses the VM;
    /// the second, "watch", is view-only without the right to watch.
    struct TestBroker {
        seen: mpsc::Sender<Seen>,
        /// By connection.
        answer: mpsc::Sender<(String, Vec<ServerMessage>, Option<u32>)>,
        /// The host's answer to the broker's MetricsRequest.
        metrics: mpsc::Sender<Metrics>,
    }

    /// The host authenticated with a certificate (the TLS layer verified it against the test
    /// authority).
    fn checked<T>(request: &Request<T>) -> Result<(), Status> {
        match request.peer_certs() {
            Some(certificates) if !certificates.is_empty() => Ok(()),
            _ => Err(Status::unauthenticated("no host certificate")),
        }
    }

    /// A test authority and a host's certificate from it, written where the host keeps its own
    /// (a host without a TPM: its key in a file). The authority's certificate, PEM.
    fn host_certificate(state: &std::path::Path) -> String {
        use rcgen::{
            BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
            KeyPair,
        };
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.distinguished_name
            .push(DnType::CommonName, "Test hosts CA");
        ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        let ca_cert = ca.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca, ca_key);
        let key = KeyPair::generate().unwrap();
        let mut host = CertificateParams::new(Vec::<String>::new()).unwrap();
        host.distinguished_name.push(DnType::CommonName, "host-1");
        host.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let cert = host.signed_by(&key, &issuer).unwrap();
        std::fs::create_dir_all(state).unwrap();
        std::fs::write(state.join("host.pem"), cert.pem() + &ca_cert.pem()).unwrap();
        std::fs::write(state.join("host-key.pk8"), key.serialize_der()).unwrap();
        ca_cert.pem()
    }

    #[tonic::async_trait]
    impl Broker for TestBroker {
        type ControlStream = Messages<BrokerMessage>;
        type RelayStream = Messages<RelayMessage>;

        async fn control(
            &self,
            request: Request<Streaming<HostMessage>>,
        ) -> Result<Response<Self::ControlStream>, Status> {
            checked(&request)?;
            let mut host = request.into_inner();
            let mut seen = Seen::default();
            if let Some(host_message::Message::Hello(hello)) =
                host.message().await?.and_then(|m| m.message)
            {
                seen.hello = Some(hello);
            }
            seen.inventory = matches!(
                host.message().await?.and_then(|m| m.message),
                Some(host_message::Message::Inventory(_))
            );
            seen.more = tokio::time::timeout(Duration::from_millis(300), host.message())
                .await
                .is_ok();
            self.seen.send(seen).await.unwrap();
            let connect = |connection: &str, shadow| BrokerMessage {
                message: Some(broker_message::Message::Connect(Connect {
                    connection: connection.into(),
                    vm_uuid: "b8ff54ee-77f5-43dd-aa19-de8eaed5eb75".into(),
                    user: Some(qdw_protocol::broker::v1::User {
                        id: "https://idp|alice".into(),
                        name: "Alice".into(),
                    }),
                    shadow,
                    power: false,
                    may_shadow: false,
                    exchanges: None,
                })),
            };
            let request = BrokerMessage {
                message: Some(broker_message::Message::MetricsRequest(MetricsRequest {
                    id: 7,
                })),
            };
            // The host's answer to the request, among what it sends next.
            let metrics = self.metrics.clone();
            tokio::spawn(async move {
                while let Ok(Some(message)) = host.message().await {
                    if let Some(host_message::Message::Metrics(m)) = message.message {
                        let _ = metrics.send(m).await;
                    }
                }
            });
            // The stream stays open after the Connect, as the host's connection does.
            let sent = [connect("use", false), connect("watch", true), request];
            let stream = tokio_stream::iter(sent.map(Ok)).chain(tokio_stream::pending());
            Ok(Response::new(Box::pin(stream)))
        }

        async fn relay(
            &self,
            request: Request<Streaming<RelayMessage>>,
        ) -> Result<Response<Self::RelayStream>, Status> {
            checked(&request)?;
            let mut host = request.into_inner();
            let Some(relay_message::Message::Connection(c)) =
                host.message().await?.and_then(|m| m.message)
            else {
                return Err(Status::invalid_argument("the connection first"));
            };
            // The user's hello: no codec it decodes.
            let hello = ClientMessage {
                message: Some(v1::client_message::Message::Hello(ClientHello::default())),
            }
            .encode_to_vec();
            let answer = self.answer.clone();
            // The broker's side: the user's hello, then the end, once the host's side ended.
            let (to_host, from_broker) = mpsc::channel(4);
            to_host
                .send(Ok(RelayMessage {
                    message: Some(relay_message::Message::Data(hello)),
                }))
                .await
                .unwrap();
            tokio::spawn(async move {
                let _to_host = to_host;
                let (mut messages, mut close) = (Vec::new(), None);
                while let Ok(Some(message)) = host.message().await {
                    match message.message {
                        Some(relay_message::Message::Data(bytes)) => {
                            messages.push(ServerMessage::decode(bytes.as_slice()).unwrap());
                        }
                        Some(relay_message::Message::Close(c)) => close = Some(c.code),
                        _ => {}
                    }
                }
                answer.send((c, messages, close)).await.unwrap();
            });
            Ok(Response::new(Box::pin(ReceiverStream::new(from_broker))))
        }
    }

    /// The host changes certificates between sessions; with one still open, only when the
    /// certificate in use is about to end.
    #[test]
    fn a_new_certificate_waits_for_the_sessions() {
        let now = SystemTime::now();
        let day = Duration::from_secs(86_400);
        assert!(leave_for_new_certificate(0, now, now + day));
        assert!(!leave_for_new_certificate(1, now, now + day));
        assert!(leave_for_new_certificate(1, now, now + LAST_MOMENT));
        assert!(leave_for_new_certificate(1, now, now - day));
    }

    /// A connection that held starts the waits over; one the broker ended at once does not.
    #[test]
    fn the_wait_after_a_connection() {
        let wait = Duration::from_secs(8);
        assert_eq!(next_wait(wait, Duration::from_millis(1)), wait);
        assert_eq!(next_wait(wait, RETRY_LONGEST), RETRY_FIRST);
    }

    /// The broker's side of a relay stream: the user's messages pass, a Close that revokes the
    /// user's access ends the session as such, through any context added on the way, and
    /// anything else is not for the session.
    #[test]
    fn broker_messages() {
        let message = |m| RelayMessage { message: Some(m) };
        let data = message(relay_message::Message::Data(vec![1, 2]));
        assert_eq!(from_broker(data).unwrap(), Some(vec![1, 2]));
        let revoke = message(relay_message::Message::Close(Close {
            code: 0,
            reason: close::Reason::Revoked.into(),
        }));
        let e = from_broker(revoke).unwrap_err().context("receiving");
        assert!(revoked(&e));
        let close = message(relay_message::Message::Close(Close::default()));
        assert_eq!(from_broker(close).unwrap(), None);
        assert_eq!(from_broker(RelayMessage::default()).unwrap(), None);
        assert!(!revoked(&anyhow!("the broker ended the connection")));
    }

    /// Each right the broker gives reaches the session as itself, and the user under both names.
    #[test]
    fn the_rights_are_those_the_broker_says() {
        let admitted = |change: fn(&mut Connect)| {
            let mut connect = Connect {
                user: Some(qdw_protocol::broker::v1::User {
                    id: "https://idp|alice".into(),
                    name: "Alice".into(),
                }),
                exchanges: Some(Default::default()),
                ..Default::default()
            };
            change(&mut connect);
            let session::Admission::Broker {
                account,
                shadow,
                rights,
            } = admission(connect)
            else {
                panic!("not the broker's");
            };
            assert_eq!(account, "https://idp|alice");
            (shadow, rights)
        };
        let nothing = || session::Rights {
            who: "Alice".into(),
            ..Default::default()
        };
        assert_eq!(admitted(|_| {}), (false, nothing()));
        assert_eq!(admitted(|c| c.shadow = true), (true, nothing()));
        let power = session::Rights {
            power: true,
            ..nothing()
        };
        assert_eq!(admitted(|c| c.power = true), (false, power));
        let may_shadow = session::Rights {
            may_shadow: true,
            ..nothing()
        };
        assert_eq!(admitted(|c| c.may_shadow = true), (false, may_shadow));
        let camera = session::Rights {
            exchanges: Exchanges {
                camera: true,
                ..Default::default()
            },
            ..nothing()
        };
        let allow_camera = |c: &mut Connect| c.exchanges.as_mut().unwrap().camera = true;
        assert_eq!(admitted(allow_camera), (false, camera));
        // Without a name to show, the identity.
        let unnamed = |c: &mut Connect| c.user.as_mut().unwrap().name.clear();
        assert_eq!(admitted(unnamed).1.who, "https://idp|alice");
    }

    fn relayed(
        messages: Vec<RelayMessage>,
    ) -> (
        Relayed,
        mpsc::Receiver<RelayMessage>,
        mpsc::Sender<Result<RelayMessage, Status>>,
    ) {
        let (to_broker, sent) = mpsc::channel(QUEUE);
        let (more, rest) = mpsc::channel(1);
        let stream = tokio_stream::iter(messages.into_iter().map(Ok));
        let stream = stream.chain(ReceiverStream::new(rest));
        (Relayed::new(to_broker, stream), sent, more)
    }

    fn data(bytes: Vec<u8>) -> RelayMessage {
        RelayMessage {
            message: Some(relay_message::Message::Data(bytes)),
        }
    }

    /// The broker's withdrawal of the user's access is told while the session reads nothing,
    /// and goes before the messages that still wait.
    #[tokio::test]
    async fn a_revocation_overtakes_unread_messages() {
        let mut messages = vec![data(vec![1]); 100];
        messages.push(RelayMessage {
            message: Some(relay_message::Message::Close(Close {
                code: 0,
                reason: close::Reason::Revoked.into(),
            })),
        });
        let (mut relayed, _sent, _more) = relayed(messages);
        let cut = tokio::time::timeout(Duration::from_secs(5), relayed.cut());
        assert!(revoked(&cut.await.expect("not told")));
        assert!(revoked(&relayed.receive().await.unwrap_err()));
    }

    /// Messages in order, then the end of the stream, which ends nothing by itself.
    #[tokio::test]
    async fn relayed_messages_in_order() {
        let (mut relayed, _sent, more) = relayed(vec![data(vec![1]), data(vec![2])]);
        drop(more);
        assert_eq!(relayed.receive().await.unwrap(), Some(vec![1]));
        assert_eq!(relayed.receive().await.unwrap(), Some(vec![2]));
        assert_eq!(relayed.receive().await.unwrap(), None);
        let cut = tokio::time::timeout(Duration::from_millis(50), relayed.cut());
        assert!(cut.await.is_err());
    }

    /// The link to the broker broken: told after the messages before it, and not as a
    /// revocation.
    #[tokio::test]
    async fn a_broken_link_is_no_revocation() {
        let (mut relayed, _sent, more) = relayed(vec![data(vec![1])]);
        more.send(Err(Status::unavailable("broken"))).await.unwrap();
        assert_eq!(relayed.receive().await.unwrap(), Some(vec![1]));
        assert!(!revoked(&relayed.receive().await.unwrap_err()));
    }

    /// A user whose messages pile up unread ends their session, and not as a revocation. The
    /// host's last words still go: the stream is read until the broker ends it.
    #[tokio::test]
    async fn unread_messages_are_bounded() {
        let count = RELAY_WAITING / 1024 + 1;
        let (mut relayed, mut sent, more) = relayed(vec![data(vec![0; 1024]); count]);
        let cut = tokio::time::timeout(Duration::from_secs(5), relayed.cut());
        assert!(!revoked(&cut.await.expect("not told")));
        assert!(!relayed.reader.is_finished());
        let broker = async {
            let close = sent.recv().await.unwrap().message;
            assert!(matches!(close, Some(relay_message::Message::Close(_))));
            drop(more);
        };
        tokio::join!(relayed.close(1000), broker);
        assert!(relayed.reader.is_finished());
    }

    /// The host connects to a broker in TLS with its certificate, says hello, lists its VMs and
    /// sends nothing else (no page), and serves the connection it is asked for as its own
    /// clients: here a client that decodes nothing, refused with the reason, and a normal close.
    #[tokio::test]
    async fn host_serves_the_broker() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let key = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let dir = std::env::temp_dir().join(format!("qdw-broker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ca = dir.join("ca.pem");
        std::fs::write(&ca, key.cert.pem()).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen_tx, mut seen) = mpsc::channel(1);
        let (answer_tx, mut answer) = mpsc::channel(1);
        let (metrics_tx, mut metrics) = mpsc::channel(1);
        let identity = Identity::from_pem(key.cert.pem(), key.signing_key.serialize_pem());
        let state = dir.join("state");
        let hosts_ca = host_certificate(&state);
        tokio::spawn(
            Server::builder()
                .tls_config(
                    ServerTlsConfig::new()
                        .identity(identity)
                        .client_ca_root(tonic::transport::Certificate::from_pem(hosts_ca)),
                )
                .unwrap()
                .add_service(BrokerServer::new(TestBroker {
                    seen: seen_tx,
                    answer: answer_tx,
                    metrics: metrics_tx,
                }))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );

        let config = crate::config::parse(Vec::new()).unwrap();
        let vms = Vms::new(crate::vms::providers::Providers::default(), config.vm);
        let attestation = crate::host::attestation::Settings {
            directory: format!("https://localhost:{port}/acme/directory"),
            host_id: "host-1".into(),
            roots: None,
            state,
            tpm: None,
            enrollment: None,
        };
        let settings = settings(
            format!("https://localhost:{port}"),
            "host-1".into(),
            Some(ca),
            attestation,
        )
        .unwrap();
        tokio::spawn(keep(settings, vms.clone()));

        let seen = seen.recv().await.unwrap();
        let hello = seen.hello.unwrap();
        assert_eq!(hello.host_id, "host-1");
        assert!(hello.enforces_exchanges);
        assert!(seen.inventory);
        // No page: the broker serves its own.
        assert!(!seen.more);
        let mut refusals = std::collections::BTreeMap::new();
        for _ in 0..2 {
            let (connection, messages, close) = answer.recv().await.unwrap();
            let Some(v1::server_message::Message::Error(error)) =
                messages.first().and_then(|m| m.message.clone())
            else {
                panic!("an error first: {messages:?}");
            };
            assert_eq!(close, Some(1000));
            refusals.insert(connection, error.message);
        }
        assert!(refusals["use"].contains("does not decode"), "{refusals:?}");
        assert!(refusals["watch"].contains("not allowed"), "{refusals:?}");
        // The metrics, asked over the control stream: the text `/metrics` serves.
        let metrics = metrics.recv().await.unwrap();
        assert_eq!(metrics.id, 7);
        assert!(
            metrics.text.contains("qdw_broker_connected"),
            "{}",
            metrics.text
        );
        assert!(metrics.text.ends_with("# EOF\n"), "{}", metrics.text);
        vms.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_refused() {
        let attestation = crate::host::attestation::Settings {
            directory: "https://broker:8443/acme/directory".into(),
            host_id: "h".into(),
            roots: None,
            state: "/nonexistent".into(),
            tpm: None,
            enrollment: None,
        };
        let ok = |url: &str, id: &str| {
            settings(url.into(), id.into(), None, attestation.clone()).is_ok()
        };
        assert!(ok("https://broker:8443", "h"));
        assert!(!ok("http://broker:8443", "h"));
        assert!(!ok("https://broker:8443", " "));
    }
}
