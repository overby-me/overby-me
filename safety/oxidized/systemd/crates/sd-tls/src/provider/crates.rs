//! The provider of the RustCrypto project, with what it lacks: ring does all of this. It is a pre-release, which nobody has audited.

use rustls::crypto::{
    ActiveKeyExchange, CipherSuiteCommon, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::{
    Error, NamedGroup, PeerMisbehaved, SupportedCipherSuite, Tls12CipherSuite, Tls13CipherSuite,
};

pub fn provider() -> CryptoProvider {
    let mut p = rustls_rustcrypto::provider();
    p.cipher_suites = p.cipher_suites.into_iter().map(with_limit).collect();
    p.kx_groups = p.kx_groups.into_iter().map(with_check).collect();
    p
}

/// How many records may be encrypted with one key. The provider says that there is no limit, but with AES-GCM an attacker who sees
/// many of them learns something about their contents (RFC 8446, 5.5). rustls makes a new key when it is reached, or ends a
/// connection of TLS 1.2. The numbers are those that rustls has for ring.
fn limit(suite: SupportedCipherSuite) -> u64 {
    use rustls::CipherSuite as C;
    match suite.suite() {
        C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256
        | C::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256
        | C::TLS13_CHACHA20_POLY1305_SHA256 => u64::MAX,
        _ => 1 << 24,
    }
}

/// These have to live as long as the program. There are nine, and this is called once.
fn with_limit(suite: SupportedCipherSuite) -> SupportedCipherSuite {
    let common = |c: &CipherSuiteCommon| CipherSuiteCommon {
        suite: c.suite,
        hash_provider: c.hash_provider,
        confidentiality_limit: limit(suite),
    };
    match suite {
        SupportedCipherSuite::Tls12(s) => {
            SupportedCipherSuite::Tls12(Box::leak(Box::new(Tls12CipherSuite {
                common: common(&s.common),
                prf_provider: s.prf_provider,
                kx: s.kx,
                sign: s.sign,
                aead_alg: s.aead_alg,
            })))
        }
        SupportedCipherSuite::Tls13(s) => {
            SupportedCipherSuite::Tls13(Box::leak(Box::new(Tls13CipherSuite {
                common: common(&s.common),
                hkdf_provider: s.hkdf_provider,
                aead_alg: s.aead_alg,
                quic: s.quic,
            })))
        }
    }
}

fn with_check(group: &'static dyn SupportedKxGroup) -> &'static dyn SupportedKxGroup {
    Box::leak(Box::new(Checked(group)))
}

/// What the crates let pass, and the handshake has to end with. With X25519 the peer can send a point of small order, and then the
/// secret is zero whatever our key is (RFC 8446, 7.4.2). Points of the other curves must not be compressed (4.2.8.2, and RFC 8422, 5.4.1).
#[derive(Debug)]
struct Checked(&'static dyn SupportedKxGroup);

struct CheckedExchange(Box<dyn ActiveKeyExchange>);

impl SupportedKxGroup for Checked {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        Ok(Box::new(CheckedExchange(self.0.start()?)))
    }

    fn name(&self) -> NamedGroup {
        self.0.name()
    }
}

impl ActiveKeyExchange for CheckedExchange {
    fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
        const UNCOMPRESSED: u8 = 4;
        if self.group() != NamedGroup::X25519 && peer.first() != Some(&UNCOMPRESSED) {
            return Err(PeerMisbehaved::InvalidKeyShare.into());
        }
        let secret = self.0.complete(peer)?;
        // All of it, so that the time says nothing about where the first other byte is.
        if secret.secret_bytes().iter().fold(0, |a, b| a | b) == 0 {
            return Err(PeerMisbehaved::InvalidKeyShare.into());
        }
        Ok(secret)
    }

    fn pub_key(&self) -> &[u8] {
        self.0.pub_key()
    }

    fn group(&self) -> NamedGroup {
        self.0.group()
    }
}
