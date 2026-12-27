// SPDX-License-Identifier: MPL-2.0

//! A client's signalling, over its WebSocket or relayed by the broker: its hello, its account
//! checked, the VM found and attached to, then its session.

use std::time::Duration;

use anyhow::Result;
use axum::extract::ws::{Message as WsMessage, WebSocket};
use tokio::sync::watch;
use tracing::{Instrument, debug, info, warn};

use qdw_protocol::Message;
use qdw_protocol::v1::{ClientMessage, Error, ServerMessage, client_message, server_message};

use super::transport::Path;
use super::viewer::{Departure, viewer};
use crate::config::Auth;
use crate::guest::agent;
use crate::host::access::{Checks, MAX_USER};
use crate::host::audit;
use crate::host::exchanges::Exchanges;
use crate::vms::Vms;
use str0m::CandidateKind;

/// What a client may do beyond using or watching the VM, and who it is, for the guest's user.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rights {
    /// Ask the VM's power actions.
    pub(crate) power: bool,
    /// Watch the VM's session, with its guest user's consent.
    pub(crate) may_shadow: bool,
    /// What it may exchange with the VM; nothing for a shadow client, whatever this says.
    pub(crate) exchanges: Exchanges,
    /// Its user's name, which the guest's user is shown when asked.
    pub(crate) who: String,
}

/// The error that asks a client for an account: the page shows its login form on it.
const ACCOUNT_REQUIRED: &str = "an account is required";

/// How long a client has to say hello, its account in it: the page and the native client say
/// it as soon as the WebSocket opens, and a connection that says nothing is not kept.
const HELLO_TIME: std::time::Duration = std::time::Duration::from_secs(10);
/// The most codecs a hello lists: a browser's has some twenty.
const MAX_CODECS: usize = 256;
/// How long a client has to take a signalling message: small and rare, they fit the connection's
/// buffers unless the client stopped reading.
const SEND_TIME: Duration = Duration::from_secs(10);
/// How long a client has to take the close.
const CLOSE_TIME: Duration = Duration::from_secs(2);
/// How long a wrong account waits for its answer: guessing passwords takes that long each.
const REFUSAL_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

/// Who decides that a client may open a VM.
pub enum Admission<'a> {
    /// This server: its accounts, the client's in its hello.
    Local {
        auth: &'a Auth,
        checks: &'a std::sync::Arc<Checks>,
        /// The client's address, for the audit trail: the reverse proxy's when there is one.
        peer: std::net::IpAddr,
        /// The portal's sessions and the page's session cookie, if it sent one: a user signed
        /// in on the portal needs no password in its hello, while that session lasts when the
        /// hello comes.
        session: Option<(&'a super::portal::Sessions, String)>,
    },
    /// The broker that relays the connection, which checked the user's sign-in and their
    /// access to the VM it names.
    Broker {
        /// The user's stable identity, as the broker gives it, for the audit trail.
        account: String,
        /// View-only, as the broker says; the client may ask it too.
        shadow: bool,
        /// What else the user may do, as the broker says.
        rights: Rights,
    },
}

