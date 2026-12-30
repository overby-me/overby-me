//! What libmicrohttpd uses of GnuTLS and libcurl of OpenSSL, by means of rustls. Certificates are looked at by
//! [`crate::x509`], since rustls-webpki refuses many that the two accept, and [`crate::tls_libcrypto`] knows more algorithms.

use std::fmt;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{ClientConfig, ResolvesClientCert};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{ClientHello, ResolvesServerCert, ServerConfig};
use rustls::sign::CertifiedKey;
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, InvalidMessage,
    PeerMisbehaved, SignatureScheme, SupportedProtocolVersion,
};
use sd_basic::time::{USEC_PER_SEC, now};

use crate::provider::{algorithms, provider};
use crate::tls_libcrypto;
use crate::x509::{self, Certificate, KeyKind, Library, TrustStore, VerifyError};

pub(crate) fn supported_schemes() -> Vec<SignatureScheme> {
    let mut schemes = algorithms().supported_schemes();
    schemes.extend(tls_libcrypto::more_schemes());
    // The peer may take the first one that suits its key, and a short RSA key has no room for the longest digests.
    let rank = |s: &SignatureScheme| match u16::from(*s) {
        0x0403 | 0x0503 | 0x0603 | 0x0807 | 0x0808 => 0,
        0x0804..=0x080b => 1,
        _ => 2,
    };
    schemes.sort_by_key(|s| (rank(s), u16::from(*s)));
    schemes.dedup();
    schemes
}

pub(crate) fn now_seconds() -> i64 {
    (now(libc::CLOCK_REALTIME) / USEC_PER_SEC) as i64
}

/// What is wrong with a key and its certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyPairError {
    BadCertificate,
    BadKey,
    Mismatch,
    /// Only for OpenSSL
    ShortKey,
    /// Of the signature of the certificate, likewise
    WeakDigest,
    /// Nobody can say anything about certificates: see [`x509::available()`].
    NoLibrary,
}

impl fmt::Display for KeyPairError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BadCertificate => "The certificate cannot be read.",
            Self::BadKey => {
                "The private key cannot be read, or is of a kind that is not supported."
            }
            Self::Mismatch => "Private key does not match the certificate public key",
            Self::ShortKey => "The key of the certificate is too short.",
            Self::WeakDigest => "The certificate has a signature with a weak digest.",
            Self::NoLibrary => {
                return f.write_str(&x509::available().err().unwrap_or_default());
            }
        })
    }
}

/// The provider made of crates does not say which public key belongs to a private one.
#[cfg(crypto_in_rust)]
fn public_key_of(pem: &[u8]) -> Option<Vec<u8>> {
    sd_crypto::key::PrivateKey::from_pem(pem, || Err(sd_basic::Errno::EOPNOTSUPP))
        .and_then(|k| k.map(|k| k.public_key()?.to_der()).transpose())
        .ok()?
}

/// A key with its certificates, the one that belongs to the key first.
fn load_key_pair(
    pem: &[u8],
    certificates: &[u8],
    library: Library,
) -> Result<CertifiedKey, KeyPairError> {
    let chain = CertificateDer::pem_slice_iter(certificates).collect::<Result<Vec<_>, _>>();
    let chain = chain.ok().ok_or(KeyPairError::BadCertificate)?;
    let certificate = chain
        .first()
        .and_then(|c| Certificate::from_der(c))
        .ok_or(KeyPairError::BadCertificate)?;
    if library == Library::OpenSsl {
        if !certificate.is_strong(library) {
            return Err(KeyPairError::ShortKey);
        }
        if certificate.has_weak_signature() {
            return Err(KeyPairError::WeakDigest);
        }
    }

    // ring does not load these. The crates do, but do not know which digests a short key has no room for, nor what a key is limited to.
    let is_special = certificate.has_short_rsa_key() || certificate.key_kind() == KeyKind::RsaPss;
    let key = PrivateKeyDer::from_pem_slice(pem)
        .ok()
        .filter(|_| !is_special)
        .and_then(|k| provider().key_provider.load_private_key(k).ok());
    let Some(key) = key else {
        // Only OpenSSL knows other curves, though there is no use for them.
        if library == Library::GnuTls && certificate.key_kind() == KeyKind::Other {
            return Err(KeyPairError::BadKey);
        }
        return match tls_libcrypto::load_key(pem, &certificate) {
            None => Err(KeyPairError::BadKey),
            Some(None) => Err(KeyPairError::Mismatch),
            Some(Some(key)) => Ok(CertifiedKey::new(chain, key)),
        };
    };
    let public_key = key.public_key().map(|k| k.as_ref().to_vec());
    #[cfg(crypto_in_rust)]
    let public_key = public_key.or_else(|| public_key_of(pem));
    if public_key.is_none_or(|k| k != certificate.key_info()) {
        return Err(KeyPairError::Mismatch);
    }
    Ok(CertifiedKey::new(chain, key))
}

