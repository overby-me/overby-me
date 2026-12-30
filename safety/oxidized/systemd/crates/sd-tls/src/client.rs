//! A client that behaves like one of OpenSSL with its default settings: TLS 1.2 or later, and the certificates that the system trusts. It is
//! for resolved with `CRYPTO=rust`, which has libssl otherwise, and only knows our own judgement of certificates.

use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;

use rustls::client::Resumption;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error, SignatureScheme};
use sd_basic::log_debug;

use crate::provider::{algorithms, provider};
use crate::tls::{now_seconds, refuse_certificate, supported_schemes, verify_handshake_signature};
use crate::x509::rust::{Certificate, OID_SERVER_AUTH, TrustStore};

/// Where the certificates are that the system trusts. The first one that is there counts: NixOS and Debian, Fedora, others.
const FILES: [&str; 4] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
];
/// Files with names that `openssl rehash` gives them, in addition to the file
const DIRECTORIES: [&str; 2] = ["/etc/ssl/certs", "/etc/pki/tls/certs"];

fn environment(name: &str) -> Option<String> {
    // As in OpenSSL: whoever starts a program that has more rights than he has must not choose whom it trusts.
    // SAFETY: the function takes no arguments.
    if unsafe { libc::getauxval(libc::AT_SECURE) } != 0 {
        return None;
    }
    std::env::var(name).ok()
}

/// `SSL_CTX_set_default_verify_paths()`, `$SSL_CERT_FILE` and `$SSL_CERT_DIR` included. That there are none is no error.
pub fn system_trust() -> TrustStore {
    // The first of them is a patch of nixpkgs.
    let file = environment("NIX_SSL_CERT_FILE")
        .or_else(|| environment("SSL_CERT_FILE"))
        .map(PathBuf::from)
        .or_else(|| FILES.iter().map(PathBuf::from).find(|f| f.exists()));
    let directories: Vec<_> = match environment("SSL_CERT_DIR") {
        Some(d) => d.split(':').map(PathBuf::from).collect(),
        None => DIRECTORIES.map(PathBuf::from).to_vec(),
    };
    let hashed = |name: &std::ffi::OsStr| {
        name.to_str()
            .and_then(|n| n.split_once('.'))
            .is_some_and(|(hash, number)| {
                hash.len() == 8
                    && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    && !number.is_empty()
                    && number.bytes().all(|b| b.is_ascii_digit())
            })
    };
    let hashed_files = directories
        .iter()
        .flat_map(std::fs::read_dir)
        .flatten()
        .flatten()
        .filter(|e| hashed(&e.file_name()))
        .map(|e| e.path());

    let mut trust = TrustStore::empty();
    for path in file.into_iter().chain(hashed_files) {
        match std::fs::read(&path) {
            Ok(pem) => trust.add_pem(&pem),
            Err(e) => log_debug!("Failed to read {}, ignoring: {e}", path.display()),
        }
    }
    trust
}

/// Whom to expect
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Peer {
    Host(String),
    Address(IpAddr),
}

#[derive(Debug)]
pub(crate) struct Verify {
    pub trust: Arc<TrustStore>,
    /// `None` for a client that talks to anybody
    pub peer: Option<Peer>,
}

/// Why a certificate was refused, in the words of OpenSSL
#[derive(Debug)]
pub struct CertificateRefused(pub String);

impl fmt::Display for CertificateRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "certificate verify failed: {}", self.0)
    }
}

impl std::error::Error for CertificateRefused {}

impl Verify {
    pub fn verify_at(
        &self,
        now: i64,
        end: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
    ) -> Result<ServerCertVerified, Error> {
        let Some(peer) = &self.peer else {
            return Ok(ServerCertVerified::assertion());
        };
        let refused = |why: &str| refuse_certificate(CertificateRefused(why.into()));
        let chain: Option<Vec<_>> = std::iter::once(end)
            .chain(intermediates)
            .map(|c| Certificate::from_der(c))
            .collect();
        let chain = chain.ok_or_else(|| refused("unspecified certificate verification error"))?;
        self.trust
            .verify_to_root(&chain, OID_SERVER_AUTH, now, &algorithms())
            .map_err(|e| refused(e.openssl_status().0))?;
        let (matches, why) = match peer {
            Peer::Host(name) => (chain[0].check_host(name), "hostname mismatch"),
            Peer::Address(a) => (chain[0].check_ip(*a), "IP address mismatch"),
        };
        if matches {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(refused(why))
        }
    }
}

impl ServerCertVerifier for Verify {
    fn verify_server_cert(
        &self,
        end: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.verify_at(now_seconds(), end, intermediates)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_handshake_signature(message, certificate, signature, false, &algorithms())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_handshake_signature(message, certificate, signature, true, &algorithms())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        supported_schemes()
    }
}

/// Without a `peer` nobody is asked who he is. It remembers the last session, so whoever wants to resume that has to use the same
/// one again: a session with a server that was not checked is not resumed by a client that would check it.
///
/// # Panics
///
/// If the provider supports no version of TLS that rustls has, which is a mistake in this program.
#[expect(clippy::expect_used, reason = "does not depend on the arguments")]
pub fn config(trust: &Arc<TrustStore>, peer: Option<Peer>, send_name: bool) -> Arc<ClientConfig> {
    let trust = trust.clone();
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .expect("the provider supports both versions of TLS")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Verify { trust, peer }))
        .with_no_client_auth();
    config.enable_sni = send_name;
    config.resumption = Resumption::in_memory_sessions(1);
    Arc::new(config)
}

#[cfg(test)]
#[path = "tests/client.rs"]
mod tests;