/// A client came for the VM `id` (a UUID or a name): its hello, its account checked, whether
/// it decodes the video, then the VM, found, started or attached to if need be, and the
/// session.
pub async fn open(
    mut socket: Socket,
    vms: &Vms,
    admission: Admission<'_>,
    id: &str,
    stopping: watch::Receiver<bool>,
) -> Result<()> {
    let hello = match tokio::time::timeout(HELLO_TIME, receive(&mut socket)).await {
        Ok(Ok(Some(client_message::Message::Hello(hello)))) => hello,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(e)) => return Err(e),
        Ok(Ok(Some(_))) | Err(_) => anyhow::bail!("no hello"),
    };
    // Each takes far more room here than in the message, kept while the sign-in waits.
    if hello.codecs.len() > MAX_CODECS {
        anyhow::bail!("{} codecs in the hello", hello.codecs.len());
    }
    let mut shadow = hello.shadow;
    // The VMs the client may open: all without accounts, those of its account otherwise; the one
    // the broker names, for a connection it relays. And what else it may do, as its account or
    // the broker says (never without accounts): ask the VM's power actions, watch its session.
    // Who, for the audit trail: the account, the client's address when the server sees it.
    // When a signed-in session ends, for its user to sign in again: with the server's accounts.
    // And what turns true when its user signs out of the portal: never, its sender gone, for a
    // session opened otherwise.
    let mut signed_out = tokio::sync::watch::channel(false).1;
    let (grant, rights, account, addr, expires) = match admission {
        Admission::Broker {
            account,
            shadow: view_only,
            rights,
        } => {
            shadow |= view_only;
            info!(
                id,
                user = rights.who,
                shadow,
                power = rights.power,
                may_shadow = rights.may_shadow,
                exchanges = ?rights.exchanges,
                "relayed by the broker"
            );
            (
                crate::host::access::Grant::Only(vec![id.to_owned()]),
                rights,
                account,
                None,
                None,
            )
        }
        Admission::Local {
            auth: Auth::None,
            peer,
            ..
        } => (
            crate::host::access::Grant::All,
            Rights {
                exchanges: Exchanges::ALL,
                ..Rights::default()
            },
            String::new(),
            Some(peer),
            None,
        ),
        Admission::Local {
            auth: Auth::Password(accounts),
            checks,
            peer,
            session,
        } => {
            let signed_in = session.and_then(|(sessions, token)| sessions.current(&token));
            let (account, expires) = if !hello.user.is_empty() {
                let signed = sign_in(accounts, checks, &hello.user, &hello.password, peer).await?;
                let account = match signed {
                    SignIn::Done(account) => account,
                    SignIn::Wrong => {
                        refuse(&mut socket, "wrong user or password").await;
                        return Ok(());
                    }
                    SignIn::Busy => {
                        // Without an Error, which would be final: the page tries again, later
                        // each time, after a connection the server failed.
                        close(&mut socket, axum::extract::ws::close_code::ERROR).await;
                        return Ok(());
                    }
                };
                let expires = tokio::time::Instant::now() + accounts.session_lifetime;
                (account, expires)
            } else if let Some((account, session)) = signed_in.as_ref().and_then(|session| {
                accounts
                    .account(&session.user)
                    .map(|account| (account, session))
            }) {
                // Signed in on the portal: until its session ends.
                let expires = tokio::time::Instant::from_std(session.expires);
                signed_out = session.signed_out.clone();
                (account.clone(), expires)
            } else {
                // No account given: the client asks for one, with no delay (nothing is guessed).
                refuse(&mut socket, ACCOUNT_REQUIRED).await;
                return Ok(());
            };
            info!(
                id,
                user = account.user,
                power = account.power,
                may_shadow = account.shadow,
                "logged in"
            );
            let rights = Rights {
                power: account.power,
                may_shadow: account.shadow,
                exchanges: Exchanges::ALL,
                who: account.user.clone(),
            };
            (
                account.grant,
                rights,
                account.user,
                Some(peer),
                Some(expires),
            )
        }
    };
    // The client, in the audit trail from here: past its sign-in, if the server has accounts.
    let mut audited = audit::Client::new(&account, id, addr);
    // Watching another's session takes the right to; the guest's user is asked later, once the
    // VM is attached.
    if shadow && !rights.may_shadow {
        info!(id, "shadow client refused: no right to watch");
        audited.refused("shadow");
        refuse(&mut socket, "watching this VM's session is not allowed").await;
        return Ok(());
    }
    // A client that does not decode the video is told so before the VM starts for it.
    let config = vms.config();
    let (codec, full_chroma) = (config.settings.codec, config.settings.full_chroma);
    if !hello
        .codecs
        .iter()
        .any(|c| codec.decoded_by(full_chroma, c))
    {
        let wanted = codec.mime_type();
        let message = if full_chroma {
            format!("this client does not decode {wanted} in 4:4:4 in WebRTC")
        } else {
            format!("this client does not decode {wanted} in WebRTC")
        };
        info!(id, message, "client refused");
        refuse(&mut socket, &message).await;
        return Ok(());
    }
    // Which VM, now the client may know.
    let uuid = match vms.uuid_of(id).await {
        Ok(Some(uuid)) => uuid,
        Ok(None) => {
            audited.refused("vm");
            refuse(&mut socket, "no such VM on this host").await;
            return Ok(());
        }
        // Several VMs go by the name: which ones is for a client that may open them all, and
        // the same answer as for no VM otherwise.
        Err(e) => {
            let message = format!("{e:#}");
            warn!(id, error = message, "client refused");
            audited.refused("vm");
            let told = match grant {
                crate::host::access::Grant::All => &message,
                crate::host::access::Grant::Only(_) => "no such VM on this host",
            };
            refuse(&mut socket, told).await;
            return Ok(());
        }
    };
    let uuid = uuid.as_str();
    audited.found(uuid);
    // A VM the account may not open is one the client does not know of: the same answer as for
    // a VM the host does not run, and the VM is neither started nor attached to.
    if !granted(vms, &grant, uuid).await {
        info!(id, uuid, user = hello.user, "VM not granted to the user");
        audited.refused("vm");
        refuse(&mut socket, "no such VM on this host").await;
        return Ok(());
    }
    // The VM now: started if it is off and its manager may, attached if need be.
    let attached = match vms.client(uuid).await {
        Ok(Some(client)) => Ok(client),
        Ok(None) => {
            audited.refused("vm");
            Err("no such VM on this host".to_string())
        }
        Err(e) => Err(format!("{e:#}")),
    };
    let mut client = match attached {
        Ok(client) => {
            audited.named(client.name());
            client
        }
        Err(message) => {
            warn!(uuid, error = message, "VM not attached");
            refuse(&mut socket, &message).await;
            return Ok(());
        }
    };
    let span = client.span().clone();
    let codecs = hello.codecs;
    let server_stopping = stopping.clone();
    // The user's session, then the guest told the user left: the server waits for both, should
    // it stop meanwhile.
    let departing = (!shadow).then(|| vms.departing());
    let (ended, user) = viewer(
        socket, &client, codecs, shadow, rights, audited, stopping, expires, signed_out,
    )
    .instrument(span.clone())
    .await;
    let departure = {
        let _entered = span.enter();
        match &ended {
            Ok(departure) => {
                info!(?departure, "viewer left");
                *departure
            }
            Err(e) => {
                warn!(error = %format!("{e:#}"), "viewer session ended");
                Departure::Lost
            }
        }
    };
    // A client that may come back keeps the VM attached a while.
    if departure != Departure::Lost {
        client.leaves();
    }
    // The guest is told its user left: at once when the user said so or the server stops, a
    // while after a lost connection, for the client to come back first; not when another user
    // took the session, nor when the VM stopped.
    let Some(user) = user else {
        return Ok(());
    };
    let Some(delay) = tell_after(departure) else {
        return Ok(());
    };
    let tell = async move {
        // The VM stays attached until then.
        wait_to_tell(delay, server_stopping).await;
        let shared = client.shared();
        if !*shared.vm_stopped.borrow() {
            let told = shared
                .user
                .after_leaving(user, || agent::user_left(&shared.agent))
                .await;
            if !told {
                debug!("another user came: the guest is not told the last one left");
            }
        }
        // Nothing to wait for any more: the VM need not stay attached for long.
        client.leaves();
        drop(client);
        drop(departing);
    }
    .instrument(span);
    if delay.is_zero() {
        tell.await;
    } else {
        tokio::spawn(tell);
    }
    Ok(())
}

