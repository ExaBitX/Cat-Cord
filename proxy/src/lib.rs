//! Minimal local HTTPS MITM proxy that can rewrite outgoing Discord message
//! bodies. Built as an isolated proof of concept: it only listens on
//! loopback, only intercepts explicitly configured hosts, and everything else
//! is tunnelled untouched.

pub mod ca;
pub mod gateway;
pub mod proxy;
pub mod rewrite;

pub use ca::CertificateAuthority;
pub use proxy::{Proxy, ProxyConfig};
pub use rewrite::{is_message_path, replace_emoji_tags, rewrite_message_body};

/// Error type used across the library.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

use std::sync::{Arc, Once};

static CRYPTO_PROVIDER: Once = Once::new();

/// The rustls ring provider, as required by this proof of concept.
#[allow(deprecated)] // ring is intentional; rustls 0.23.48+ nudges towards PQ-capable aws-lc-rs
pub fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Installs rustls' ring crypto provider once per process.
#[allow(deprecated)]
pub fn install_crypto_provider() {
    CRYPTO_PROVIDER.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
