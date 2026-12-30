//! libcrypto judges chains of certificates, as it does for the programs in C: with the settings of libcurl for clients, and for servers with
//! those that come closest to what libmicrohttpd asks of GnuTLS. Nothing is decided here, but for who a host is, where curl has rules of
//! its own and libcrypto has to agree.

use std::net::IpAddr;

use rustls::pki_types::{CertificateDer, SignatureVerificationAlgorithm};
use sd_shared::crypto_util::X509;
use sd_shared::crypto_util::chain::{
    AlternativeName, CertificateKey, ChainError, Settings, Store, chain_error,
    dlopen_libcrypto_for_chains,
};

use super::names::{self, Matched};
use super::{KeyKind, Library};

const X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT_LOCALLY: i32 = 20;
const X509_V_ERR_HOSTNAME_MISMATCH: i32 = 62;
const X509_V_ERR_IP_ADDRESS_MISMATCH: i32 = 64;

/// libssl's default since OpenSSL 3.2: keys and signatures have to be worth 112 bits, as RSA with 2048 bits and SHA-224 are.
const SECURITY_LEVEL_OF_CLIENTS: i32 = 2;
/// 80 bits, as RSA with 1024 bits is. GnuTLS has the profile LOW for `NORMAL`.
const SECURITY_LEVEL_OF_SERVERS: i32 = 1;
/// Together with the first and the last certificate these are the 16 that GnuTLS allows.
const DEPTH_OF_SERVERS: i32 = 14;

