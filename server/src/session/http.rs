// SPDX-License-Identifier: MPL-2.0

//! The HTTPS server: the pages (qdw-web's portal, its sign-in and the console), the portal's
//! API (`portal.rs`), and the WebSocket upgrade of the console's signalling.

use std::net::SocketAddr;

use std::path::PathBuf;

use anyhow::{Context, Result};
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use tracing::{info, warn};

use std::sync::Arc;

use super::connections;
use super::signalling::{Admission, Socket, open};
use crate::config::Auth;
use crate::vms::Vms;

/// A certificate and its private key, PEM files.
#[derive(Debug, Clone)]
pub struct Tls {
    pub certificate: PathBuf,
    pub key: PathBuf,
}

/// Serve the VMs' pages and their signalling on `listen` until the program ends, in HTTPS
/// with `tls`: never in plain HTTP, which would carry the session in clear (and browsers give
/// the clipboard, the microphone and the camera to pages served in HTTPS only). The portal is
/// `/portal/`, a VM's console `/portal/desktop/<uuid>/`, its signalling below it; the native
/// client's signalling stays `/vm/<uuid>/signal` (`qdw_protocol::signalling_path`), and
/// `/vm/<uuid>/` leads to the console.
pub async fn serve(
    listen: SocketAddr,
    tls: axum_server::tls_rustls::RustlsConfig,
    vms: Arc<Vms>,
    auth: Auth,
) -> Result<()> {
    let state = AppState {
        catalog: super::portal::Catalog::new(vms.clone()),
        vms,
        auth,
        checks: Arc::default(),
        sessions: Arc::default(),
    };
    let app = routes()
        .with_state(state)
        .into_make_service_with_connect_info::<SocketAddr>();
    info!(%listen, "serving the viewer page in HTTPS");
    let acceptor = axum_server::tls_rustls::RustlsAcceptor::new(tls);
    let server =
        axum_server::bind(listen).acceptor(acceptor.acceptor(connections::Connections::default()));
    connections::timed(server, connections::Times::default())
        .serve(app)
        .await?;
    Ok(())
}

/// The routes. A redirection keeps the path as it came, still percent-encoded: decoded, an
/// encoded '/' in a VM's id would make another path.
fn routes() -> axum::Router<AppState> {
    use super::portal;
    let to = |from: &'static str, to: &'static str| {
        get(move |uri: axum::http::Uri| async move {
            let rest = uri.path().strip_prefix(from).unwrap_or_default();
            Redirect::permanent(&format!("{to}{}/", rest.trim_end_matches('/')))
        })
    };
    axum::Router::new()
        .route("/", get(|| async { Redirect::to("/portal/") }))
        .route("/portal", get(|| async { Redirect::permanent("/portal/") }))
        .route("/portal/", get(|| page("portal.html")))
        .route(
            "/portal/{*path}",
            get(|Path(path): Path<String>| page(path)),
        )
        .route(
            "/portal/desktop/{vm}",
            to("/portal/desktop/", "/portal/desktop/"),
        )
        .route("/portal/desktop/{vm}/", get(|| page("index.html")))
        .route(
            "/portal/desktop/{vm}/{file}",
            get(|Path((_, file)): Path<(String, String)>| page(file)),
        )
        .route("/portal/desktop/{vm}/signal", get(upgrade))
        // The console's former address, and the native client's signalling.
        .route("/vm/{uuid}", to("/vm/", "/portal/desktop/"))
        .route("/vm/{uuid}/", to("/vm/", "/portal/desktop/"))
        .route("/vm/{uuid}/signal", get(upgrade))
        .route("/auth/session", get(portal::session))
        .route("/auth/login", get(portal::login_page).post(portal::login))
        .route("/auth/logout", post(portal::logout))
        .route("/api/portal/vms", get(portal::vms))
        .route("/api/portal/vms/events", get(portal::events))
        .layer(axum::extract::DefaultBodyLimit::max(BODY_LIMIT))
        .layer(axum::middleware::map_request(host_from_authority))
        .layer(axum::middleware::map_response(https_only))
}

/// How long a browser keeps to HTTPS after each answer: a year. Without `includeSubDomains`: the
/// other names of the domain are not this server's to decide for.
const HSTS: &str = "max-age=31536000";

