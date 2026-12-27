// SPDX-License-Identifier: MPL-2.0

//! The portal of a server reached directly, as qdw-web's contract has it (its README, from
//! 0.2.0): the sign-in with the server's accounts, a session in a cookie, and the desktops the
//! signed-in user may open, kept live over a WebSocket. A broker serves the same pages with its
//! own sign-in.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use super::http::{AppState, from_this_page, same_origin};
use super::signalling::SignIn;
use crate::config::Auth;
use crate::host::access::{Account, Grant};
use crate::vms::Vms;
use crate::vms::providers::Listed;
use qdw_protocol::broker::v1::VmState;

/// The session's cookie: `__Host-` keeps it to this origin, over HTTPS, for every path.
const COOKIE: &str = "__Host-qdw-session";
/// The most sessions kept at once: past this, the one that ends first goes.
const MAX_SESSIONS: usize = 10_000;
/// How often the desktops are listed while a portal follows them: as the broker hears of them.
const LIST_EVERY: Duration = Duration::from_secs(5);
/// How often a portal's WebSocket is pinged, and its session checked: a proxy on the way
/// drops a connection it has seen idle for a while.
const PING_EVERY: Duration = Duration::from_secs(30);

/// The largest message a portal's WebSocket takes: the page sends none.
const MAX_MESSAGE: usize = 4096;

/// A user signed in on the portal, until `expires`.
#[derive(Debug, Clone)]
pub struct SignedIn {
    pub user: String,
    pub expires: Instant,
    /// Turns true when the user signs out: the consoles opened with this session end. Not when
    /// the session only leaves the table, for another's place.
    pub signed_out: watch::Receiver<bool>,
}

/// The sessions by the key of their cookie, each with what tells its consoles it is signed out.
type Table = HashMap<[u8; 32], (SignedIn, watch::Sender<bool>)>;

/// The signed-in sessions, by the SHA-256 of their cookie: the cookie itself is kept nowhere
/// on the server. In memory: a restart signs everyone out.
#[derive(Default)]
pub struct Sessions {
    sessions: Mutex<Table>,
}

impl Sessions {
    /// A new session for `user`, for `lifetime`: its cookie's value, 256 random bits. It takes
    /// the place of the one of the cookie `last`, which the browser replaces: signing out ends
    /// the consoles of both. Those of another user, whom nobody could sign out any more, end now.
    pub(super) fn open(
        &self,
        user: &str,
        lifetime: Duration,
        now: Instant,
        last: Option<&str>,
    ) -> anyhow::Result<String> {
        let mut bytes = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
            .map_err(|_| anyhow::anyhow!("no random bytes"))?;
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let mut sessions = self.lock();
        sessions.retain(|_, (session, _)| session.expires > now);
        if sessions.len() >= MAX_SESSIONS
            && let Some(first) = sessions
                .iter()
                .min_by_key(|(_, (session, _))| session.expires)
                .map(|(key, _)| *key)
        {
            sessions.remove(&first);
        }
        let last = last.and_then(|last| sessions.remove(&key(last)));
        let sign_out = match last {
            Some((last, sign_out)) if last.user == user => sign_out,
            last => {
                if let Some((_, sign_out)) = last {
                    sign_out.send_replace(true);
                }
                watch::Sender::new(false)
            }
        };
        let session = SignedIn {
            user: user.to_owned(),
            expires: now + lifetime,
            signed_out: sign_out.subscribe(),
        };
        sessions.insert(key(&token), (session, sign_out));
        Ok(token)
    }

    /// The session of the cookie `token`, while it lasts.
    fn get(&self, token: &str, now: Instant) -> Option<SignedIn> {
        let mut sessions = self.lock();
        let key = key(token);
        match sessions.get(&key) {
            Some((session, _)) if session.expires > now => Some(session.clone()),
            Some(_) => {
                sessions.remove(&key);
                None
            }
            None => None,
        }
    }

    /// The session of the cookie `token`, while it lasts.
    pub(crate) fn current(&self, token: &str) -> Option<SignedIn> {
        self.get(token, Instant::now())
    }