/// An error message if there is no libcrypto. Then no connection may come about.
pub fn available() -> Result<(), String> {
    dlopen_libcrypto_for_chains().map_err(|_logged| {
        "Certificates cannot be checked, since neither libcrypto.so.4 nor libcrypto.so.3 can be loaded"
            .into()
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyError(ChainError);

impl VerifyError {
    pub fn unknown_issuer() -> Self {
        Self(chain_error(X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT_LOCALLY))
    }

    /// `X509_verify_cert_error_string()`, and the number of the error
    pub fn openssl_status(&self) -> (&str, i32) {
        (&self.0.text, self.0.code)
    }

    /// What `gnutls_certificate_verification_status_print()` would say about the same
    pub fn gnutls_status(&self) -> &'static str {
        match self.0.code {
            7 => "The signature in the certificate is invalid. ",
            9 => "The certificate chain uses not yet valid certificate. ",
            10 => "The certificate chain uses expired certificate. ",
            79 => "The certificate issuer is not a CA. ",
            25 | 32 | 47..=53 => "The certificate chain violates the signer's constraints. ",
            34 => "The certificate contains an unknown critical extension. ",
            66..=68 => "The certificate chain uses insecure algorithm. ",
            _ => "The certificate issuer is unknown. ",
        }
    }
}

#[derive(Debug)]
pub struct Certificate {
    certificate: X509,
    key: CertificateKey,
}

/// What the other side has sent, its own certificate first. Empty if there is one among them that libcrypto cannot read: libssl and GnuTLS end the
/// connection then.
pub fn read_chain<'a>(
    certificates: impl IntoIterator<Item = &'a CertificateDer<'a>>,
) -> Vec<Certificate> {
    let certificates = certificates.into_iter().map(|c| Certificate::from_der(c));
    certificates.collect::<Option<_>>().unwrap_or_default()
}

impl Certificate {
    pub fn from_der(der: &[u8]) -> Option<Self> {
        let certificate = X509::from_peer(der).ok()?;
        let key = certificate.key().ok()?;
        Some(Self { certificate, key })
    }

    pub fn key_kind(&self) -> KeyKind {
        KeyKind::of(&self.key.algorithm)
    }

    pub fn key_info(&self) -> &[u8] {
        &self.key.info
    }

    /// Whether `library` would take the key for a connection of its own.
    pub fn is_strong(&self, library: Library) -> bool {
        self.certificate.key_strength() >= strength(library)
    }

    /// Whether it has an RSA key that is shorter than what ring takes.
    pub fn has_short_rsa_key(&self) -> bool {
        self.key_kind() == KeyKind::Rsa && self.certificate.key_strength() < 112
    }

    /// Whether its signature is not worth anything, that of somebody who signs for himself aside.
    pub fn has_weak_signature(&self) -> bool {
        !self.certificate.is_self_signed()
            && self.certificate.signature_strength() < strength(Library::OpenSsl)
    }

    /// Whether the key is there for handshakes, and not only for certificates.
    pub fn allows_digital_signature(&self) -> bool {
        self.certificate.allows_digital_signature()
    }

    /// The algorithms that `message` can have been signed with, given the key.
    pub fn verify_signature(
        &self,
        algorithms: &[&'static dyn SignatureVerificationAlgorithm],
        message: &[u8],
        signature: &[u8],
    ) -> bool {
        super::verify_signature(
            &self.key.algorithm,
            &self.key.bits,
            algorithms,
            message,
            signature,
        )
    }

    /// `gnutls_x509_crt_get_dn()`. `None` if there is no name, or none that can be written down. Whose it is has to be decided before.
    pub fn distinguished_name(&self) -> Option<String> {
        names::distinguished_name(&names::from_der(&self.certificate.subject_name().ok()?)?)
    }

    /// What curl's `ossl_verifyhost()` says about the server that `host` should be. `X509_check_host()` or `X509_check_ip()` has to agree.
    pub fn verify_host(&self, host: &str) -> Result<(), String> {
        let all = self.certificate.alternative_names();
        let dns = all.iter().filter_map(|n| match n {
            AlternativeName::Dns(d) => Some(&d[..]),
            AlternativeName::Ip(_) => None,
        });
        let ip = all.iter().filter_map(|n| match n {
            AlternativeName::Ip(a) => Some(&a[..]),
            AlternativeName::Dns(_) => None,
        });
        let common = self.certificate.common_name();
        let common = common.map(|c| String::from_utf8_lossy(&c).into_owned());
        let matched = names::verify_host(dns, ip, common, host)?;
        let (agrees, code) = match host.parse::<IpAddr>() {
            Ok(a) => (self.certificate.check_ip(a), X509_V_ERR_IP_ADDRESS_MISMATCH),
            // curl does not mind a dot at the end on either side.
            Err(_) => (
                self.certificate.check_host(
                    host.strip_suffix('.').unwrap_or(host),
                    matched == Matched::Common,
                ),
                X509_V_ERR_HOSTNAME_MISMATCH,
            ),
        };
        if agrees {
            return Ok(());
        }
        let ChainError { code, text } = chain_error(code);
        Err(format!(
            "SSL certificate OpenSSL verify result: {text} ({code})"
        ))
    }
}

/// The bits of the security levels above
fn strength(library: Library) -> i32 {
    match library {
        Library::GnuTls => 80,
        Library::OpenSsl => 112,
    }
}

/// What is trusted, usually one certificate authority. `None` trusts nobody.
#[derive(Debug, Default)]
pub struct TrustStore(Option<Store>);

impl TrustStore {
    /// What a client trusts. `None` if there is no certificate in PEM format, or one that cannot be read.
    pub fn from_pem(pem: &[u8]) -> Option<Self> {
        Self::read(pem, true)
    }

    /// Likewise for a server
    pub fn for_clients(pem: &[u8]) -> Option<Self> {
        Self::read(pem, false)
    }

    fn read(pem: &[u8], notes: bool) -> Option<Self> {
        let mut store = Store::new().ok()?;
        store.add_pem(pem, notes).ok()?;
        (!store.is_empty()).then_some(Self(Some(store)))
    }

    pub fn empty() -> Self {
        Self::default()
    }

    /// The names, for a server to tell which certificates it would like to see.
    pub fn subjects(&self) -> impl Iterator<Item = &[u8]> {
        let all = self.0.iter().flat_map(|s| s.subjects());
        all.map(|s| names::contents(s))
    }

    /// The alternative names of the first certificate. What is not there may be in the common name, where nobody would look for constraints.
    fn names(chain: &[Certificate]) -> Vec<AlternativeName> {
        let first = chain.first();
        first.map_or(Vec::new(), |c| c.certificate.alternative_names())
    }

    fn verify(&self, chain: &[Certificate], s: &Settings) -> Result<(), VerifyError> {
        let chain: Vec<_> = chain.iter().map(|c| &c.certificate).collect();
        let verified = match &self.0 {
            Some(store) => store.verify(&chain, s),
            None => Store::new()
                .map_err(|_logged| chain_error(X509_V_ERR_UNABLE_TO_GET_ISSUER_CERT_LOCALLY))
                .and_then(|store| store.verify(&chain, s)),
        };
        verified.map_err(VerifyError)
    }

    /// Whether libcurl would talk to a server with these certificates, whoever it is.
    pub fn verify_server(&self, chain: &[Certificate], now: i64) -> Result<(), VerifyError> {
        let s = Settings {
            defaults: Some(c"ssl_server"),
            security_level: SECURITY_LEVEL_OF_CLIENTS,
            depth: None,
            partial_chain: true,
            common_name: Self::names(chain).is_empty(),
            now,
        };
        self.verify(chain, &s)
    }

    /// Whether libmicrohttpd would know a client with these certificates. It never asks what they are for.
    pub fn verify_client(&self, chain: &[Certificate], now: i64) -> Result<(), VerifyError> {
        // As GnuTLS does it, also if there is an address
        let mut names = Self::names(chain).into_iter();
        let s = Settings {
            defaults: None,
            security_level: SECURITY_LEVEL_OF_SERVERS,
            depth: Some(DEPTH_OF_SERVERS),
            partial_chain: true,
            common_name: !names.any(|n| matches!(n, AlternativeName::Dns(_))),
            now,
        };
        self.verify(chain, &s)
    }
}

#[cfg(test)]
#[path = "../tests/x509_library.rs"]
mod tests;
