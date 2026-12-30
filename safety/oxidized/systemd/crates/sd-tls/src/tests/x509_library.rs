use rustls::pki_types::pem::PemObject;

use super::*;

macro_rules! pem {
    ($name:literal) => {
        include_bytes!(concat!("pki/", $name, ".crt"))
    };
}

/// In the year 2030
const NOW: i64 = 1_900_000_000;

fn der(pem: &[u8]) -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(pem).unwrap()
}

fn certificate(pem: &[u8]) -> Certificate {
    available().unwrap();
    Certificate::from_der(&der(pem)).unwrap()
}

fn chain(pems: &[&[u8]]) -> Vec<Certificate> {
    pems.iter().map(|p| certificate(p)).collect()
}

/// The verdict about a client, in the words of GnuTLS
#[test]
fn clients() {
    let ca = TrustStore::for_clients(pem!("ca")).unwrap();
    let verify = |c: &[&[u8]]| {
        ca.verify_client(&chain(c), NOW)
            .map_err(|e| e.gnutls_status())
    };
    let good = |c: &[&[u8]]| assert_eq!(verify(c), Ok(()));
    good(&[pem!("client")]);
    good(&[pem!("client-ec")]);
    good(&[pem!("client-ed25519")]);
    good(&[pem!("below"), pem!("intermediate")]);
    good(&[pem!("below"), pem!("other-ca"), pem!("intermediate")]);
    good(&[pem!("names-good"), pem!("names")]);
    // It does not matter what a client is a server for.
    good(&[pem!("server")]);

    let bad = |c: &[&[u8]], text| assert_eq!(verify(c), Err(text));
    let unknown = "The certificate issuer is unknown. ";
    let constraints = "The certificate chain violates the signer's constraints. ";
    bad(&[], unknown);
    bad(&[pem!("below")], unknown);
    bad(&[pem!("client-other"), pem!("other-ca")], unknown);
    bad(&[pem!("self")], unknown);
    bad(
        &[pem!("client-expired")],
        "The certificate chain uses expired certificate. ",
    );
    bad(
        &[pem!("client-future")],
        "The certificate chain uses not yet valid certificate. ",
    );
    bad(
        &[pem!("client-critical")],
        "The certificate contains an unknown critical extension. ",
    );
    bad(
        &[pem!("below2"), pem!("intermediate2"), pem!("intermediate")],
        constraints,
    );
    bad(
        &[pem!("below-not-a-ca"), pem!("not-a-ca")],
        "The certificate issuer is not a CA. ",
    );
    bad(&[pem!("names-bad"), pem!("names")], constraints);
    bad(&[pem!("names-bad-ip"), pem!("names")], constraints);

    let nobody = TrustStore::empty().verify_client(&chain(&[pem!("client")]), NOW);
    assert_eq!(nobody.unwrap_err().gnutls_status(), unknown);
}

#[test]
fn servers() {
    let verify = |trust: &[u8], c: &[&[u8]]| {
        let trust = TrustStore::from_pem(trust).unwrap();
        trust
            .verify_server(&chain(c), NOW)
            .map_err(|e| e.openssl_status().1)
    };
    assert_eq!(verify(pem!("ca"), &[pem!("server")]), Ok(()));
    assert_eq!(verify(pem!("ca"), &[pem!("server-clientauth")]), Err(26));
    // Whoever is trusted by name does not need an issuer, and an intermediate CA is as good as a root.
    assert_eq!(verify(pem!("pinned"), &[pem!("pinned")]), Ok(()));
    assert_eq!(verify(pem!("intermediate"), &[pem!("below")]), Ok(()));
    assert_eq!(verify(pem!("pinned"), &[pem!("pinned-leaf")]), Err(79));
    // 1024 bits are enough for a client, but not here.
    let short = chain(&[pem!("self-rsa1024")]);
    let trust = TrustStore::from_pem(pem!("self-rsa1024")).unwrap();
    let e = trust.verify_server(&short, NOW).unwrap_err();
    assert_eq!(e.openssl_status(), ("EE certificate key too weak", 66));
    assert_eq!(trust.verify_client(&short, NOW), Ok(()));
}

