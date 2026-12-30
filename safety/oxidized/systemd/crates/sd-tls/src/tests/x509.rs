//! Certificates made with OpenSSL, which are valid for a hundred years unless the name says otherwise. The
//! verdicts are those of `openssl verify`, the names those of `gnutls_x509_crt_get_dn()`.

use super::*;
use crate::provider::tests::providers;

#[path = "c_tables.rs"]
mod c_tables;

macro_rules! pem {
    ($name:literal) => {
        include_bytes!(concat!("pki/", $name, ".crt"))
    };
}

/// In the year 2030
const NOW: i64 = 1_900_000_000;

fn certificates(pem: &[u8]) -> Vec<Certificate> {
    TrustStore::from_pem(pem).unwrap().0
}

fn verify(trust: &[u8], chain: &[&[u8]], purpose: Option<&[u8]>) -> Result<(), VerifyError> {
    let chain: Vec<_> = chain.iter().flat_map(|c| certificates(c)).collect();
    with_all(&TrustStore::from_pem(trust).unwrap(), &chain, purpose)
}

/// With each of the providers, who have to agree
fn with_all(
    trust: &TrustStore,
    chain: &[Certificate],
    purpose: Option<&[u8]>,
) -> Result<(), VerifyError> {
    let results: Vec<_> = providers()
        .iter()
        .map(|(_, p)| trust.verify(chain, purpose, NOW, &p.signature_verification_algorithms))
        .collect();
    assert!(results.windows(2).all(|r| r[0] == r[1]), "{results:?}");
    results[0]
}

#[test]
fn chains() {
    use VerifyError as E;
    let ca = pem!("ca");
    let good = |chain: &[&[u8]]| assert_eq!(verify(ca, chain, None), Ok(()));
    good(&[pem!("client")]);
    good(&[pem!("client-ec")]);
    good(&[pem!("client-ed25519")]);
    good(&[pem!("below"), pem!("intermediate")]);
    // The order does not matter, except for the first one, and neither does what does not belong there.
    good(&[
        pem!("below"),
        pem!("other-ca"),
        pem!("client-other"),
        pem!("intermediate"),
        ca,
    ]);
    good(&[pem!("names-good"), pem!("names")]);
    good(&[pem!("not-a-ca")]);

    let bad = |chain: &[&[u8]], e| assert_eq!(verify(ca, chain, None), Err(e));
    bad(&[], E::Malformed);
    bad(&[pem!("below")], E::UnknownIssuer);
    // Its issuer has the name of ours, but another key.
    bad(&[pem!("client-other")], E::UnknownIssuer);
    bad(
        &[pem!("client-other"), pem!("other-ca")],
        E::SelfSignedInChain,
    );
    bad(&[pem!("self")], E::SelfSigned);
    bad(&[pem!("client-expired")], E::Expired);
    bad(&[pem!("client-future")], E::NotYetValid);
    bad(&[pem!("client-critical")], E::UnknownCriticalExtension);
    bad(
        &[pem!("below2"), pem!("intermediate2"), pem!("intermediate")],
        E::PathLength,
    );
    bad(&[pem!("below-not-a-ca"), pem!("not-a-ca")], E::NotACa);
    bad(&[pem!("names-bad"), pem!("names")], E::NameConstraints);
    bad(&[pem!("names-bad-ip"), pem!("names")], E::ExcludedName);
}

#[test]
fn trust_in_something_else_than_a_ca() {
    // Whoever is trusted by name does not need an issuer.
    assert_eq!(verify(pem!("client"), &[pem!("client")], None), Ok(()));
    assert_eq!(verify(pem!("self"), &[pem!("self")], None), Ok(()));
    assert_eq!(
        verify(pem!("client"), &[pem!("client-ec")], None),
        Err(VerifyError::UnknownIssuer)
    );
    // An intermediate CA is as good as a root.
    assert_eq!(verify(pem!("intermediate"), &[pem!("below")], None), Ok(()));
    // Certificates of version 1 cannot say that they are a CA.
    assert_eq!(verify(pem!("v1ca"), &[pem!("v1")], None), Ok(()));
    assert_eq!(
        verify(pem!("not-a-ca"), &[pem!("below-not-a-ca")], None),
        Err(VerifyError::NotACa)
    );
}

#[test]
fn tampered() {
    let mut chain = certificates(pem!("client"));
    let last = chain[0].tbs.len() - 1;
    chain[0].tbs[last] ^= 1;
    let r = with_all(&TrustStore::from_pem(pem!("ca")).unwrap(), &chain, None);
    assert_eq!(r, Err(VerifyError::BadSignature));
}

