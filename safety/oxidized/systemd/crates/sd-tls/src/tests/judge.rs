//! Who decides about certificates. Ours and libcrypto are of two minds about those here, so that the verdict tells who has been asked. Ours also
//! counts how often that happens.

use rustls::Error;

use crate::provider::tests::{Pair, pem};
use crate::tls::{ServerTls, certificate_error, client_config};
use crate::x509::{TrustStore, read_chain, rust};

const ROOT: &[u8] = include_bytes!("pki/path-root.crt");
const CA: &[u8] = include_bytes!("pki/path-ca.crt");
/// The same authority again, but only for clients
const CA_OF_CLIENTS: &[u8] = include_bytes!("pki/path-ca-clients.crt");
const LEAF: &[u8] = include_bytes!("pki/path-leaf.crt");
/// Not for `a.example.com`
const WILDCARD_CA: &[u8] = include_bytes!("pki/wildcard-ca.crt");
/// For `*.example.com`
const WILDCARD_LEAF: &[u8] = include_bytes!("pki/wildcard-leaf.crt");

fn key() -> Vec<u8> {
    pem(include_bytes!("pki/client-ec.sec1"), "EC PRIVATE KEY")
}

/// What a client says about a server, by all that a program would call.
fn connect(host: &str, trust: &[u8], chain: &[u8]) -> Result<(), String> {
    let server = ServerTls::new(&key(), chain, None).unwrap();
    let client = client_config(host, None, TrustStore::from_pem(trust), false).unwrap();
    let r = Pair::with(client, server.config).exchange(|_| {});
    r.map_err(|e: Error| certificate_error(&e).unwrap())
}

fn assert_who_was_asked() {
    assert_eq!(rust::READ.get() > 0, cfg!(crypto_in_rust));
}

#[test]
fn servers_are_judged_by_libcrypto_unless_the_build_says_otherwise() {
    let result = |text: &str| Err(format!("SSL certificate OpenSSL verify result: {text}"));
    // OpenSSL takes the first authority with the right name, and ours looks for another one.
    let trust = [ROOT, CA_OF_CLIENTS].concat();
    let path = connect("localhost", &trust, &[LEAF, CA].concat());
    // Ours sees that the name includes one that is excluded.
    let wildcard = connect("b.example.com", WILDCARD_CA, WILDCARD_LEAF);
    if cfg!(crypto_in_rust) {
        assert_eq!(path, Ok(()));
        assert_eq!(wildcard, result("excluded subtree violation (48)"));
    } else {
        assert_eq!(path, result("unsuitable certificate purpose (26)"));
        assert_eq!(wildcard, Ok(()));
    }
    // Both agree.
    assert_eq!(connect("localhost", ROOT, &[LEAF, CA].concat()), Ok(()));
    assert!(connect("localhost", ROOT, LEAF).is_err());
    assert!(connect("other", ROOT, &[LEAF, CA].concat()).is_err());
    assert_who_was_asked();
}

#[test]
fn clients_are_judged_by_libcrypto_unless_the_build_says_otherwise() {
    let server = ServerTls::new(&key(), LEAF, Some(WILDCARD_CA)).unwrap();
    let identity = Some((&key()[..], WILDCARD_LEAF));
    let client = client_config("localhost", identity, None, false).unwrap();
    let mut pair = Pair::with(client, server.config.clone());
    pair.exchange(|_| {}).unwrap();
    let chain = read_chain(pair.server.peer_certificates().unwrap());
    assert_eq!(chain[0].distinguished_name().unwrap(), "CN=whatever");
    let verdict = server.verify_client(&chain).map_err(|e| e.gnutls_status());
    if cfg!(crypto_in_rust) {
        let text = "The certificate chain violates the signer's constraints. ";
        assert_eq!(verdict, Err(text));
    } else {
        assert_eq!(verdict, Ok(()));
    }
    assert_who_was_asked();
}