#[test]
fn hosts() {
    let check = |pem: &[u8], host| certificate(pem).verify_host(host);
    let bad = |pem: &[u8], host, message: &str| assert_eq!(check(pem, host).unwrap_err(), message);
    for host in ["localhost", "LOCALHOST", "localhost."] {
        assert_eq!(check(pem!("server"), host), Ok(()));
    }
    for host in ["localhost", "127.0.0.1", "a.example.org", "a.example.org."] {
        assert_eq!(check(pem!("server-san"), host), Ok(()));
    }
    for (host, kind) in [
        ("whatever", "hostname"),
        (".example.org", "hostname"),
        ("a.b.example.org", "hostname"),
        ("127.0.0.2", "IPv4 address"),
        ("::1", "IPv6 address"),
    ] {
        bad(
            pem!("server-san"),
            host,
            &format!("SSL: no alternative certificate subject name matches target {kind} '{host}'"),
        );
    }
    // curl takes these, and OpenSSL does not: an address that is only the common name, and a name with a dot in the end
    bad(
        pem!("address"),
        "127.0.0.1",
        "SSL certificate OpenSSL verify result: IP address mismatch (64)",
    );
    bad(
        pem!("dot"),
        "dot.example.org",
        "SSL certificate OpenSSL verify result: hostname mismatch (62)",
    );
}

#[test]
fn files_of_certificates() {
    let subjects = |t: &TrustStore| t.subjects().map(<[u8]>::len).collect::<Vec<_>>();
    let two = [pem!("ca"), &pem!("root")[..]].concat();
    assert_eq!(subjects(&TrustStore::from_pem(&two).unwrap()).len(), 2);
    assert_eq!(subjects(&TrustStore::empty()), []);
    assert!(TrustStore::from_pem(b"").is_none());
    // One that cannot be read spoils all.
    let broken = b"-----BEGIN CERTIFICATE-----\nMAA=\n-----END CERTIFICATE-----\n";
    let broken = [pem!("ca"), &broken[..]].concat();
    assert!(TrustStore::from_pem(&broken).is_none());
    assert!(TrustStore::for_clients(&broken).is_none());
    // Such notes are for OpenSSL. This one says that the authority is not for servers.
    let notes = TrustStore::from_pem(pem!("ca-with-notes")).unwrap();
    let r = notes.verify_server(&chain(&[pem!("server")]), NOW);
    assert_eq!(r.unwrap_err().openssl_status().1, 28);
    assert!(TrustStore::for_clients(pem!("ca-with-notes")).is_none());
}

#[test]
fn keys() {
    let kind = |pem: &[u8]| certificate(pem).key_kind();
    assert_eq!(kind(pem!("server")), KeyKind::Rsa);
    assert_eq!(kind(pem!("client-ec")), KeyKind::P256);
    assert_eq!(kind(pem!("self-p521")), KeyKind::P521);
    assert_eq!(kind(pem!("self-ed448")), KeyKind::Ed448);
    assert_eq!(kind(pem!("self-pss")), KeyKind::RsaPss);
    let short = certificate(pem!("self-rsa1024"));
    assert!(short.has_short_rsa_key() && !short.is_strong(Library::OpenSsl));
    assert!(short.is_strong(Library::GnuTls));
    let c = certificate(pem!("server"));
    assert!(!c.has_short_rsa_key() && c.is_strong(Library::OpenSsl) && !c.has_weak_signature());
    assert!(c.allows_digital_signature());
}

/// Ours reads the same out of them.
#[test]
fn certificates_are_read_like_ours() {
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/src/tests/pki");
    let mut n = 0;
    for entry in std::fs::read_dir(directory).unwrap() {
        let pem = std::fs::read(entry.unwrap().path()).unwrap();
        let Ok(der) = CertificateDer::from_pem_slice(&pem) else {
            continue;
        };
        let theirs = Certificate::from_der(&der).unwrap();
        let ours = crate::x509::rust::Certificate::from_der(&der).unwrap();
        assert_eq!(theirs.distinguished_name(), ours.distinguished_name());
        assert_eq!(theirs.key_info(), ours.key_info());
        assert_eq!(theirs.key_kind(), ours.key_kind());
        assert_eq!(theirs.has_weak_signature(), ours.has_weak_signature());
        n += 1;
    }
    assert!(n > 40);
}

#[test]
fn garbage_does_not_panic() {
    let der = der(pem!("server-san"));
    let whole = [&der[..], b"x"].concat();
    assert!(Certificate::from_der(&whole).is_none());
    for i in 0..der.len() {
        assert!(Certificate::from_der(&der[..i]).is_none());
        for flip in [1, 0x20, 0x80, 0xff] {
            let mut d = der.to_vec();
            d[i] ^= flip;
            if let Some(c) = Certificate::from_der(&d) {
                let _ = c.distinguished_name();
                let _ = c.verify_host("localhost");
                let _ = c.allows_digital_signature();
                let _ = c.has_weak_signature();
                let trust = TrustStore::from_pem(pem!("ca")).unwrap();
                assert!(trust.verify_server(&[c], NOW).is_err());
            }
        }
    }
    // One that cannot be read makes all of them worthless.
    let broken = CertificateDer::from(der[..100].to_vec());
    assert_eq!(read_chain([&der, &der]).len(), 2);
    assert!(read_chain([&der, &broken]).is_empty());
}