#[test]
fn purpose() {
    let server = |c: &[u8]| verify(pem!("ca"), &[c], Some(OID_SERVER_AUTH));
    assert_eq!(server(pem!("server")), Ok(()));
    assert_eq!(server(pem!("server-san")), Ok(()));
    assert_eq!(server(pem!("server-clientauth")), Err(VerifyError::Purpose));
}

#[test]
fn hosts() {
    let check = |pem: &[u8], host| certificates(pem)[0].verify_host(host);
    let bad = |pem: &[u8], host, message: &str| assert_eq!(check(pem, host).unwrap_err(), message);

    // Only the common name
    assert_eq!(check(pem!("server"), "localhost"), Ok(()));
    assert_eq!(check(pem!("server"), "LOCALHOST"), Ok(()));
    bad(
        pem!("server"),
        "127.0.0.1",
        "SSL: certificate subject name 'localhost' does not match target hostname '127.0.0.1'",
    );

    // Alternative names, which make the common name meaningless
    for host in ["localhost", "127.0.0.1", "a.example.org"] {
        assert_eq!(check(pem!("server-san"), host), Ok(()));
    }
    for (host, kind) in [
        ("whatever", "hostname"),
        ("example.org", "hostname"),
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
    assert!(check(pem!("server-san-wrong"), "localhost").is_err());
}

#[test]
fn distinguished_names() {
    let name = |pem| certificates(pem)[0].distinguished_name().unwrap();
    assert_eq!(
        name(pem!("client")),
        r"C=CZ,L=Brno,O=Foo\, Inc.,OU=Bar,CN=Test Client"
    );
    assert_eq!(
        name(pem!("dn")),
        r#"DC=org,DC=example,UID=u1,EMAIL=a@b.c,serialNumber=7,O=\ sp #x\, \"q\" \<a\>\;b\\=c\ ,OU=multi+CN=Größe"#
    );
    // Unknown attributes, and values of the wrong type
    let attribute = |oid: &[u8], tag, value: &[u8]| {
        let whole = [&[tag, value.len() as u8][..], value].concat();
        attribute_to_string(&Attribute {
            oid: oid.to_vec(),
            tag,
            value: value.to_vec(),
            whole,
        })
    };
    assert_eq!(
        attribute(&[0x2a, 3, 4], UTF8_STRING, b"odd").unwrap(),
        "1.2.3.4=#0c036f6464"
    );
    assert_eq!(
        attribute(&[0x55, 4, 6], UTF8_STRING, b"CZ").unwrap(),
        "C=#0c02435a"
    );
    assert_eq!(
        attribute(OID_COMMON_NAME, BMP_STRING, &[0, b'A', 0x20, 0xac]).unwrap(),
        "CN=A€"
    );
    assert_eq!(attribute(OID_COMMON_NAME, UTF8_STRING, b""), None);
}

#[test]
fn times() {
    let time = |tag, s: &str| {
        parse_time(&Value {
            tag,
            content: s.as_bytes(),
            whole: &[],
        })
    };
    assert_eq!(time(UTC_TIME, "700101000000Z"), Some(0));
    assert_eq!(time(UTC_TIME, "491231235959Z"), Some(2_524_607_999));
    assert_eq!(time(UTC_TIME, "500101000000Z"), Some(-631_152_000));
    assert_eq!(
        time(GENERALIZED_TIME, "20240229120000Z"),
        Some(1_709_208_000)
    );
    assert_eq!(
        time(GENERALIZED_TIME, "99991231235959Z"),
        Some(253_402_300_799)
    );
    for bad in [
        "701301000000Z",
        "700101000000",
        "7001010000Z",
        "70010100000xZ",
        "700100000000Z",
    ] {
        assert_eq!(time(UTC_TIME, bad), None, "{bad}");
    }
}

#[test]
fn garbage_does_not_panic() {
    let der = certificates(pem!("server-san")).remove(0).der;
    for i in 0..der.len() {
        assert!(Certificate::from_der(&der[..i], Library::GnuTls).is_none());
        for flip in [1, 0x20, 0x80, 0xff] {
            let mut d = der.clone();
            d[i] ^= flip;
            if let Some(c) = Certificate::from_der(&d, Library::GnuTls) {
                let _ = c.distinguished_name();
                let _ = c.verify_host("localhost");
            }
        }
    }
}

/// Without looking at signatures: a second copy of an extension makes it unreadable.
#[test]
fn duplicate_extensions() {
    fn wrap(tag: u8, content: &[u8]) -> Vec<u8> {
        let n = content.len();
        let mut v = vec![tag, 0x82, (n >> 8) as u8, n as u8];
        v.extend_from_slice(content);
        v
    }
    /// The certificate with its extensions, each as often as `n` says.
    fn rebuild(der: &[u8], n: usize) -> Vec<u8> {
        let mut outer = Der(Der(der).expect(SEQUENCE).unwrap().content);
        let mut tbs = Vec::new();
        for v in Der(outer.expect(SEQUENCE).unwrap().content) {
            let v = v.unwrap();
            if v.tag == 0xa3 {
                let extensions = Der(v.content).expect(SEQUENCE).unwrap().content;
                tbs.extend(wrap(0xa3, &wrap(SEQUENCE, &extensions.repeat(n))));
            } else {
                tbs.extend_from_slice(v.whole);
            }
        }
        let mut all = wrap(SEQUENCE, &tbs);
        all.extend_from_slice(outer.0);
        wrap(SEQUENCE, &all)
    }

    let der = &certificates(include_bytes!("pki/ca.crt"))[0].der;
    assert!(Certificate::from_der(&rebuild(der, 1), Library::GnuTls).is_some());
    let lenient = Certificate::from_der(&rebuild(der, 2), Library::OpenSsl).unwrap();
    assert!(lenient.ambiguous);
    assert!(Certificate::from_der(&rebuild(der, 2), Library::GnuTls).is_none());
}

/// The verdicts are those of `openssl verify -partial_chain -purpose sslserver`, and without a purpose those of
/// `certtool --verify`.
#[test]
fn trusted_certificates_count_as_they_are() {
    use VerifyError as E;
    // A copy without the constraints, which anybody can make, does not lift them.
    let mut altered = certificates(pem!("names-root-altered"));
    altered[0].signature[8] ^= 1;
    let chain = [certificates(pem!("names-leaf")), altered].concat();
    for purpose in [None, Some(OID_SERVER_AUTH)] {
        let r = with_all(
            &TrustStore::from_pem(pem!("names-root")).unwrap(),
            &chain,
            purpose,
        );
        assert_eq!(r, Err(E::NameConstraints));
    }

    // Whoever is trusted as one host cannot say that it is another one, neither with a new certificate for the same
    // key nor by signing one.
    let server = |chain: &[&[u8]]| verify(pem!("pinned"), chain, Some(OID_SERVER_AUTH));
    assert_eq!(server(&[pem!("pinned")]), Ok(()));
    assert!(server(&[pem!("pinned-altered")]).is_err());
    assert_eq!(server(&[pem!("pinned-leaf")]), Err(E::NotACa));
    // GnuTLS takes it for a CA.
    assert_eq!(verify(pem!("pinned"), &[pem!("pinned-leaf")], None), Ok(()));
}

#[test]
fn purpose_of_a_ca() {
    let chain = [pem!("eku-leaf"), &pem!("eku-ca")[..]];
    // A CA for clients only
    assert_eq!(
        verify(pem!("root"), &chain, Some(OID_SERVER_AUTH)),
        Err(VerifyError::Purpose)
    );
    assert_eq!(
        verify(pem!("eku-ca"), &chain[..1], Some(OID_SERVER_AUTH)),
        Err(VerifyError::Purpose)
    );
    assert_eq!(verify(pem!("root"), &chain, None), Ok(()));
}

/// The certificates of a client have room for this in 64 KiB, and it does not take a good one to send them. With
/// several CAs that have signed each other it would be a minute.
#[test]
fn work_is_bounded() {
    let mut chain = certificates(pem!("eku-leaf"));
    chain.extend(certificates(pem!("eku-ca")));
    let name = |c: u8| GeneralName::Dns(vec![c]);
    chain[0].alternative_names = vec![name(b'a'); 10_000];
    let store = TrustStore::from_pem(pem!("root")).unwrap();
    for (n, expected) in [(100, Ok(())), (6_000, Err(VerifyError::UnknownIssuer))] {
        chain[1].name_constraints = Some(NameConstraints {
            permitted: Vec::new(),
            excluded: vec![name(b'b'); n],
        });
        assert_eq!(with_all(&store, &chain, None), expected);
    }
}

/// A server can send what it wants, and so can a client.
#[test]
#[ignore = "takes long"]
fn fuzz_x509() {
    let seeds: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src/tests/pki"))
        .unwrap()
        .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
        .filter_map(|pem| Some(TrustStore::from_pem(&pem)?.0))
        .flatten()
        .map(|certificate| certificate.der)
        .collect();
    let trust = TrustStore::from_pem(pem!("ca")).unwrap();
    fuzz_harness::Target::without_corpus("fuzz-x509")
        .seeds(seeds)
        .run(|data| {
            let _ = TrustStore::from_pem(data);
            for library in [Library::GnuTls, Library::OpenSsl] {
                let Some(certificate) = Certificate::from_der(data, library) else {
                    continue;
                };
                let _ = certificate.distinguished_name();
                let _ = certificate.common_name();
                let _ = certificate.verify_host("example.com");
                let _ = certificate.verify_host("192.0.2.1");
                let _ = certificate.allows_digital_signature();
                let _ = with_all(&trust, &[certificate], None);
            }
        });
}

/// The verdicts of `openssl verify -purpose sslserver` and `certtool --verify`.
#[test]
fn other_purposes() {
    let any: &[u8] = &[0x55, 0x1d, 0x25, 0];
    let client: &[u8] = &[0x2b, 6, 1, 5, 5, 7, 3, 2];
    let [microsoft, netscape] = OIDS_SERVER_GATED;
    let store = TrustStore::from_pem(pem!("root")).unwrap();
    let mut chain = certificates(pem!("eku-leaf"));
    chain.extend(certificates(pem!("eku-ca")));
    let bad = Err(VerifyError::Purpose);
    for (ca, end, expected) in [
        (None, vec![client, OID_SERVER_AUTH], Ok(())),
        (None, vec![any], bad),
        (None, vec![client, any], bad),
        (None, vec![microsoft], Ok(())),
        (None, vec![netscape], Ok(())),
        (Some(any), vec![OID_SERVER_AUTH], bad),
        (Some(microsoft), vec![OID_SERVER_AUTH], Ok(())),
    ] {
        chain[0].purposes = Some(end.iter().map(|p| p.to_vec()).collect());
        chain[1].purposes = ca.map(|p| vec![p.to_vec()]);
        let verify = |purpose| with_all(&store, &chain, purpose);
        assert_eq!(verify(Some(OID_SERVER_AUTH)), expected, "{ca:?} {end:?}");
        assert_eq!(verify(None), Ok(()));
    }
}

/// Likewise
#[test]
fn constraints_of_addresses() {
    let store = TrustStore::from_pem(pem!("root")).unwrap();
    let mut chain = certificates(pem!("eku-leaf"));
    chain.extend(certificates(pem!("eku-ca")));
    chain[1].purposes = None;
    let dns = chain[0].alternative_names.clone();
    let address = GeneralName::Ip(vec![127, 0, 0, 1]);
    let local: &[u8] = &[127, 0, 0, 0, 255, 0, 0, 0];
    let other: &[u8] = &[10, 0, 0, 0, 255, 0, 0, 0];
    let (short, v6): (&[u8], &[u8]) = (&local[..5], &[0; 32]);

    // Permitted, excluded, and whether an address and a name are fine: with OpenSSL, and with GnuTLS
    for (permitted, excluded, openssl, gnutls) in [
        (vec![], vec![other], [true, true], [true, true]),
        (vec![], vec![local], [false, true], [false, true]),
        (vec![], vec![short], [false, true], [false, false]),
        (vec![], vec![&[]], [false, true], [false, false]),
        (vec![], vec![v6], [true, true], [true, true]),
        (vec![local], vec![], [true, true], [true, true]),
        (vec![other, local], vec![], [true, true], [true, true]),
        (vec![v6], vec![], [false, true], [false, true]),
        (vec![short], vec![], [false, true], [false, false]),
        (vec![short, local], vec![], [false, true], [false, false]),
        (vec![local, short], vec![], [true, true], [false, false]),
    ] {
        let names = |l: &[&[u8]]| l.iter().map(|c| GeneralName::Ip(c.to_vec())).collect();
        chain[1].name_constraints = Some(NameConstraints {
            permitted: names(&permitted),
            excluded: names(&excluded),
        });
        for (purpose, expected) in [(Some(OID_SERVER_AUTH), openssl), (None, gnutls)] {
            let verdicts = [[&dns[..], &[address.clone()]].concat(), dns.clone()].map(|names| {
                chain[0].alternative_names = names;
                with_all(&store, &chain, purpose).is_ok()
            });
            assert_eq!(verdicts, expected, "{permitted:?} {excluded:?} {purpose:?}");
        }
    }
}

/// Unit test 1397 of curl, for the names in certificates. Two of its cases are no UTF-8, which no host of ours is.
#[test]
#[ignore = "needs $CURL_TESTS"]
fn unit_test_of_curl_cert_hostcheck() {
    let (mut all, mut wrong) = (0, Vec::new());
    for line in c_tables::table("unit/unit1397.c", "testcase tests[] = ") {
        let Some(host) = line[0].text() else { continue };
        all += 1;
        let Ok(host) = std::str::from_utf8(host) else {
            continue;
        };
        if hostcheck(line[1].text().unwrap(), host) != line[2].is_true() {
            wrong.push(line);
        }
    }
    assert!(!hostcheck(b"foo\0bar", "foo") && !hostcheck(b"foo\0bar", "foo.bar"));
    assert!(wrong.is_empty(), "{wrong:?}");
    assert_eq!(all, 47);
}