    /// The user signs out of the session of the cookie `token`: its consoles end.
    pub(super) fn close(&self, token: &str) {
        if let Some((_, sign_out)) = self.lock().remove(&key(token)) {
            sign_out.send_replace(true);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Table> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn key(token: &str) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, token.as_bytes());
    digest.as_ref().try_into().expect("32 bytes")
}

/// The session cookie's value in the request's `Cookie` headers.
pub(super) fn token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE)?.strip_prefix('='))
        .filter(|token| !token.is_empty())
}

fn set_cookie(token: &str, lifetime: Duration) -> HeaderValue {
    HeaderValue::try_from(format!(
        "{COOKIE}={token}; Max-Age={}; Path=/; Secure; HttpOnly; SameSite=Strict",
        lifetime.as_secs()
    ))
    .expect("a token in base64")
}

const CLEAR_COOKIE: &str =
    "__Host-qdw-session=; Max-Age=0; Path=/; Secure; HttpOnly; SameSite=Strict";

/// Who the request comes from, for the portal.
enum Who {
    /// Anyone: the server has no accounts (a test on a trusted network).
    Anyone,
    /// A user signed in on the portal, and its account as the configuration gives it.
    Account(Account),
}

impl Who {
    fn grant(&self) -> Grant {
        match self {
            Self::Anyone => Grant::All,
            Self::Account(account) => account.grant.clone(),
        }
    }
}

impl AppState {
    /// The portal session of the request's cookie, while it lasts and its account exists.
    pub(super) fn signed_in(&self, headers: &HeaderMap) -> Option<SignedIn> {
        let Auth::Password(accounts) = &self.auth else {
            return None;
        };
        let session = self.sessions.get(token(headers)?, Instant::now())?;
        accounts.account(&session.user).map(|_| session)
    }

    fn who(&self, headers: &HeaderMap) -> Option<Who> {
        match &self.auth {
            Auth::None => Some(Who::Anyone),
            Auth::Password(accounts) => {
                let session = self.signed_in(headers)?;
                accounts.account(&session.user).cloned().map(Who::Account)
            }
        }
    }
}

/// What the API's answers carry: never kept by a cache, never read as another type.
fn api_headers() -> [(header::HeaderName, &'static str); 2] {
    [
        (header::CACHE_CONTROL, "no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ]
}

/// `GET /auth/session`: the signed-in user's name.
pub(super) async fn session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    #[derive(Serialize)]
    struct Session {
        name: String,
    }
    let name = match state.who(&headers) {
        None => return (StatusCode::UNAUTHORIZED, api_headers()).into_response(),
        Some(Who::Anyone) => String::new(),
        Some(Who::Account(account)) => account.user,
    };
    (api_headers(), Json(Session { name })).into_response()
}

/// `GET /auth/login`: the sign-in page.
pub(super) async fn login_page() -> Redirect {
    Redirect::to("/portal/login.html")
}

#[derive(Deserialize)]
pub(super) struct Credentials {
    user: String,
    password: String,
}

/// `POST /auth/login`: a user and its password, from the sign-in page; the session's cookie
/// when they are right.
pub(super) async fn login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(credentials): Json<Credentials>,
) -> Response {
    if !from_this_page(&headers) {
        warn!(%peer, origin = ?headers.get(header::ORIGIN), "sign-in from another site refused");
        return (StatusCode::FORBIDDEN, api_headers()).into_response();
    }
    let Auth::Password(accounts) = &state.auth else {
        // No accounts: everyone is in already.
        return (StatusCode::NO_CONTENT, api_headers()).into_response();
    };
    let wrong = || (StatusCode::UNAUTHORIZED, api_headers()).into_response();
    let Credentials { user, password } = credentials;
    // Any user and password the configuration takes: the request's size bounds them.
    if user.is_empty() {
        return wrong();
    }
    let account = match super::signalling::sign_in(
        accounts,
        &state.checks,
        &user,
        &password,
        peer.ip(),
    )
    .await
    {
        Ok(SignIn::Done(account)) => account,
        Ok(SignIn::Wrong) => return wrong(),
        Ok(SignIn::Busy) => {
            return (StatusCode::SERVICE_UNAVAILABLE, api_headers()).into_response();
        }
        Err(e) => {
            warn!(%peer, user, error = %format!("{e:#}"), "portal: sign-in failed");
            return (StatusCode::SERVICE_UNAVAILABLE, api_headers()).into_response();
        }
    };
    let lifetime = accounts.session_lifetime;
    match state
        .sessions
        .open(&account.user, lifetime, Instant::now(), token(&headers))
    {
        Ok(token) => {
            info!(%peer, user = account.user, "portal: signed in");
            let mut response = (StatusCode::NO_CONTENT, api_headers()).into_response();
            response
                .headers_mut()
                .insert(header::SET_COOKIE, set_cookie(&token, lifetime));
            response
        }
        Err(e) => {
            warn!(error = %format!("{e:#}"), "portal: no session");
            (StatusCode::SERVICE_UNAVAILABLE, api_headers()).into_response()
        }
    }
}

/// `POST /auth/logout`: the session ends, and its cookie goes.
pub(super) async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !from_this_page(&headers) {
        return (StatusCode::FORBIDDEN, api_headers()).into_response();
    }
    if let Some(token) = token(&headers) {
        state.sessions.close(token);
    }
    let mut response = (StatusCode::NO_CONTENT, api_headers()).into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, HeaderValue::from_static(CLEAR_COOKIE));
    response
}