/// How long after `departure` the guest is told its user left: `None` when it is not (another
/// user took the session, the VM stopped, a shadow client's watching stopped).
fn tell_after(departure: Departure) -> Option<Duration> {
    match departure {
        Departure::Left
        | Departure::ServerStopping
        | Departure::Expired
        | Departure::SignedOut
        | Departure::Revoked => Some(Duration::ZERO),
        Departure::Lost => Some(TELL_AFTER_LOST),
        Departure::TakenOver | Departure::VmStopped | Departure::ConsentStopped => None,
    }
}

/// Wait `delay` before the guest is told its user left; no longer once the server stops.
async fn wait_to_tell(delay: Duration, mut server_stopping: watch::Receiver<bool>) {
    if delay.is_zero() {
        return;
    }
    tokio::select! {
        () = tokio::time::sleep(delay) => {}
        _ = server_stopping.wait_for(|stopping| *stopping) => {}
    }
}

/// How long after a lost connection the guest is told its user left, unless a user came
/// meanwhile: as long as a VM stays attached for a client that was cut off.
const TELL_AFTER_LOST: Duration = Duration::from_secs(60);

/// What a sign-in came to.
pub(crate) enum SignIn {
    Done(crate::host::access::Account),
    /// The user or the password is wrong.
    Wrong,
    /// Too many sign-ins wait: nothing was checked.
    Busy,
}

/// The account of `user` if `password` is its, or `Wrong` after `REFUSAL_DELAY`: guessing
/// passwords takes that long each. Argon2 takes its time and memory: the check runs off the
/// async threads, a few at once (`checks`), and goes in the audit trail and the metrics.
pub(crate) async fn sign_in(
    accounts: &crate::host::access::Accounts,
    checks: &std::sync::Arc<Checks>,
    user: &str,
    password: &str,
    peer: std::net::IpAddr,
) -> Result<SignIn> {
    if user.len() > MAX_USER {
        // No account's, and not for the logs or the memory of the failures.
        info!(%peer, length = user.len(), "wrong user or password: the user's name is too long");
        audit::authenticated(user, Some(peer), false);
        crate::metrics::metrics().auth_failures.inc();
        tokio::time::sleep(REFUSAL_DELAY).await;
        return Ok(SignIn::Wrong);
    }
    let waited = std::time::Instant::now();
    // The turn is the check's, not the caller's: kept until the check ends, which goes on if the
    // caller is dropped (a request cancelled), so that no more than `checks` ever run at once.
    let Some(turn) = checks.turn(peer).await else {
        // Not at `info`: a flood would fill the logs. The metric tells it.
        debug!(%peer, user, "sign-in refused without a check: too many wait");
        crate::metrics::metrics().auth_busy.inc();
        return Ok(SignIn::Busy);
    };
    let name = user;
    let (accounts, user, password) = (accounts.clone(), user.to_owned(), password.to_owned());
    crate::metrics::metrics()
        .auth_wait
        .observe(waited.elapsed().as_secs_f64());
    let account = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        let account = accounts.check(&user, &password).cloned();
        // Recorded with the check, which goes to its end even if the client is dropped
        // meanwhile (the server stopping).
        audit::authenticated(&user, Some(peer), account.is_some());
        if account.is_none() {
            crate::metrics::metrics().auth_failures.inc();
        }
        account
    })
    .await?;
    Ok(match account {
        Some(account) => SignIn::Done(account),
        None => {
            info!(%peer, user = name, "wrong user or password");
            tokio::time::sleep(REFUSAL_DELAY).await;
            SignIn::Wrong
        }
    })
}