/// Tells the browser to reach this host in HTTPS only from now on (RFC 6797), so that nobody on
/// the way can answer a plain HTTP request in the server's place. On every answer, errors and
/// redirections included.
async fn https_only(mut response: Response) -> Response {
    use axum::http::{HeaderValue, header};
    response.headers_mut().insert(
        header::STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static(HSTS),
    );
    response
}

/// The host a request names in its `Host` header: in HTTP/2, which browsers speak to the server
/// in HTTPS, it is in the request's authority (`:authority`) instead, and the checks on `Origin`
/// compare with it.
async fn host_from_authority(mut request: axum::extract::Request) -> axum::extract::Request {
    use axum::http::{HeaderValue, header};
    if !request.headers().contains_key(header::HOST)
        && let Some(host) = request
            .uri()
            .authority()
            .and_then(|authority| HeaderValue::from_str(authority.as_str()).ok())
    {
        request.headers_mut().insert(header::HOST, host);
    }
    request
}

/// The largest request body taken: a user and a password.
const BODY_LIMIT: usize = 4096;

/// The pages' TLS, from `tls`'s files, read once: a renewed certificate is taken at the
/// next start. With the server's policy (`tls::server`).
pub async fn load_tls(tls: &Tls) -> Result<axum_server::tls_rustls::RustlsConfig> {
    // One crypto provider for the process (aws-lc-rs, post-quantum key exchange first).
    crate::tls::provider();
    let loaded = axum_server::tls_rustls::RustlsConfig::from_pem_file(&tls.certificate, &tls.key)
        .await
        .with_context(|| {
            format!(
                "loading {} and {}",
                tls.certificate.display(),
                tls.key.display()
            )
        })?;
    let config = crate::tls::server((*loaded.get_inner()).clone());
    Ok(axum_server::tls_rustls::RustlsConfig::from_config(
        Arc::new(config),
    ))
}

/// A file of qdw-web's pages. The console is the same whatever the VM, whether it exists or
/// not: which VMs the host runs is said only to a client that signed in. With the headers
/// that keep a page from being framed by another site (the console's keys go to the guest),
/// and that let it run its own script and style only, and talk to this server only.
async fn page(path: impl AsRef<str>) -> Response {
    use axum::http::header;
    let Some(file) = qdw_web::file(path.as_ref()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (header::CONTENT_TYPE, file.content_type),
            (header::CONTENT_SECURITY_POLICY, qdw_web::POLICY),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        file.content,
    )
        .into_response()
}

/// Whether a WebSocket upgrade comes from this server's own page, or from no page: a browser
/// says the page's origin, which must be this server's; a native client says none. Another
/// site's page, in the user's browser, must not reach the VMs (cross-site WebSocket hijacking).
pub(super) fn same_origin(headers: &axum::http::HeaderMap) -> bool {
    let Some(origin) = headers.get(axum::http::header::ORIGIN) else {
        return true;
    };
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok());
    match (origin.to_str().ok(), host) {
        (Some(origin), Some(host)) => origin
            .strip_prefix("https://")
            .is_some_and(|origin| same_host(origin, host)),
        _ => false,
    }
}

/// Whether two `host[:port]` name the same host and port, HTTPS's 443 when none is said
/// (RFC 6454 4: an origin is a scheme, a host and a port): a proxy may write the default port
/// that the browser leaves out.
fn same_host(a: &str, b: &str) -> bool {
    use axum::http::uri::Authority;
    let parse = |s: &str| {
        s.parse::<Authority>()
            .ok()
            .filter(|authority| !authority.as_str().contains('@'))
    };
    match (parse(a), parse(b)) {
        (Some(a), Some(b)) => {
            a.host().eq_ignore_ascii_case(b.host())
                && a.port_u16().unwrap_or(443) == b.port_u16().unwrap_or(443)
        }
        _ => false,
    }
}

/// Whether a request that changes something (a sign-in, a sign-out) comes from this server's
/// own page: browsers say the origin of every POST, and a request that does not say it is no
/// page's.
pub(super) fn from_this_page(headers: &axum::http::HeaderMap) -> bool {
    headers.contains_key(axum::http::header::ORIGIN) && same_origin(headers)
}