/// A desktop, as the portal shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Desktop {
    id: String,
    name: String,
    /// It can be opened now: it runs, or the server starts it when asked.
    ready: bool,
    power: &'static str,
    /// The link that opens it in the native client (`qdwc://connect?server=…&vm=…`).
    #[serde(skip_serializing_if = "Option::is_none")]
    native_url: Option<String>,
}

/// The server's origin as the request names it, `https://host[:port]`: what the native
/// client's links give it to connect to. The request's own `Host` (or HTTP/2 authority), told
/// back to it alone; none if it is not a plain host and port.
fn origin(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let authority = host.parse::<axum::http::uri::Authority>().ok()?;
    if authority.as_str().contains('@') {
        return None;
    }
    Some(format!(
        "https://{}",
        authority.as_str().to_ascii_lowercase()
    ))
}

/// The native client's link to the VM `uuid` on the server at `origin` (RFC 3986: every byte
/// but the unreserved ones percent-encoded in the query's values).
fn native_url(origin: &str, uuid: &str) -> String {
    let encode = |value: &str| {
        value
            .bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    format!(
        "qdwc://connect?server={}&vm={}",
        encode(origin),
        encode(uuid)
    )
}

/// The desktops of `inventory` that `grant` names, as `granted` decides for a client: "*", the
/// VM's UUID, or a name that one VM alone goes by.
fn desktops(inventory: &[Listed], grant: &Grant, origin: Option<&str>) -> Vec<Desktop> {
    let named = |vm: &Listed| match grant {
        Grant::All => true,
        Grant::Only(names) => names.iter().any(|name| match crate::vms::normalize(name) {
            Some(uuid) => uuid == vm.uuid,
            None => {
                vm.names.contains(name)
                    && inventory
                        .iter()
                        .filter(|other| other.names.contains(name))
                        .count()
                        == 1
            }
        }),
    };
    inventory
        .iter()
        .filter(|vm| named(vm))
        .map(|vm| Desktop {
            id: vm.uuid.clone(),
            name: vm
                .label
                .as_ref()
                .or(vm.names.first())
                .unwrap_or(&vm.uuid)
                .clone(),
            ready: vm.running || vm.startable,
            power: match vm.state {
                VmState::Running => "running",
                VmState::Off => "stopped",
                VmState::Paused => "paused",
                VmState::Starting => "starting",
                VmState::Stopping => "stopping",
                VmState::Unspecified if vm.running => "running",
                VmState::Unspecified => "stopped",
            },
            native_url: origin.map(|origin| native_url(origin, &vm.uuid)),
        })
        .collect()
}

/// `GET /api/portal/vms`: the desktops the user may open.
pub(super) async fn vms(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(who) = state.who(&headers) else {
        return (StatusCode::UNAUTHORIZED, api_headers()).into_response();
    };
    let listed = desktops(
        &state.vms.inventory().await,
        &who.grant(),
        origin(&headers).as_deref(),
    );
    (api_headers(), Json(listed)).into_response()
}

/// `GET /api/portal/vms/events`: the desktops again, whole, each time they change, while the
/// session lasts.
pub(super) async fn events(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if !same_origin(&headers) {
        return (StatusCode::FORBIDDEN, api_headers()).into_response();
    }
    let Some(who) = state.who(&headers) else {
        return (StatusCode::UNAUTHORIZED, api_headers()).into_response();
    };
    let token = token(&headers).map(str::to_owned);
    let origin = origin(&headers);
    super::http::bounded(ws, MAX_MESSAGE)
        .on_upgrade(move |socket| async move {
            follow(socket, state, who.grant(), origin, token).await;
        })
        .into_response()
}

async fn follow(
    mut socket: WebSocket,
    state: AppState,
    grant: Grant,
    origin: Option<String>,
    token: Option<String>,
) {
    let origin = origin.as_deref();
    // The session still there, not signed out nor expired: checked before anything is sent.
    // Without accounts there is none, and a cookie left from before is no matter.
    let lasts = |token: &Option<String>| match (&state.auth, token) {
        (Auth::None, _) => true,
        (Auth::Password(_), Some(token)) => state.sessions.current(token).is_some(),
        (Auth::Password(_), None) => false,
    };
    // The first desktops and their changes from the same listing, the one all the portals
    // share: a change the listing missed is missed by all, and seen by all at the next one.
    let mut changes = state.catalog.subscribe();
    let mut stopping = state.vms.stopping();
    let mut shown = {
        let listed = tokio::select! {
            listed = changes.wait_for(Option::is_some) => match listed {
                Ok(listed) => listed.clone().unwrap_or_default(),
                Err(_) => return,
            },
            _ = stopping.changed() => return,
        };
        desktops(&listed, &grant, origin)
    };
    if !lasts(&token) || send(&mut socket, &shown).await.is_err() {
        return;
    }
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    loop {
        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    break;
                }
                let now = desktops(changes.borrow_and_update().as_deref().unwrap_or_default(), &grant, origin);
                if now != shown {
                    if !lasts(&token) {
                        debug!("portal: session over, its updates end");
                        break;
                    }
                    shown = now;
                    if send(&mut socket, &shown).await.is_err() {
                        break;
                    }
                }
            }
            _ = ping.tick() => {
                if !lasts(&token) {
                    debug!("portal: session over, its updates end");
                    break;
                }
                if socket.send(WsMessage::Ping(Default::default())).await.is_err() {
                    break;
                }
            }
            received = socket.recv() => match received {
                None | Some(Err(_)) | Some(Ok(WsMessage::Close(_))) => return,
                Some(Ok(_)) => {}
            },
            _ = stopping.changed() => break,
        }
    }
    let _ = socket.send(WsMessage::Close(None)).await;
}

