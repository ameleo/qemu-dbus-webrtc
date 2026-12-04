// SPDX-License-Identifier: MPL-2.0

//! The one TLS provider of the process: rustls on aws-lc-rs, whose key exchanges put the hybrid
//! post-quantum X25519MLKEM768 first (classical X25519 for the peers without it). reqwest takes
//! the process's provider: installing it before any HTTP client is built is what this module is for.

use std::sync::Arc;

use rustls::crypto::CryptoProvider;

/// The process's provider, installed on the first call.
pub fn provider() -> Arc<CryptoProvider> {
    // Lost races and repeated calls leave the provider installed first, the same one.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    CryptoProvider::get_default()
        .cloned()
        .expect("a TLS provider is installed")
}

/// An HTTP client's builder, its TLS on the process's provider.
pub fn http() -> reqwest::ClientBuilder {
    provider();
    reqwest::Client::builder()
}

#[cfg(test)]
mod tests {
    use rustls::NamedGroup;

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
}