/// What the pages, the portal and the signalling share.
#[derive(Clone)]
pub(super) struct AppState {
    pub(super) vms: Arc<Vms>,
    pub(super) auth: Auth,
    /// The password checks: a few at once, and a few that wait, so that a flood of sign-ins
    /// does not exhaust the host.
    pub(super) checks: Arc<crate::host::access::Checks>,
    /// The portal's signed-in sessions.
    pub(super) sessions: Arc<super::portal::Sessions>,
    /// The VMs, for the portals open.
    pub(super) catalog: Arc<super::portal::Catalog>,
}

/// The largest message a client's WebSocket takes, as the broker's does: a hello, an answer and
/// candidates take tens of KiB. By default 64 MiB, for anyone, before any sign-in.
const MAX_MESSAGE: usize = 1024 * 1024;
/// What a WebSocket holds for a client that does not read, at most: well above any message of
/// the server's. Without a limit, the pongs to a client that only sends pings add up for ever.
const MAX_UNREAD: usize = 2 * 1024 * 1024;

/// `ws`, with limits on what a client makes the server hold: messages of `message` bytes at most.
pub(super) fn bounded(ws: WebSocketUpgrade, message: usize) -> WebSocketUpgrade {
    ws.max_message_size(message)
        .max_frame_size(message)
        .max_write_buffer_size(MAX_UNREAD)
}