#[derive(Debug)]
struct SingleKey(Arc<CertifiedKey>);

impl ResolvesServerCert for SingleKey {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }
}

/// Sent to any server, even to one that asks for certificates of somebody else.
impl ResolvesClientCert for SingleKey {
    fn resolve(&self, _: &[&[u8]], schemes: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        self.0.key.choose_scheme(schemes)?;
        Some(self.0.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// The signature by which the peer shows that it has the key of the certificate.
pub(crate) fn verify_handshake_signature(
    message: &[u8],
    certificate: &CertificateDer<'_>,
    signature: &DigitallySignedStruct,
    tls13: bool,
    algorithms: &WebPkiSupportedAlgorithms,
) -> Result<HandshakeSignatureValid, Error> {
    let certificate = Certificate::from_der(certificate)
        .ok_or(Error::InvalidCertificate(CertificateError::BadEncoding))?;
    if !certificate.allows_digital_signature() {
        return Err(Error::InvalidCertificate(CertificateError::InvalidPurpose));
    }
    let pkcs1 = matches!(
        signature.scheme,
        SignatureScheme::RSA_PKCS1_SHA256
            | SignatureScheme::RSA_PKCS1_SHA384
            | SignatureScheme::RSA_PKCS1_SHA512
    );
    let candidates = algorithms
        .mapping
        .iter()
        .find(|(scheme, _)| *scheme == signature.scheme && !(tls13 && pkcs1))
        .map(|(_, candidates)| *candidates);
    if candidates.is_none() && !tls_libcrypto::more_schemes().contains(&signature.scheme) {
        return Err(Error::PeerMisbehaved(
            PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme,
        ));
    }
    let good = candidates.is_some_and(|c| {
        // Only up to version 1.2 is the curve independent of the scheme.
        let c = if tls13 { &c[..1] } else { c };
        certificate.verify_signature(c, message, signature.signature())
    });
    if good
        || tls_libcrypto::verify_handshake_signature(
            &certificate,
            signature.scheme,
            message,
            signature.signature(),
            tls13,
        )
    {
        Ok(HandshakeSignatureValid::assertion())
    } else {
        Err(Error::InvalidCertificate(CertificateError::BadSignature))
    }
}

/// Asks for a certificate, but leaves it to the request handler to check whether there is a good one, so that
/// the client gets an HTTP response.
#[derive(Debug)]
struct RequestCertificate {
    names: Vec<DistinguishedName>,
}

impl ClientCertVerifier for RequestCertificate {
    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &self.names
    }

    fn verify_client_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        Ok(ClientCertVerified::assertion())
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

/// What tests of TLS itself want to be otherwise
pub struct Limits {
    pub versions: Vec<&'static SupportedProtocolVersion>,
    pub provider: Arc<CryptoProvider>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            versions: rustls::DEFAULT_VERSIONS.to_vec(),
            provider: provider(),
        }
    }
}

/// The TLS side of a server.
#[derive(Clone)]
pub struct ServerTls {
    pub config: Arc<ServerConfig>,
    /// Who may sign the certificates of clients. Without it clients are not asked for any.
    pub trust: Option<Arc<TrustStore>>,
}

impl ServerTls {
    /// All arguments are in PEM format.
    pub fn new(key: &[u8], certificates: &[u8], trust: Option<&[u8]>) -> Result<Self, String> {
        Self::within(Limits::default(), key, certificates, trust)
    }

    pub(crate) fn within(
        limits: Limits,
        key: &[u8],
        certificates: &[u8],
        trust: Option<&[u8]>,
    ) -> Result<Self, String> {
        x509::available()?;
        let key = load_key_pair(key, certificates, Library::GnuTls)
            .map_err(|e| format!("GnuTLS failed to setup x509 certificate/key: {e}"))?;
        let key = SingleKey(Arc::new(key));
        let trust = match trust {
            Some(pem) => Some(Arc::new(
                TrustStore::for_clients(pem).ok_or("Bad trust certificate format.")?,
            )),
            None => None,
        };
        let builder = ServerConfig::builder_with_provider(limits.provider)
            .with_protocol_versions(&limits.versions)
            .map_err(|e| e.to_string())?;
        let builder = match &trust {
            Some(t) => builder.with_client_cert_verifier(Arc::new(RequestCertificate {
                names: t.subjects().map(DistinguishedName::in_sequence).collect(),
            })),
            None => builder.with_no_client_auth(),
        };
        let mut config = builder.with_cert_resolver(Arc::new(key));
        config.alpn_protocols = vec![b"http/1.1".to_vec(), b"http/1.0".to_vec()];
        Ok(Self {
            config: Arc::new(config),
            trust,
        })
    }