/// Whether `grant` names the VM `uuid`: "*", its UUID, or a name the VM goes by now. A name
/// that names no VM, or several, names none.
async fn granted(vms: &Vms, grant: &crate::host::access::Grant, uuid: &str) -> bool {
    let crate::host::access::Grant::Only(names) = grant else {
        return true;
    };
    for name in names {
        if vms.uuid_of(name).await.ok().flatten().as_deref() == Some(uuid) {
            return true;
        }
    }
    false
}

/// How often a client's WebSocket is pinged: once the session is set up, it carries nothing for
/// long stretches, and a proxy, a NAT or a firewall on the way drops a TCP connection it has seen
/// idle for a while (nginx's stream proxy after ten minutes, by default). The broker's link has
/// its own keepalive.
const PING_EVERY: Duration = Duration::from_secs(30);
/// A client that has not answered a ping for this long, not even with a pong, is gone.
const SILENCE: Duration = Duration::from_secs(90);

/// A client's signalling: its WebSocket, or a connection the broker relays (`host/broker.rs`),
/// which carries the same messages.
pub enum Socket {
    Ws(Box<Direct>),
    Relayed(crate::host::broker::Relayed),
}

/// A client's own WebSocket, pinged every `PING_EVERY` while the server waits for its messages.
pub struct Direct {
    socket: WebSocket,
    ping: tokio::time::Interval,
    /// When the first ping the client has not answered went: the silence counts from there,
    /// not from a time the server was not listening (setting up the session, starting the VM).
    unanswered: Option<tokio::time::Instant>,
}

/// `sending` a message to a client, within `SEND_TIME`: one that stopped reading, its connection
/// up, would otherwise hold its session for ever.
async fn taken(sending: impl Future<Output = Result<()>>) -> Result<()> {
    match tokio::time::timeout(SEND_TIME, sending).await {
        Ok(sent) => sent,
        Err(_) => anyhow::bail!("the client does not take its messages"),
    }
}

impl Socket {
    pub fn direct(socket: WebSocket) -> Self {
        let now = tokio::time::Instant::now();
        let mut ping = tokio::time::interval_at(now + PING_EVERY, PING_EVERY);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self::Ws(Box::new(Direct {
            socket,
            ping,
            unanswered: None,
        }))
    }

    async fn send_binary(&mut self, bytes: Vec<u8>) -> Result<()> {
        taken(async {
            match self {
                Self::Ws(direct) => Ok(direct.socket.send(WsMessage::Binary(bytes.into())).await?),
                Self::Relayed(relayed) => relayed.send(bytes).await,
            }
        })
        .await
    }

    /// Resolves when the session must end, whatever it waits on: see
    /// [`Relayed::cut`](crate::host::broker::Relayed::cut). Never for a client's own WebSocket,
    /// which is read only when the session reads it.
    pub(crate) fn cut(&self) -> futures_util::future::BoxFuture<'static, anyhow::Error> {
        match self {
            Self::Ws(_) => Box::pin(std::future::pending()),
            Self::Relayed(relayed) => Box::pin(relayed.cut()),
        }
    }

    /// The next binary message; `None` when the client has gone, or has been silent for
    /// `SILENCE`. Cancel-safe: dropped while it pings, the ping goes with the next message.
    async fn receive_binary(&mut self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Ws(direct) => loop {
                tokio::select! {
                    biased;
                    message = direct.socket.recv() => {
                        direct.unanswered = None;
                        match message {
                            None | Some(Ok(WsMessage::Close(_))) => return Ok(None),
                            Some(Ok(WsMessage::Binary(bytes))) => return Ok(Some(bytes.into())),
                            Some(Ok(_)) => continue,
                            Some(Err(e)) => return Err(e.into()),
                        }
                    }
                    _ = direct.ping.tick() => {
                        // Biased: whatever the client sent meanwhile, its pong included, was
                        // read first.
                        if let Some(since) = direct.unanswered {
                            if since.elapsed() >= SILENCE {
                                info!(seconds = since.elapsed().as_secs(), "the client's WebSocket went silent");
                                return Ok(None);
                            }
                        } else {
                            direct.unanswered = Some(tokio::time::Instant::now());
                        }
                        let ping = direct.socket.send(WsMessage::Ping(Default::default()));
                        taken(async { Ok(ping.await?) }).await?;
                    }
                }
            },
            Self::Relayed(relayed) => relayed.receive().await,
        }
    }

    async fn close(&mut self, code: u16) {
        match self {
            Self::Ws(direct) => {
                let frame = axum::extract::ws::CloseFrame {
                    code,
                    reason: "".into(),
                };
                let close = direct.socket.send(WsMessage::Close(Some(frame)));
                let _ = tokio::time::timeout(CLOSE_TIME, close).await;
            }
            Self::Relayed(relayed) => relayed.close(code).await,
        }
    }
}