/// The longest VM id taken: a UUID, or a VM's name.
const MAX_ID: usize = 255;
async fn upgrade(
    ws: WebSocketUpgrade,
    headers: axum::http::HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    State(state): State<AppState>,
) -> Response {
    let token = super::portal::token(&headers).map(str::to_owned);
    let AppState {
        vms,
        auth,
        checks,
        sessions,
        ..
    } = state;
    if !same_origin(&headers) {
        warn!(%peer, origin = ?headers.get(axum::http::header::ORIGIN), "WebSocket from another site refused");
        return (StatusCode::FORBIDDEN, "not from this server's page").into_response();
    }
    // Which VM is asked only once the client logged in: before, the answer would tell anyone
    // which VMs the host runs. The id must look like one, a UUID or a name.
    if id.is_empty() || id.len() > MAX_ID || id.contains(['/', '\\', '\0']) {
        return (StatusCode::NOT_FOUND, "no such VM on this host").into_response();
    }
    let stopping = vms.stopping();
    bounded(ws, MAX_MESSAGE)
        .on_upgrade(move |socket| async move {
            info!(%peer, id, "viewer connected");
            let admission = Admission::Local {
                auth: &auth,
                checks: &checks,
                peer: peer.ip(),
                session: token.map(|token| (&*sessions, token)),
            };
            if let Err(e) = open(Socket::direct(socket), &vms, admission, &id, stopping).await {
                warn!(%peer, id, error = %format!("{e:#}"), "viewer session ended");
            }
        })
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, header};
    use tower::ServiceExt;

    const HOST: &str = "vdi.example.com:8090";
    const PASSWORD: &str = "correct horse battery staple, twice";

    /// The server's routes, one account (alice, every VM) and no VM.
    fn app() -> axum::Router {
        let account = crate::host::access::Account::new(
            "alice".into(),
            crate::host::access::hash(PASSWORD).unwrap(),
            crate::host::access::Grant::All,
        )
        .unwrap();
        let accounts = crate::host::access::Accounts::new(vec![account]).unwrap();
        let config = crate::config::parse(Vec::new()).unwrap();
        let vms = Vms::new(crate::vms::providers::Providers::default(), config.vm);
        let state = AppState {
            catalog: super::super::portal::Catalog::new(vms.clone()),
            vms,
            auth: Auth::Password(accounts),
            checks: Arc::default(),
            sessions: Arc::default(),
        };
        routes()
            .with_state(state)
            .layer(axum::extract::connect_info::MockConnectInfo(
                SocketAddr::from(([192, 0, 2, 1], 50000)),
            ))
    }

    async fn call(app: &axum::Router, request: Request<Body>) -> Response {
        app.clone().oneshot(request).await.unwrap()
    }

    fn get(path: &str, cookie: Option<&str>) -> Request<Body> {
        let mut request = Request::get(path).header(header::HOST, HOST);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        request.body(Body::empty()).unwrap()
    }

    fn post(path: &str, origin: Option<&str>, cookie: Option<&str>, body: &str) -> Request<Body> {
        let mut request = Request::post(path)
            .header(header::HOST, HOST)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        request.body(Body::from(body.to_owned())).unwrap()
    }

    fn location(response: &Response) -> &str {
        response.headers()[header::LOCATION].to_str().unwrap()
    }

    async fn text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// Every answer keeps the browser to HTTPS: a page, a redirection, an API's refusal, an
    /// unknown address.
    #[tokio::test]
    async fn every_answer_asks_for_https() {
        let app = app();
        for (path, status) in [
            ("/portal/", StatusCode::OK),
            ("/", StatusCode::SEE_OTHER),
            ("/portal", StatusCode::PERMANENT_REDIRECT),
            ("/api/portal/vms", StatusCode::UNAUTHORIZED),
            ("/portal/nothing", StatusCode::NOT_FOUND),
            ("/nothing", StatusCode::NOT_FOUND),
        ] {
            let response = call(&app, get(path, None)).await;
            assert_eq!(response.status(), status, "{path}");
            assert_eq!(
                response.headers()[header::STRICT_TRANSPORT_SECURITY],
                "max-age=31536000",
                "{path}"
            );
        }
    }

    /// Each page and file where the portal, its sign-in and the console look for it; the
    /// former address of the console leads to the new one.
    #[tokio::test]
    async fn the_pages_and_their_files() {
        let app = app();
        for (path, content_type) in [
            ("/portal/", "text/html; charset=utf-8"),
            ("/portal/portal.js", "text/javascript; charset=utf-8"),
            ("/portal/ui.js", "text/javascript; charset=utf-8"),
            ("/portal/login.html", "text/html; charset=utf-8"),
            ("/portal/patternfly/base.css", "text/css; charset=utf-8"),
            (
                "/portal/patternfly/assets/fonts/RedHatText/RedHatTextVF.woff2",
                "font/woff2",
            ),
            ("/portal/desktop/win11/", "text/html; charset=utf-8"),
            (
                "/portal/desktop/win11/app.js",
                "text/javascript; charset=utf-8",
            ),
            (
                "/portal/desktop/win11/ui.js",
                "text/javascript; charset=utf-8",
            ),
        ] {
            let response = call(&app, get(path, None)).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                content_type,
                "{path}"
            );
            assert_eq!(
                response.headers()[header::CONTENT_SECURITY_POLICY],
                qdw_web::POLICY,
                "{path}"
            );
        }
        for path in [
            "/portal/nothing.html",
            "/portal/../Cargo.toml",
            "/portal/desktop/x/y/z",
        ] {
            let response = call(&app, get(path, None)).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
        for (path, to) in [
            ("/", "/portal/"),
            ("/portal", "/portal/"),
            ("/portal/desktop/win11", "/portal/desktop/win11/"),
            ("/vm/win11", "/portal/desktop/win11/"),
            ("/vm/win11/", "/portal/desktop/win11/"),
            ("/vm/a%2Fb/", "/portal/desktop/a%2Fb/"),
            ("/auth/login", "/portal/login.html"),
        ] {
            let response = call(&app, get(path, None)).await;
            assert!(response.status().is_redirection(), "{path}");
            assert_eq!(location(&response), to, "{path}");
        }
        // The signalling, not a file: a WebSocket only.
        for path in ["/portal/desktop/win11/signal", "/vm/win11/signal"] {
            let response = call(&app, get(path, None)).await;
            assert!(response.status().is_client_error(), "{path}");
            assert_ne!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    /// Signed out, the API says so; signed in, it answers; signed out again, the cookie no
    /// longer opens anything. A sign-in or a sign-out from no page or another site is refused.
    #[tokio::test]
    async fn a_session_from_sign_in_to_sign_out() {
        let app = app();
        const ORIGIN: &str = "https://vdi.example.com:8090";
        let origin = Some(ORIGIN);
        for path in ["/auth/session", "/api/portal/vms"] {
            let response = call(&app, get(path, None)).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
        let body = format!(r#"{{"user": "alice", "password": "{PASSWORD}"}}"#);
        for other in [None, Some("https://evil.example.org")] {
            let response = call(&app, post("/auth/login", other, None, &body)).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        let wrong = r#"{"user": "alice", "password": "not it"}"#;
        let response = call(&app, post("/auth/login", origin, None, wrong)).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        // In HTTP/2, the host is the request's authority, and no header says it.
        let h2 = Request::post(format!("https://{HOST}/auth/login"))
            .version(axum::http::Version::HTTP_2)
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(wrong))
            .unwrap();
        assert_eq!(call(&app, h2).await.status(), StatusCode::UNAUTHORIZED);

        let response = call(&app, post("/auth/login", origin, None, &body)).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let set = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(set.ends_with("; Max-Age=43200; Path=/; Secure; HttpOnly; SameSite=Strict"));
        let cookie = set.split(';').next().unwrap().to_owned();
        assert!(cookie.starts_with("__Host-qdw-session="));

        let response = call(&app, get("/auth/session", Some(&cookie))).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(text(response).await, r#"{"name":"alice"}"#);
        let response = call(&app, get("/api/portal/vms", Some(&cookie))).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(text(response).await, "[]");

        let response = call(&app, post("/auth/logout", None, Some(&cookie), "")).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = call(&app, post("/auth/logout", origin, Some(&cookie), "")).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            response.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .starts_with("__Host-qdw-session=; Max-Age=0;")
        );
        for path in ["/auth/session", "/api/portal/vms"] {
            let response = call(&app, get(path, Some(&cookie))).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
    }

    /// A client's WebSocket takes messages up to the limit only. The pongs to a client that
    /// sends pings and does not read are held up to a limit too: past it they are left out,
    /// and the connection goes on.
    #[tokio::test]
    async fn what_a_websocket_holds_is_bounded() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let (got_tx, mut got) = tokio::sync::mpsc::unbounded_channel();
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let got = got_tx.clone();
                async move {
                    bounded(ws, 1024).on_upgrade(move |mut socket| async move {
                        while let Some(message) = socket.recv().await {
                            use axum::extract::ws::Message as Received;
                            let end = message.is_err();
                            if matches!(message, Ok(Received::Binary(_))) {
                                let _ = socket.send(Received::Text("got it".into())).await;
                            }
                            if !matches!(message, Ok(Received::Ping(_))) {
                                let _ = got.send(message.map(|m| m.into_data().len()).ok());
                            }
                            if end {
                                break;
                            }
                        }
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let (mut client, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

        // More than the connection's own buffers and `MAX_UNREAD` together.
        let pings = 32 * 1024 * 1024 / 125;
        for _ in 0..pings {
            let ping = Message::Ping(vec![0; 125].into());
            client.feed(ping).await.unwrap();
        }
        let binary = |length| Message::Binary(vec![0; length].into());
        client.send(binary(1024)).await.unwrap();
        let mut pongs = 0;
        while let Some(Ok(Message::Pong(_))) = client.next().await {
            pongs += 1;
        }
        assert!(pongs < pings, "{pongs} pongs of {pings}: all were held");
        assert_eq!(got.recv().await, Some(Some(1024)));
        client.send(binary(1025)).await.unwrap();
        assert_eq!(got.recv().await, Some(None), "too long");
    }

    #[test]
    fn websockets_from_this_server_or_no_page() {
        use axum::http::{HeaderMap, HeaderValue, header};
        let headers = |origin: Option<&str>| {
            let mut h = HeaderMap::new();
            h.insert(
                header::HOST,
                HeaderValue::from_static("vdi.example.com:8090"),
            );
            if let Some(origin) = origin {
                h.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
            }
            h
        };
        assert!(same_origin(&headers(None)));
        assert!(same_origin(&headers(Some("https://vdi.example.com:8090"))));
        assert!(same_origin(&headers(Some("https://VDI.example.com:8090"))));
        assert!(!same_origin(&headers(Some("https://evil.example.org"))));
        assert!(!same_origin(&headers(Some("http://vdi.example.com:8090"))));
        assert!(!same_origin(&headers(Some("https://vdi.example.com:8091"))));
        assert!(!same_origin(&headers(Some("null"))));
        assert!(!same_origin(&headers(Some(
            "https://vdi.example.com:8090/path"
        ))));
        assert!(!same_origin(&headers(Some(
            "https://user@vdi.example.com:8090"
        ))));
        // The default port, said or not.
        assert!(same_host("vdi.example.com", "vdi.example.com:443"));
        assert!(same_host("VDI.example.com:443", "vdi.example.com"));
        assert!(!same_host("vdi.example.com", "vdi.example.com:8443"));
        assert!(same_host("[2001:db8::1]:8090", "[2001:db8::1]:8090"));
        assert!(!same_host("[2001:db8::1]", "[2001:db8::2]"));
    }
}