    pub fn verify_client(&self, chain: &[Certificate]) -> Result<(), VerifyError> {
        let trust = self.trust.as_ref();
        let trust = trust.ok_or_else(VerifyError::unknown_issuer)?;
        trust.verify_client(chain, now_seconds())
    }
}

/// How a server's certificate was found wanting, in curl's words.
#[derive(Debug)]
pub struct ServerCertificateError(pub String);

impl fmt::Display for ServerCertificateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ServerCertificateError {}

/// What is wrong with the certificate of the server, if a connection has failed because of that. rustls's text would be that of [`Debug`](fmt::Debug).
pub fn certificate_error(e: &Error) -> Option<String> {
    match e {
        Error::InvalidCertificate(CertificateError::Other(e)) => Some(e.0.to_string()),
        _ => None,
    }
}

/// The other side is told that it is about its certificate, and not only that something is wrong.
pub(crate) fn refuse_certificate(e: impl std::error::Error + Send + Sync + 'static) -> Error {
    CertificateError::Other(rustls::OtherError(Arc::new(e))).into()
}

/// `trust` is `None` for a client that talks to anybody.
#[derive(Debug)]
pub(crate) struct VerifyServer {
    pub trust: Option<TrustStore>,
    /// Not the name from the handshake, which rustls does not have for all that curl accepts.
    pub host: String,
}

impl VerifyServer {
    pub fn verify_at(
        &self,
        now: i64,
        end: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
    ) -> Result<ServerCertVerified, Error> {
        let Some(trust) = &self.trust else {
            return Ok(ServerCertVerified::assertion());
        };
        let error = |s| refuse_certificate(ServerCertificateError(s));
        let chain = x509::read_chain(std::iter::once(end).chain(intermediates));
        trust.verify_server(&chain, now).map_err(|e| {
            let (message, code) = e.openssl_status();
            error(format!(
                "SSL certificate OpenSSL verify result: {message} ({code})"
            ))
        })?;
        chain[0].verify_host(&self.host).map_err(error)?;
        Ok(ServerCertVerified::assertion())
    }
}

impl ServerCertVerifier for VerifyServer {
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

/// `key` and certificates, both in PEM format, are those of the client.
///
/// # Panics
///
/// If the provider supports no version of TLS that rustls has, which is a mistake in this program.
pub fn client_config(
    host: &str,
    key: Option<(&[u8], &[u8])>,
    trust: Option<TrustStore>,
    http2: bool,
) -> Result<Arc<ClientConfig>, KeyPairError> {
    client_config_within(Limits::default(), host, key, trust, http2)
}

#[expect(
    clippy::expect_used,
    clippy::unwrap_in_result,
    reason = "does not depend on the arguments"
)]
pub(crate) fn client_config_within(
    limits: Limits,
    host: &str,
    key: Option<(&[u8], &[u8])>,
    trust: Option<TrustStore>,
    http2: bool,
) -> Result<Arc<ClientConfig>, KeyPairError> {
    x509::available().map_err(|_said| KeyPairError::NoLibrary)?;
    let builder = ClientConfig::builder_with_provider(limits.provider)
        .with_protocol_versions(&limits.versions)
        .expect("the provider supports both versions of TLS")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(VerifyServer {
            trust,
            host: host.into(),
        }));
    let mut config = match key {
        Some((key, certificates)) => builder.with_client_cert_resolver(Arc::new(SingleKey(
            Arc::new(load_key_pair(key, certificates, Library::OpenSsl)?),
        ))),
        None => builder.with_no_client_auth(),
    };
    if http2 {
        config.alpn_protocols.push(b"h2".to_vec());
    }
    config.alpn_protocols.push(b"http/1.1".to_vec());
    Ok(Arc::new(config))
}

/// Whether the peer does not speak TLS at all.
pub fn is_not_tls(e: &Error) -> bool {
    matches!(e, Error::InvalidMessage(InvalidMessage::InvalidContentType))
}
