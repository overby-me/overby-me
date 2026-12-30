use std::io::{Read, Write};
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    CipherSuite, ClientConfig, ClientConnection, DigitallySignedStruct, Error, NamedGroup,
    ServerConfig, ServerConnection, SignatureScheme, SupportedCipherSuite,
};

use super::*;
use crate::tls::verify_handshake_signature;

/// All that this build has
pub fn providers() -> Vec<(&'static str, CryptoProvider)> {
    // That of the crates is meant to be made once: it keeps memory for good.
    static ALL: LazyLock<Vec<(&'static str, CryptoProvider)>> = LazyLock::new(|| {
        vec![
            #[cfg(not(crypto_in_rust))]
            ("ring", ring::provider()),
            ("crates", crates::provider()),
        ]
    });
    ALL.clone()
}

/// Takes any certificate, but looks at the signature of the handshake.
#[derive(Debug)]
struct OnlyTheSignature(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for OnlyTheSignature {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_handshake_signature(message, certificate, signature, false, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_handshake_signature(message, certificate, signature, true, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

/// Only one suite and one group
fn only(p: &CryptoProvider, suite: CipherSuite, group: NamedGroup) -> Arc<CryptoProvider> {
    let mut p = p.clone();
    p.cipher_suites.retain(|s| s.suite() == suite);
    p.kx_groups.retain(|g| g.name() == group);
    Arc::new(p)
}

pub(crate) struct Pair {
    pub client: ClientConnection,
    pub server: ServerConnection,
}

impl Pair {
    fn new(
        client: Arc<CryptoProvider>,
        server: Arc<CryptoProvider>,
        key: &[u8],
        certificate: &[u8],
    ) -> Self {
        let verifier = OnlyTheSignature(client.signature_verification_algorithms);
        let client = ClientConfig::builder_with_provider(client)
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        let chain = CertificateDer::pem_slice_iter(certificate)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let server = ServerConfig::builder_with_provider(server)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, PrivateKeyDer::from_pem_slice(key).unwrap())
            .unwrap();
        Self::with(Arc::new(client), Arc::new(server))
    }

    pub fn with(client: Arc<ClientConfig>, server: Arc<ServerConfig>) -> Self {
        Self {
            client: ClientConnection::new(client, "example.com".try_into().unwrap()).unwrap(),
            server: ServerConnection::new(server).unwrap(),
        }
    }

    /// Moves what is there to the other side until nothing is left. `change` sees all of it first.
    pub fn exchange(&mut self, mut change: impl FnMut(&mut Vec<u8>)) -> Result<(), Error> {
        loop {
            let (mut to_server, mut to_client) = (Vec::new(), Vec::new());
            while self.client.wants_write() {
                self.client.write_tls(&mut to_server).unwrap();
            }
            while self.server.wants_write() {
                self.server.write_tls(&mut to_client).unwrap();
            }
            if to_server.is_empty() && to_client.is_empty() {
                return Ok(());
            }
            change(&mut to_server);
            change(&mut to_client);
            let (mut s, mut c) = (&to_server[..], &to_client[..]);
            while !s.is_empty() {
                self.server.read_tls(&mut s).unwrap();
                self.server.process_new_packets()?;
            }
            while !c.is_empty() {
                self.client.read_tls(&mut c).unwrap();
                self.client.process_new_packets()?;
            }
        }
    }
}

const RSA: (&[u8], &[u8]) = (
    include_bytes!("pki/server.pkcs8"),
    include_bytes!("pki/server.crt"),
);
const EC: (&[u8], &[u8]) = (
    include_bytes!("pki/client-ec.sec1"),
    include_bytes!("pki/client-ec.crt"),
);

pub(crate) fn pem(key: &[u8], label: &str) -> Vec<u8> {
    if key.starts_with(b"-----") {
        return key.to_vec();
    }
    let text = sd_basic::hexdecoct::base64mem_full(key, Some(64));
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        text.trim_end()
    )
    .into_bytes()
}

/// Which key goes with a suite: all of TLS 1.3 take any.
fn key_for(suite: CipherSuite) -> (Vec<u8>, &'static [u8]) {
    if format!("{suite:?}").contains("ECDSA") {
        (pem(EC.0, "EC PRIVATE KEY"), EC.1)
    } else {
        (pem(RSA.0, "PRIVATE KEY"), RSA.1)
    }
}

/// Each client with each server, all suites and all groups, and data of many sizes in both directions
#[test]
fn everybody_understands_everybody() {
    let (providers, mut n) = (providers(), 0);
    for (client_name, client) in &providers {
        for (server_name, server) in &providers {
            for suite in client.cipher_suites.iter().map(SupportedCipherSuite::suite) {
                for group in client.kx_groups.iter().map(|g| g.name()) {
                    let what = format!("{client_name} {server_name} {suite:?} {group:?}");
                    let (key, certificate) = key_for(suite);
                    let mut p = Pair::new(
                        only(client, suite, group),
                        only(server, suite, group),
                        &key,
                        certificate,
                    );
                    p.exchange(|_| {}).unwrap_or_else(|e| panic!("{what}: {e}"));
                    assert!(
                        !p.client.is_handshaking() && !p.server.is_handshaking(),
                        "{what}"
                    );
                    assert_eq!(p.client.negotiated_cipher_suite().unwrap().suite(), suite);
                    assert_eq!(
                        p.server.negotiated_key_exchange_group().unwrap().name(),
                        group
                    );

                    for size in [1, 15, 16, 17, 1000, 16383, 16384] {
                        let data: Vec<u8> = (0..size).map(|i: usize| (i * 7) as u8).collect();
                        p.client.writer().write_all(&data).unwrap();
                        p.server.writer().write_all(&data).unwrap();
                        p.exchange(|_| {}).unwrap();
                        let (mut at_server, mut at_client) = (vec![0; size], vec![0; size]);
                        p.server.reader().read_exact(&mut at_server).unwrap();
                        p.client.reader().read_exact(&mut at_client).unwrap();
                        assert!(at_server == data && at_client == data, "{what} {size}");
                    }
                    n += 1;
                }
            }
        }
    }
    println!("{n} connections");
    // Nine suites and three groups
    assert_eq!(n, providers.len() * providers.len() * 27);
}

/// One bit of a record is another one.
#[test]
fn damaged_records_are_refused() {
    for (name, p) in providers() {
        for suite in p.cipher_suites.iter().map(SupportedCipherSuite::suite) {
            for bit in [0, 7, 8 * 20 + 3, 8 * 40] {
                let (key, certificate) = key_for(suite);
                let one = only(&p, suite, NamedGroup::X25519);
                let mut pair = Pair::new(one.clone(), one, &key, certificate);
                pair.exchange(|_| {}).unwrap();
                pair.client.writer().write_all(&[1; 100]).unwrap();
                // After the header of the record, which has five bytes
                let r = pair.exchange(|data| {
                    if let Some(b) = data.get_mut(5 + bit / 8) {
                        *b ^= 1 << (bit % 8);
                    }
                });
                assert_eq!(r, Err(Error::DecryptError), "{name} {suite:?} {bit}");
            }
        }
    }
}

/// A signature or a key share that is wrong ends the handshake.
#[test]
fn damaged_handshakes_are_refused() {
    for (name, p) in providers() {
        for suite in [
            CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            CipherSuite::TLS13_AES_128_GCM_SHA256,
        ] {
            let (key, certificate) = key_for(suite);
            let mut refused = 0;
            for i in 0..40 {
                let one = only(&p, suite, NamedGroup::X25519);
                let mut pair = Pair::new(one.clone(), one, &key, certificate);
                let mut flight = 0;
                // The first answer of the server, at places all over it
                let r = pair.exchange(|data| {
                    if !data.is_empty() {
                        flight += 1;
                        if flight == 2 {
                            let at = 45 + i * (data.len() - 50) / 40;
                            data[at] ^= 0x10;
                        }
                    }
                });
                refused += usize::from(r.is_err() || pair.client.is_handshaking());
            }
            // Nobody has to notice a change in the certificate, which this client does not look at, but the transcript does.
            assert_eq!(refused, 40, "{name} {suite:?}");
        }
    }
}

/// Points of small order, with which X25519 yields zero whatever the key is
#[test]
fn x25519_that_yields_zero() {
    let small = |s: &str| sd_basic::hexdecoct::unhexmem(s).unwrap();
    let points = [
        small("0000000000000000000000000000000000000000000000000000000000000000"),
        small("0100000000000000000000000000000000000000000000000000000000000000"),
        small("e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800"),
        small("5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157"),
        small("ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f"),
        small("edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f"),
        small("eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f"),
    ];
    for (name, p) in providers() {
        let x25519 = p
            .kx_groups
            .iter()
            .find(|g| g.name() == NamedGroup::X25519)
            .unwrap();
        for point in &points {
            assert!(
                x25519.start().unwrap().complete(point).is_err(),
                "{name} {point:?}"
            );
        }
        let (a, b) = (x25519.start().unwrap(), x25519.start().unwrap());
        let (public_a, public_b) = (a.pub_key().to_vec(), b.pub_key().to_vec());
        let (s, t) = (
            a.complete(&public_b).unwrap(),
            b.complete(&public_a).unwrap(),
        );
        assert_eq!(s.secret_bytes(), t.secret_bytes());
    }
}

/// From the runner of BoringSSL: CurveTest-Invalid-Compressed-*
#[test]
fn points_have_one_form() {
    for (name, p) in providers() {
        for group in &p.kx_groups {
            if group.name() == NamedGroup::X25519 {
                continue;
            }
            let start = || group.start().unwrap();
            let point = start().pub_key().to_vec();
            assert!(start().complete(&point).is_ok(), "{name} {group:?}");
            let half = 1 + (point.len() - 1) / 2;
            let odd = point.last().unwrap() & 1;
            let compressed = [&[2 + odd], &point[1..half]].concat();
            let hybrid = [&[6 + odd], &point[1..]].concat();
            let compact = [&[5], &point[1..half]].concat();
            for point in [compressed, hybrid, compact, vec![0], vec![]] {
                assert!(start().complete(&point).is_err(), "{name} {group:?}");
            }
        }
    }
}

/// How many records one key is good for
#[test]
fn limits() {
    let limit = |s: &SupportedCipherSuite| match s {
        SupportedCipherSuite::Tls12(s) => s.common.confidentiality_limit,
        SupportedCipherSuite::Tls13(s) => s.common.confidentiality_limit,
    };
    for (name, p) in providers() {
        for s in &p.cipher_suites {
            let chacha = format!("{:?}", s.suite()).contains("CHACHA");
            assert_eq!(limit(s) == u64::MAX, chacha, "{name} {s:?}");
            assert!(chacha || limit(s) <= 1 << 24, "{name} {s:?}");
        }
    }
}