/// Close the WebSocket cleanly, with the status `code` (RFC 6455 7.4.1): 1000 for an end the
/// session meant (the client leaves, the VM stops, a refusal its Error explains), 1001 when
/// the server goes away, 1011 when it failed. Whether the close frame went or not, the
/// session is over.
pub(crate) async fn close(socket: &mut Socket, code: u16) {
    socket.close(code).await;
}

/// Refuse the client, saying why (an Error), then close: the end is a normal one (1000), the
/// refusal its reason.
pub(crate) async fn refuse(socket: &mut Socket, message: &str) {
    let message = message.to_owned();
    let _ = send(socket, server_message::Message::Error(Error { message })).await;
    close(socket, axum::extract::ws::close_code::NORMAL).await;
}

/// Tells the broker, when one relays the session, the way its media go; the client's own
/// WebSocket has no use for it.
pub(crate) async fn report_path(socket: &mut Socket, path: Path) -> Result<()> {
    use qdw_protocol::broker::v1::path::Kind;
    let Socket::Relayed(relayed) = socket else {
        return Ok(());
    };
    let kind = match path.kind {
        CandidateKind::Host => Kind::Host,
        CandidateKind::ServerReflexive => Kind::ServerReflexive,
        CandidateKind::PeerReflexive => Kind::PeerReflexive,
        CandidateKind::Relayed => Kind::Relayed,
    };
    taken(relayed.path(qdw_protocol::broker::v1::Path {
        kind: kind.into(),
        remote_address: path.remote.to_string(),
    }))
    .await
}

/// One message to the client, as a binary WebSocket message.
pub(crate) async fn send(socket: &mut Socket, message: server_message::Message) -> Result<()> {
    let bytes = ServerMessage {
        message: Some(message),
    }
    .encode_to_vec();
    socket.send_binary(bytes).await
}

