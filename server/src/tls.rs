// SPDX-License-Identifier: MPL-2.0

//! The one TLS provider of the process: rustls on aws-lc-rs, whose key exchanges put the hybrid
//! post-quantum X25519MLKEM768 first (classical X25519 for the peers without it). reqwest takes
//! the process's provider: installing it before any HTTP client is built is what this module is for.

use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::server::{NoServerSessionStorage, ServerConfig};

/// The process's provider, installed on the first call.
pub fn provider() -> Arc<CryptoProvider> {
    // Lost races and repeated calls leave the provider installed first, the same one.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    CryptoProvider::get_default()
        .cloned()
        .expect("a TLS provider is installed")
}

/// The TLS a server of ours speaks, from `config` (its certificate and protocols).
///
/// The server's order of cipher suites decides, AES-256-GCM first, not the client's (ANSSI TLS
/// guide, R13). No session is resumed: rustls would neither check a ticket's age (R20) nor make
/// a new key exchange when resuming in TLS 1.2 (R21), and connections here are few and long.
pub fn server(mut config: ServerConfig) -> ServerConfig {
    config.ignore_client_order = true;
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    config
}

/// An HTTP client's builder, its TLS on the process's provider.
pub fn http() -> reqwest::ClientBuilder {
    provider();
    reqwest::Client::builder()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustls::client::Resumption;
    use rustls::pki_types::PrivateKeyDer;
    use rustls::{
        CipherSuite, ClientConfig, ClientConnection, HandshakeKind, NamedGroup, RootCertStore,
        ServerConfig, ServerConnection, SupportedProtocolVersion, version,
    };

    #[test]
    fn post_quantum_first() {
        let groups: Vec<_> = super::provider()
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect();
        assert_eq!(groups.first(), Some(&NamedGroup::X25519MLKEM768));
        assert!(groups.contains(&NamedGroup::X25519));
        super::http().build().unwrap();
    }

    /// rustls's server configuration for a new certificate, and a client that trusts it, speaks
    /// `version` only, keeps its sessions, and prefers AES-128 to AES-256.
    fn configs(version: &'static SupportedProtocolVersion) -> (ServerConfig, Arc<ClientConfig>) {
        let made = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let certificate = made.cert.der().clone();
        let key = PrivateKeyDer::try_from(made.signing_key.serialize_der()).unwrap();
        let server = ServerConfig::builder_with_provider(super::provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key)
            .unwrap();

        let mut provider = (*super::provider()).clone();
        provider.cipher_suites.sort_by_key(|suite| {
            !matches!(
                suite.suite(),
                CipherSuite::TLS13_AES_128_GCM_SHA256
                    | CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
            )
        });
        let mut roots = RootCertStore::empty();
        roots.add(certificate).unwrap();
        let mut client = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[version])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client.resumption = Resumption::in_memory_sessions(8);
        (server, Arc::new(client))
    }

    /// One connection in memory: the suite and the kind of handshake it ended with.
    fn connect(
        server: &Arc<ServerConfig>,
        client: &Arc<ClientConfig>,
    ) -> (CipherSuite, HandshakeKind) {
        let mut server = ServerConnection::new(server.clone()).unwrap();
        let mut client =
            ClientConnection::new(client.clone(), "localhost".try_into().unwrap()).unwrap();
        // Until neither has anything to say: the tickets come after the handshake.
        while client.wants_write() || server.wants_write() {
            let mut bytes = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut bytes).unwrap();
            }
            let mut bytes = bytes.as_slice();
            while !bytes.is_empty() {
                server.read_tls(&mut bytes).unwrap();
                server.process_new_packets().unwrap();
            }
            let mut bytes = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut bytes).unwrap();
            }
            let mut bytes = bytes.as_slice();
            while !bytes.is_empty() {
                client.read_tls(&mut bytes).unwrap();
                client.process_new_packets().unwrap();
            }
        }
        assert!(!client.is_handshaking() && !server.is_handshaking());
        (
            server.negotiated_cipher_suite().unwrap().suite(),
            server.handshake_kind().unwrap(),
        )
    }

    #[test]
    fn the_server_orders_the_suites() {
        for (version, preferred, ours) in [
            (
                &version::TLS13,
                CipherSuite::TLS13_AES_128_GCM_SHA256,
                CipherSuite::TLS13_AES_256_GCM_SHA384,
            ),
            (
                &version::TLS12,
                CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
                CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            ),
        ] {
            let (server, client) = configs(version);
            // The client does prefer another: rustls's defaults follow it.
            assert_eq!(connect(&Arc::new(server.clone()), &client).0, preferred);
            assert_eq!(connect(&Arc::new(super::server(server)), &client).0, ours);
        }
    }

    #[test]
    fn no_session_is_resumed() {
        for version in [&version::TLS13, &version::TLS12] {
            let (server, client) = configs(version);
            // The client does resume: rustls's defaults let it.
            let defaults = Arc::new(server.clone());
            connect(&defaults, &client);
            assert_eq!(connect(&defaults, &client).1, HandshakeKind::Resumed);

            let (server, client) = configs(version);
            let ours = Arc::new(super::server(server));
            for _ in 0..2 {
                let kind = connect(&ours, &client).1;
                assert_ne!(kind, HandshakeKind::Resumed);
            }
        }
    }
}
