// SPDX-License-Identifier: MPL-2.0

//! How many connections the HTTPS server holds: so many in all, and so many from one source,
//! counted before their TLS handshake. Past that, a connection is closed as it comes. Each
//! takes a file descriptor and some memory, and needs no sign-in.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum_server::Server;
use axum_server::accept::Accept;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tracing::debug;

use crate::host::access::source;

/// The connections held at most: half of the file descriptors that systemd gives a service by
/// default, the sessions taking others.
const MOST: usize = 512;
/// Those of one source at most (`source`). Behind a reverse proxy or a NAT, all the clients are
/// one: a console takes one or two while it is open.
const MOST_FROM_ONE: usize = 256;

/// How long a connection may stay silent. A WebSocket is no longer concerned once open.
#[derive(Clone, Copy)]
pub struct Times {
    /// For its first request, past the TLS handshake.
    first_request: Duration,
    /// For its next request's headers, in HTTP/1: from the end of the last one.
    next_request: Duration,
    /// Before its client is asked whether it is still there, in HTTP/2.
    ping: Duration,
}

impl Default for Times {
    fn default() -> Self {
        Self {
            first_request: Duration::from_secs(10),
            next_request: Duration::from_secs(30),
            ping: Duration::from_secs(30),
        }
    }
}

/// `server`, its connections given `times`.
pub fn timed<A>(server: Server<SocketAddr, A>, times: Times) -> Server<SocketAddr, A> {
    let mut server = server.first_request_timeout(times.first_request);
    let builder = server.http_builder();
    // axum-server has none unless told.
    builder.http1().header_read_timeout(times.next_request);
    builder.http2().keep_alive_interval(times.ping);
    server
}

/// The connections held, by source.
#[derive(Clone, Debug, Default)]
pub struct Connections(Arc<Mutex<HashMap<IpAddr, usize>>>);

impl Connections {
    /// A place for a connection from `peer`, until it is dropped; none if too many are held.
    fn place(&self, peer: IpAddr) -> Option<Place> {
        let source = source(peer);
        let mut held = self.lock();
        let from_it = held.get(&source).copied().unwrap_or(0);
        if from_it >= MOST_FROM_ONE || held.values().sum::<usize>() >= MOST {
            return None;
        }
        held.insert(source, from_it + 1);
        Some(Place {
            connections: self.clone(),
            source,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, usize>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A connection's place among those held.
#[derive(Debug)]
struct Place {
    connections: Connections,
    source: IpAddr,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut held = self.connections.lock();
        if let Some(count) = held.get_mut(&self.source) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.source);
            }
        }
    }
}

impl<S> Accept<TcpStream, S> for Connections {
    type Stream = Held;
    type Service = S;
    type Future = std::future::Ready<io::Result<(Held, S)>>;

    fn accept(&self, stream: TcpStream, service: S) -> Self::Future {
        let held = stream.peer_addr().and_then(|peer| {
            self.place(peer.ip())
                .map(|place| Held {
                    stream,
                    _place: place,
                })
                .ok_or_else(|| {
                    debug!(%peer, "connection closed: too many are open");
                    crate::metrics::metrics().connections_refused.inc();
                    io::Error::other("too many connections")
                })
        });
        std::future::ready(held.map(|held| (held, service)))
    }
}

/// A connection, with its place.
pub struct Held {
    stream: TcpStream,
    _place: Place,
}

impl AsyncRead for Held {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Held {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn one_source_leaves_places_to_others() {
        let connections = Connections::default();
        let peer = |n: u8| IpAddr::from([192, 0, 2, n]);
        let mut first: Vec<Place> = (0..MOST_FROM_ONE)
            .map(|_| connections.place(peer(1)).unwrap())
            .collect();
        assert!(connections.place(peer(1)).is_none());
        // One /48 is one source.
        let v6 = |s: &str| s.parse::<IpAddr>().unwrap();
        let _one = connections.place(v6("2001:db8:1:1::1")).unwrap();
        let _two = connections.place(v6("2001:db8:1:2::1")).unwrap();
        assert_eq!(connections.lock().len(), 2);
        // The total.
        let others: Vec<Place> = (0..MOST - MOST_FROM_ONE - 2)
            .map(|_| connections.place(peer(2)).unwrap())
            .collect();
        assert!(connections.place(peer(3)).is_none());
        // A connection that ends leaves its place, and its source is forgotten with its last.
        first.pop();
        assert!(connections.place(peer(3)).is_some());
        drop((first, others));
        assert_eq!(connections.lock().len(), 1);
    }

    /// A client that sends nothing is closed, and leaves its place; one that falls silent after
    /// a request, or within the next one, too.
    #[tokio::test]
    async fn a_silent_client_is_closed() {
        let connections = Connections::default();
        let handle = axum_server::Handle::new();
        let address = SocketAddr::from(([127, 0, 0, 1], 0));
        let times = Times {
            first_request: Duration::from_millis(200),
            next_request: Duration::from_millis(200),
            ..Times::default()
        };
        let server = axum_server::bind(address).acceptor(connections.clone());
        let server = timed(server, times)
            .handle(handle.clone())
            .serve(axum::Router::new().into_make_service());
        tokio::spawn(server);
        let address = handle.listening().await.unwrap();
        let get = "GET / HTTP/1.1\r\nHost: localhost\r\n";
        for sent in [
            String::new(),
            format!("{get}\r\n"),
            format!("{get}\r\n{get}"),
        ] {
            let mut client = TcpStream::connect(address).await.unwrap();
            client.write_all(sent.as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            let read = client.read_to_end(&mut answer);
            let read = tokio::time::timeout(Duration::from_secs(5), read).await;
            assert!(read.is_ok(), "still open after {sent:?}");
            assert_eq!(answer.is_empty(), sent.is_empty());
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while !connections.lock().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the place is kept");
    }
}