/// The next message from the client; `None` when it has gone.
pub(crate) async fn receive(socket: &mut Socket) -> Result<Option<client_message::Message>> {
    loop {
        let Some(bytes) = socket.receive_binary().await? else {
            return Ok(None);
        };
        let message = ClientMessage::decode(bytes.as_slice())?.message;
        // An empty message is one of a newer client that this server does not know.
        if message.is_some() {
            return Ok(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as ClientMessage;

    /// A user whose access the broker withdrew is gone at once, as one who left; a lost
    /// connection may come back.
    #[test]
    fn guest_told_at_once_when_revoked() {
        assert_eq!(tell_after(Departure::Revoked), Some(Duration::ZERO));
        assert_eq!(tell_after(Departure::Left), Some(Duration::ZERO));
        assert_eq!(tell_after(Departure::SignedOut), Some(Duration::ZERO));
        assert_eq!(tell_after(Departure::Lost), Some(TELL_AFTER_LOST));
    }

    /// A server whose one WebSocket waits for a message with `receive_binary`: what it got
    /// comes back on the channel.
    async fn serve() -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<Option<Vec<u8>>>,
    ) {
        let (got, received) = tokio::sync::mpsc::unbounded_channel();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move |upgrade: axum::extract::WebSocketUpgrade| {
                let got = got.clone();
                async move {
                    upgrade.on_upgrade(move |socket| async move {
                        let mut socket = Socket::direct(socket);
                        let _ = got.send(socket.receive_binary().await.ok().flatten());
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (url, received)
    }

    /// A sign-in dropped during its password check, a request cancelled, keeps its turn until
    /// the check ends: no more checks than the limit ever run at once.
    #[tokio::test]
    async fn a_dropped_sign_in_keeps_its_turn_to_the_end() {
        let account = crate::host::access::Account::new(
            "alice".into(),
            crate::host::access::hash("correct horse battery staple, twice").unwrap(),
            crate::host::access::Grant::All,
        )
        .unwrap();
        let accounts = crate::host::access::Accounts::new(vec![account]).unwrap();
        let checks = std::sync::Arc::new(Checks::default());
        let signing_in = {
            let checks = checks.clone();
            tokio::spawn(async move {
                let peer = std::net::Ipv4Addr::LOCALHOST.into();
                sign_in(&accounts, &checks, "alice", "not it", peer).await
            })
        };
        while checks.running() == 0 {
            tokio::task::yield_now().await;
        }
        signing_in.abort();
        let _ = signing_in.await;
        assert_eq!(checks.running(), 1, "the check still runs");
        let ended = async {
            while checks.running() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let ended = tokio::time::timeout(Duration::from_secs(30), ended).await;
        assert!(ended.is_ok(), "the turn comes back when the check ends");
    }

    /// An idle client is pinged; answering (its library does, as browsers), it stays.
    #[tokio::test(start_paused = true)]
    async fn an_idle_client_is_pinged_and_stays() {
        let (url, mut received) = serve().await;
        let (mut client, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        for _ in 0..4 {
            // Reading answers the ping.
            match client.next().await {
                Some(Ok(ClientMessage::Ping(_))) => {}
                other => panic!("not a ping: {other:?}"),
            }
        }
        assert!(received.try_recv().is_err(), "the client was let go");
        client
            .send(ClientMessage::Binary(vec![7].into()))
            .await
            .unwrap();
        assert_eq!(received.recv().await.unwrap(), Some(vec![7]));
    }

    /// A session longer to set up than `SILENCE` keeps its client: the silence counts from the
    /// first ping.
    #[tokio::test(start_paused = true)]
    async fn a_slow_setup_keeps_the_client() {
        let (got, mut received) = tokio::sync::mpsc::unbounded_channel();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move |upgrade: axum::extract::WebSocketUpgrade| {
                let got = got.clone();
                async move {
                    upgrade.on_upgrade(move |socket| async move {
                        let mut socket = Socket::direct(socket);
                        tokio::time::sleep(SILENCE * 3).await;
                        let _ = got.send(socket.receive_binary().await.ok().flatten());
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let (mut client, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        match client.next().await {
            Some(Ok(ClientMessage::Ping(_))) => {}
            other => panic!("not a ping: {other:?}"),
        }
        client
            .send(ClientMessage::Binary(vec![7].into()))
            .await
            .unwrap();
        assert_eq!(received.recv().await.unwrap(), Some(vec![7]));
    }

    /// A client that stops reading, its connection still up, fails the send within `SEND_TIME`
    /// once the connection's buffers are full: it does not hold its session.
    #[tokio::test(start_paused = true)]
    async fn a_client_that_does_not_read_is_let_go() {
        let (done, mut ended) = tokio::sync::mpsc::unbounded_channel();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move |upgrade: axum::extract::WebSocketUpgrade| {
                let done = done.clone();
                async move {
                    upgrade.on_upgrade(move |socket| async move {
                        let mut socket = Socket::direct(socket);
                        // More than any buffer of a local connection.
                        for _ in 0..1024 {
                            if socket.send_binary(vec![0; 1024 * 1024]).await.is_err() {
                                socket.close(1000).await;
                                let _ = done.send(true);
                                return;
                            }
                        }
                        let _ = done.send(false);
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let (_client, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        assert_eq!(ended.recv().await, Some(true));
    }

    /// A client that answers nothing is gone after `SILENCE`.
    #[tokio::test(start_paused = true)]
    async fn a_silent_client_is_let_go() {
        let (url, mut received) = serve().await;
        let (_client, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let start = tokio::time::Instant::now();
        assert_eq!(received.recv().await.unwrap(), None);
        assert!(
            start.elapsed() >= SILENCE,
            "let go after {:?}",
            start.elapsed()
        );
    }

    /// The guest is told a user whose connection was lost left after a while only, or once the
    /// server stops.
    #[tokio::test(start_paused = true)]
    async fn a_lost_user_is_waited_for() {
        let (stop, stopping) = watch::channel(false);
        let start = tokio::time::Instant::now();
        wait_to_tell(Duration::ZERO, stopping.clone()).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        wait_to_tell(TELL_AFTER_LOST, stopping.clone()).await;
        assert!(start.elapsed() >= TELL_AFTER_LOST);
        let start = tokio::time::Instant::now();
        stop.send(true).unwrap();
        wait_to_tell(TELL_AFTER_LOST, stopping).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    const DESK: &str = "11111111-2222-3333-4444-aaaaaaaaaaaa";
    const LAB: &str = "11111111-2222-3333-4444-bbbbbbbbbbbb";
    const TWIN: &str = "11111111-2222-3333-4444-cccccccccccc";
    const OTHER_TWIN: &str = "11111111-2222-3333-4444-dddddddddddd";
    const UNKNOWN: &str = "11111111-2222-3333-4444-eeeeeeeeeeee";

    const NO_VM: &str = "no such VM on this host";
    const NO_WATCHING: &str = "watching this VM's session is not allowed";
    /// Why the test's VMs do not start: a client told so passed every check.
    const NO_START: &str = "this VM never starts";

    /// VMs that are off, two of them of one name, and those asked to start: none does.
    struct Off(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl qdw_adapter::Adapter for Off {
        fn name(&self) -> &str {
            "off"
        }

        async fn list(&self) -> Result<Vec<qdw_adapter::Vm>, qdw_adapter::Error> {
            let vms = [
                (DESK, "desk"),
                (LAB, "lab"),
                (TWIN, "twin"),
                (OTHER_TWIN, "twin"),
            ];
            Ok(vms
                .map(|(uuid, name)| qdw_adapter::Vm {
                    uuid: uuid.into(),
                    names: vec![name.into()],
                    label: None,
                    state: qdw_adapter::State::Off,
                    actions: vec![qdw_adapter::Action::Start],
                    display: None,
                })
                .into())
        }

        async fn start(&self, uuid: &str) -> Result<(), qdw_adapter::Error> {
            self.0.lock().unwrap().push(uuid.into());
            Err(qdw_adapter::Error::Failed(NO_START.into()))
        }
    }

    /// A host with the VMs of `Off`.
    struct Host {
        vms: std::sync::Arc<Vms>,
        started: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        dir: std::path::PathBuf,
    }

    impl Drop for Host {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Host {
        /// In a directory of its own, for the test `name`.
        async fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("qdw-open-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("adapters.socket");
            let providers = crate::vms::providers::Providers::default();
            let listener = crate::vms::adapters::listen(&path).unwrap();
            tokio::spawn(providers.adapters.clone().accept(listener));
            let started = std::sync::Arc::default();
            let adapter = Off(std::sync::Arc::clone(&started));
            tokio::spawn(async move { qdw_adapter::run_at(adapter, &path).await });
            let config = crate::config::parse(Vec::new()).unwrap();
            let vms = Vms::new(providers, config.vm);
            let listed = async {
                while vms.inventory().await.len() < 4 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), listed)
                .await
                .expect("the VMs are not listed");
            Self { vms, started, dir }
        }

        /// What a client that asks for `id` is told, and the VMs started for it.
        async fn told(&self, admission: Admission<'_>, id: &str, watch: bool) -> (String, usize) {
            use qdw_protocol::broker::v1::{RelayMessage, relay_message::Message as Relay};
            self.started.lock().unwrap().clear();
            let hello = client_message::Message::Hello(qdw_protocol::v1::Hello {
                codecs: vec![self.vms.config().settings.codec.mime_type().into()],
                shadow: watch,
                ..Default::default()
            });
            let hello = super::ClientMessage {
                message: Some(hello),
            };
            let (to_client, mut from_server) = tokio::sync::mpsc::channel(8);
            let (to_server, from_client) = tokio::sync::mpsc::channel(8);
            let hello = Relay::Data(hello.encode_to_vec());
            let hello = RelayMessage {
                message: Some(hello),
            };
            to_server.send(Ok(hello)).await.unwrap();
            let from_client = tokio_stream::wrappers::ReceiverStream::new(from_client);
            let socket = Socket::Relayed(crate::host::broker::Relayed::new(to_client, from_client));
            let client = async {
                let mut told = None;
                while let Some(message) = from_server.recv().await {
                    match message.message {
                        Some(Relay::Data(bytes)) => {
                            let message = ServerMessage::decode(bytes.as_slice()).unwrap();
                            let Some(server_message::Message::Error(e)) = message.message else {
                                panic!("not an error: {message:?}");
                            };
                            assert!(told.replace(e.message).is_none(), "told twice");
                        }
                        Some(Relay::Close(close)) => assert_eq!(close.code, 1000),
                        other => panic!("unexpected: {other:?}"),
                    }
                }
                drop(to_server);
                told.expect("told nothing")
            };
            let opened = open(socket, &self.vms, admission, id, self.vms.stopping());
            let both = async { tokio::join!(opened, client) };
            let (opened, told) = tokio::time::timeout(Duration::from_secs(20), both)
                .await
                .expect("neither refused nor started");
            opened.unwrap();
            (told, self.started.lock().unwrap().len())
        }
    }

    /// The account "alice", with `vms`, and a portal session of hers.
    struct Alice {
        auth: Auth,
        checks: std::sync::Arc<Checks>,
        sessions: crate::session::portal::Sessions,
        cookie: String,
    }

    impl Alice {
        fn new(vms: &[&str], shadow: bool) -> Self {
            use crate::host::access::{Account, Accounts, Grant, hash};
            let grant = Grant::new(vms.iter().map(|vm| vm.to_string()).collect()).unwrap();
            let hash = hash("correct horse battery staple, twice").unwrap();
            let mut account = Account::new("alice".into(), hash, grant).unwrap();
            account.shadow = shadow;
            let sessions = crate::session::portal::Sessions::default();
            let hour = Duration::from_secs(3600);
            let cookie = sessions
                .open("alice", hour, std::time::Instant::now(), None)
                .unwrap();
            Self {
                auth: Auth::Password(Accounts::new(vec![account]).unwrap()),
                checks: Default::default(),
                sessions,
                cookie,
            }
        }

        fn with(&self, cookie: Option<&str>) -> Admission<'_> {
            Admission::Local {
                auth: &self.auth,
                checks: &self.checks,
                peer: std::net::Ipv4Addr::LOCALHOST.into(),
                session: cookie.map(|cookie| (&self.sessions, cookie.to_owned())),
            }
        }

        fn signed_in(&self) -> Admission<'_> {
            self.with(Some(&self.cookie))
        }
    }

    fn from_broker(shadow: bool, may_shadow: bool) -> Admission<'static> {
        Admission::Broker {
            account: "https://idp|alice".into(),
            shadow,
            rights: Rights {
                may_shadow,
                ..Default::default()
            },
        }
    }

    /// An account opens the VMs it is granted. Any other is one it does not hear of: the same
    /// answer as for a VM the host does not have, and the VM is not started.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_the_vms_granted_open() {
        let host = Host::new("granted").await;
        let refused = (NO_VM.to_owned(), 0);
        // By UUID, in any case, or by name, however the client names the VM.
        for granted in [DESK, &DESK.to_ascii_uppercase(), "desk"] {
            let alice = Alice::new(&[granted], false);
            for id in [DESK, "desk"] {
                let (told, started) = host.told(alice.signed_in(), id, false).await;
                assert!(told.contains(NO_START), "{granted}, {id}: {told}");
                assert_eq!(started, 1);
            }
            for id in [LAB, "lab", UNKNOWN, "unknown", "twin"] {
                let told = host.told(alice.signed_in(), id, false).await;
                assert_eq!(told, refused, "{granted}, {id}");
            }
        }
        // A name of two VMs grants neither.
        let alice = Alice::new(&["twin"], false);
        for id in [TWIN, OTHER_TWIN, "twin"] {
            assert_eq!(host.told(alice.signed_in(), id, false).await, refused);
        }
        // One who may open them all is told why the name does not do.
        let alice = Alice::new(&["*"], false);
        let (told, started) = host.told(alice.signed_in(), "twin", false).await;
        assert!(told.contains("several VMs"), "{told}");
        assert_eq!(started, 0);
        let (told, _) = host.told(alice.signed_in(), LAB, false).await;
        assert!(told.contains(NO_START), "{told}");
    }

    /// A server with accounts opens nothing without one, whatever the VM.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_vm_without_an_account() {
        let host = Host::new("account").await;
        let alice = Alice::new(&["*"], true);
        let refused = (ACCOUNT_REQUIRED.to_owned(), 0);
        for id in [DESK, UNKNOWN] {
            assert_eq!(host.told(alice.with(None), id, false).await, refused);
            let made_up = alice.with(Some("made up"));
            assert_eq!(host.told(made_up, id, false).await, refused);
        }
        alice.sessions.close(&alice.cookie);
        assert_eq!(host.told(alice.signed_in(), DESK, false).await, refused);
    }

    /// Watching takes the right to, whether the client or the broker asks for it: without it,
    /// the VM is not started.
    #[tokio::test(flavor = "multi_thread")]
    async fn watching_takes_the_right_to() {
        let host = Host::new("watching").await;
        let refused = (NO_WATCHING.to_owned(), 0);
        let alice = Alice::new(&["*"], false);
        assert_eq!(host.told(alice.signed_in(), DESK, true).await, refused);
        for (asked, view_only) in [(true, false), (false, true), (true, true)] {
            let told = host.told(from_broker(view_only, false), DESK, asked).await;
            assert_eq!(told, refused);
            let (told, _) = host.told(from_broker(view_only, true), DESK, asked).await;
            assert!(told.contains(NO_START), "{told}");
        }
        let nobody = Admission::Local {
            auth: &Auth::None,
            checks: &alice.checks,
            peer: std::net::Ipv4Addr::LOCALHOST.into(),
            session: None,
        };
        assert_eq!(host.told(nobody, DESK, true).await, refused);
        let alice = Alice::new(&["*"], true);
        let (told, _) = host.told(alice.signed_in(), DESK, true).await;
        assert!(told.contains(NO_START), "{told}");
    }
}