async fn send(socket: &mut WebSocket, desktops: &[Desktop]) -> Result<(), axum::Error> {
    let text = serde_json::to_string(desktops).expect("JSON of desktops");
    socket.send(WsMessage::Text(text.into())).await
}

/// The host's VMs, listed every `LIST_EVERY` while a portal follows them: one listing for all
/// the portals open, none when there is none.
pub struct Catalog {
    vms: Arc<Vms>,
    /// The last listing; `None` before the first since the listing started.
    listed: watch::Sender<Option<Vec<Listed>>>,
    listing: AtomicBool,
}

impl Catalog {
    pub fn new(vms: Arc<Vms>) -> Arc<Self> {
        Arc::new(Self {
            vms,
            listed: watch::Sender::new(None),
            listing: AtomicBool::new(false),
        })
    }

    fn subscribe(self: &Arc<Self>) -> watch::Receiver<Option<Vec<Listed>>> {
        let receiver = self.listed.subscribe();
        self.start();
        receiver
    }

    fn start(self: &Arc<Self>) {
        if self.listing.swap(true, Ordering::AcqRel) {
            return;
        }
        // A listing kept from before, when no portal followed, may be old: none until the next.
        self.listed.send_replace(None);
        let catalog = self.clone();
        tokio::spawn(async move {
            loop {
                let now = catalog.vms.inventory().await;
                catalog.listed.send_if_modified(|listed| {
                    let changed = listed.as_ref() != Some(&now);
                    *listed = Some(now);
                    changed
                });
                tokio::time::sleep(LIST_EVERY).await;
                if catalog.listed.receiver_count() == 0 {
                    catalog.listing.store(false, Ordering::Release);
                    // A portal that came meanwhile, after the count: it lists again.
                    if catalog.listed.receiver_count() == 0
                        || catalog.listing.swap(true, Ordering::AcqRel)
                    {
                        return;
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vm(uuid: &str, names: &[&str], running: bool, state: VmState) -> Listed {
        Listed {
            uuid: uuid.into(),
            names: names.iter().map(|n| n.to_string()).collect(),
            label: None,
            running,
            startable: false,
            state,
        }
    }

    const A: &str = "00000000-0000-0000-0000-00000000000a";
    const B: &str = "00000000-0000-0000-0000-00000000000b";
    const C: &str = "00000000-0000-0000-0000-00000000000c";

    #[test]
    fn the_desktops_a_grant_names() {
        let inventory = [
            vm(A, &["win11"], true, VmState::Running),
            vm(B, &["twin", "lab"], false, VmState::Off),
            vm(C, &["twin"], false, VmState::Unspecified),
        ];
        let ids = |grant: Grant| -> Vec<String> {
            desktops(&inventory, &grant, None)
                .into_iter()
                .map(|d| d.id)
                .collect()
        };
        assert_eq!(ids(Grant::All), [A, B, C]);
        // By UUID, in any case; by a name one VM alone goes by; a name two share names none.
        assert_eq!(ids(Grant::Only(vec![A.to_uppercase()])), [A]);
        assert_eq!(ids(Grant::Only(vec!["lab".into()])), [B]);
        assert!(ids(Grant::Only(vec!["twin".into()])).is_empty());
        assert!(ids(Grant::Only(vec!["gone".into()])).is_empty());
    }

    #[test]
    fn a_desktop_as_the_portal_shows_it() {
        let inventory = [
            vm(A, &["win11", "other"], true, VmState::Running),
            vm(B, &[], false, VmState::Unspecified),
            Listed {
                startable: true,
                label: Some("Off desk".into()),
                ..vm(C, &["off"], false, VmState::Off)
            },
        ];
        let shown = desktops(&inventory, &Grant::All, None);
        assert_eq!(
            serde_json::to_value(&shown).unwrap(),
            serde_json::json!([
                {"id": A, "name": "win11", "ready": true, "power": "running"},
                {"id": B, "name": B, "ready": false, "power": "stopped"},
                {"id": C, "name": "Off desk", "ready": true, "power": "stopped"},
            ])
        );
    }

    #[test]
    fn the_native_clients_link() {
        let inventory = [vm(A, &["win11"], true, VmState::Running)];
        let shown = desktops(
            &inventory,
            &Grant::All,
            Some("https://vdi.example.com:8090"),
        );
        assert_eq!(
            serde_json::to_value(&shown).unwrap()[0]["native_url"],
            format!("qdwc://connect?server=https%3A%2F%2Fvdi.example.com%3A8090&vm={A}")
        );
        let origin_of = |host: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, HeaderValue::from_static(host));
            origin(&headers)
        };
        assert_eq!(
            origin_of("VDI.example.com:8090").as_deref(),
            Some("https://vdi.example.com:8090")
        );
        assert_eq!(
            origin_of("[2001:db8::1]:8090").as_deref(),
            Some("https://[2001:db8::1]:8090")
        );
        assert_eq!(origin_of("user@vdi.example.com"), None);
        assert_eq!(origin_of("vdi.example.com/path"), None);
        assert_eq!(origin(&HeaderMap::new()), None);
    }

    #[test]
    fn a_session_lasts_its_lifetime_and_ends_when_closed() {
        let sessions = Sessions::default();
        let now = Instant::now();
        let hour = Duration::from_secs(3600);
        let token = sessions.open("alice", hour, now, None).unwrap();
        assert_eq!(token.len(), 43, "256 bits in base64");
        assert_eq!(sessions.get(&token, now).unwrap().user, "alice");
        assert!(sessions.get("another", now).is_none());
        assert!(sessions.get(&token, now + hour).is_none(), "expired");
        assert!(sessions.get(&token, now).is_none(), "and forgotten");
        let token = sessions.open("alice", hour, now, None).unwrap();
        let other = sessions.open("alice", hour, now, None).unwrap();
        let console = sessions.get(&token, now).unwrap();
        let others = sessions.get(&other, now).unwrap();
        sessions.close(&token);
        assert!(sessions.get(&token, now).is_none());
        assert!(*console.signed_out.borrow(), "its consoles end");
        assert!(!*others.signed_out.borrow(), "not another session's");
        // Signing in again in the same browser: one session, whose end is that of both's
        // consoles. Another user's sign-in ends them.
        let again = sessions.open("alice", hour, now, Some(&other)).unwrap();
        assert!(sessions.get(&other, now).is_none());
        assert!(!*others.signed_out.borrow());
        sessions.close(&again);
        assert!(*others.signed_out.borrow());
        let token = sessions.open("alice", hour, now, None).unwrap();
        let alice = sessions.get(&token, now).unwrap();
        let token = sessions.open("bob", hour, now, Some(&token)).unwrap();
        assert!(*alice.signed_out.borrow());
        assert!(!*sessions.get(&token, now).unwrap().signed_out.borrow());
        // The cookie itself is kept nowhere.
        assert!(
            !sessions
                .lock()
                .keys()
                .any(|k| k.as_slice() == token.as_bytes())
        );
    }

    #[test]
    fn past_the_most_sessions_the_first_to_end_goes() {
        let sessions = Sessions::default();
        let now = Instant::now();
        let first = sessions
            .open("a", Duration::from_secs(10), now, None)
            .unwrap();
        for _ in 1..MAX_SESSIONS {
            sessions
                .open("b", Duration::from_secs(60), now, None)
                .unwrap();
        }
        let evicted = sessions.get(&first, now).unwrap();
        sessions
            .open("c", Duration::from_secs(60), now, None)
            .unwrap();
        assert!(sessions.get(&first, now).is_none());
        assert!(!*evicted.signed_out.borrow(), "nobody signed out");
        assert_eq!(sessions.lock().len(), MAX_SESSIONS);
    }

    #[test]
    fn the_cookie_among_others() {
        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("a=1; __Host-qdw-session=tok"),
        );
        assert_eq!(token(&headers), Some("tok"));
        let mut headers = HeaderMap::new();
        headers.append(header::COOKIE, HeaderValue::from_static("x=2"));
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("__Host-qdw-session=t2"),
        );
        assert_eq!(token(&headers), Some("t2"));
        // Another cookie whose name begins the same, or an empty one: none.
        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("__Host-qdw-sessionx=1; __Host-qdw-session="),
        );
        assert_eq!(token(&headers), None);
        let cookie = set_cookie("tok", Duration::from_secs(43200));
        assert_eq!(
            cookie.to_str().unwrap(),
            "__Host-qdw-session=tok; Max-Age=43200; Path=/; Secure; HttpOnly; SameSite=Strict"
        );
        assert!(CLEAR_COOKIE.starts_with(&format!("{COOKIE}=;")));
    }
}
