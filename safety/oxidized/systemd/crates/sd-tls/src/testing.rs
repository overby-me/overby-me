//! For tests of TLS itself, which want to choose what programs leave to us.

use std::sync::Arc;

use rustls::ClientConfig;

use crate::tls::{KeyPairError, ServerTls, client_config_within, supported_schemes};
use crate::x509::TrustStore;

pub use crate::tls::Limits;

/// [`crate::tls::client_config()`]
pub fn client_config(
    limits: Limits,
    host: &str,
    key: Option<(&[u8], &[u8])>,
    trust: Option<TrustStore>,
) -> Result<Arc<ClientConfig>, KeyPairError> {
    client_config_within(limits, host, key, trust, false)
}

/// [`ServerTls::new()`]
pub fn server(
    limits: Limits,
    key: &[u8],
    certificates: &[u8],
    trust: Option<&[u8]>,
) -> Result<ServerTls, String> {
    ServerTls::within(limits, key, certificates, trust)
}

/// The signatures of a peer that are understood
pub fn schemes() -> Vec<u16> {
    supported_schemes().into_iter().map(u16::from).collect()
}
