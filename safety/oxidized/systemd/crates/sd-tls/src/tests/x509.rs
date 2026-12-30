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
        assert!(Certificate::from_der(&der[..i]).is_none());
        for flip in [1, 0x20, 0x80, 0xff] {
            let mut d = der.clone();
            d[i] ^= flip;
            if let Some(c) = Certificate::from_der(&d) {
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
    assert!(Certificate::from_der(&rebuild(der, 1)).is_some());
    assert!(Certificate::from_der(&rebuild(der, 2)).is_none());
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
            let Some(certificate) = Certificate::from_der(data) else {
                return;
            };
            let _ = certificate.distinguished_name();
            let _ = certificate.common_name();
            let _ = certificate.verify_host("example.com");
            let _ = certificate.verify_host("192.0.2.1");
            let _ = certificate.allows_digital_signature();
            let _ = with_all(&trust, &[certificate.clone()], None);
            let _ = with_all(&trust, &[certificate], Some(OID_SERVER_AUTH));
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

/// A chain of three whose names a test can choose: nothing here looks at the signed part again.
fn chain_with(
    change: impl FnOnce(&mut TrustStore, &mut Certificate, &mut Certificate),
) -> [bool; 2] {
    let mut store = TrustStore::from_pem(pem!("root")).unwrap();
    let mut end = certificates(pem!("eku-leaf")).remove(0);
    let mut ca = certificates(pem!("eku-ca")).remove(0);
    (end.purposes, ca.purposes) = (None, None);
    change(&mut store, &mut end, &mut ca);
    // With OpenSSL, and with GnuTLS
    [Some(OID_SERVER_AUTH), None]
        .map(|purpose| with_all(&store, &[end.clone(), ca.clone()], purpose).is_ok())
}

fn dns(name: &str) -> GeneralName {
    GeneralName::Dns(name.into())
}

fn constraints(permitted: &[GeneralName], excluded: &[GeneralName]) -> Option<NameConstraints> {
    Some(NameConstraints {
        permitted: permitted.to_vec(),
        excluded: excluded.to_vec(),
    })
}

/// x509-limbo, `cve-2025-61727`, `nc-forbids-dnsname-wildcard-san`, `invalid-dnsname-leading-period` and `nc-permits-invalid-dns-san`
#[test]
fn constraints_of_hosts() {
    let (both, none) = ([true; 2], [false; 2]);
    for (name, permitted, excluded, expected) in [
        ("*.example.com", None, Some("www.example.com"), none),
        ("*.example.com", None, Some("example.com"), none),
        ("*.example.com", None, Some("a.www.example.com"), both),
        ("*.example.com", None, Some("www.example.org"), both),
        ("*.example.com", Some("example.com"), None, both),
        ("*.example.com", Some("www.example.com"), None, none),
        ("example.com", Some(".example.com"), None, none),
        ("www.example.com", Some(".example.com"), None, both),
        ("example.com", None, Some(".example.com"), none),
        ("wwwexample.com", Some("example.com"), None, none),
        ("WWW.example.com", Some("Example.com"), None, both),
        (".example.com", Some("example.com"), None, none),
        ("", Some("example.com"), None, none),
        (".example.com", None, None, both),
    ] {
        let list = |n: Option<&str>| n.map(dns).into_iter().collect::<Vec<_>>();
        let verdicts = chain_with(|_, end, ca| {
            end.alternative_names = vec![dns(name)];
            ca.name_constraints = constraints(&list(permitted), &list(excluded));
        });
        assert_eq!(verdicts, expected, "{name} {permitted:?} {excluded:?}");
    }
}

/// What a client would take for the name of a host is constrained like one: BetterTLS, `nameconstraints`
#[test]
fn constraints_of_common_names() {
    let address = |a: [u8; 4]| GeneralName::Ip([&a[..], &[255; 4]].concat());
    let (here, there) = (address([192, 0, 2, 1]), address([192, 0, 2, 2]));
    let other = GeneralName::Ip(vec![10, 0, 0, 1]);
    for (cn, names, constraints, expected) in [
        (
            "192.0.2.1",
            vec![],
            constraints(&[], &[here.clone()]),
            [false, true],
        ),
        (
            "192.0.2.1",
            vec![],
            constraints(&[there], &[]),
            [false, true],
        ),
        ("192.0.2.1", vec![], constraints(&[here], &[]), [true, true]),
        (
            "journal",
            vec![],
            constraints(&[dns("example.com")], &[]),
            [false, true],
        ),
        (
            "a.example.org",
            vec![],
            constraints(&[dns("example.com")], &[]),
            [false, false],
        ),
        // Nobody looks at it if there is another one. GnuTLS does if that is an address.
        (
            "a.example.org",
            vec![other],
            constraints(&[dns("example.com")], &[]),
            [true, false],
        ),
        (
            "a.example.org",
            vec![dns("b.example.com")],
            constraints(&[dns("example.com")], &[]),
            [true, true],
        ),
        (
            "Somebody or other",
            vec![],
            constraints(&[dns("example.com")], &[]),
            [true, true],
        ),
    ] {
        let verdicts = chain_with(|_, end, ca| {
            let name = end.subject_name.iter_mut().flatten();
            for a in name.filter(|a| a.oid == OID_COMMON_NAME) {
                (a.tag, a.value) = (UTF8_STRING, cn.into());
            }
            end.alternative_names = names.clone();
            ca.name_constraints = constraints.clone();
        });
        assert_eq!(verdicts, expected, "{cn} {names:?} {constraints:?}");
    }
}

/// x509-limbo, `nc-permits-email-*` and `nc-permits-invalid-email-san`
#[test]
fn constraints_of_mailboxes() {
    for (name, constraint, expected) in [
        ("a@example.com", "example.com", Some(true)),
        ("a@EXAMPLE.com", "example.com", Some(true)),
        ("a@www.example.com", "example.com", Some(false)),
        ("a@www.example.com", ".example.com", Some(true)),
        ("a@example.com", ".example.com", Some(false)),
        ("a@.example.com", ".example.com", Some(false)),
        ("a@example.com", "a@example.com", Some(true)),
        ("A@example.com", "a@example.com", Some(false)),
        ("b@example.com", "*@example.com", Some(false)),
        ("a@b@example.com", "example.com", None),
        ("@example.com", "example.com", None),
        ("example.com", "example.com", None),
        ("a@", "example.com", None),
    ] {
        let mail = |m: &str| GeneralName::Email(m.into());
        for excluded in [false, true] {
            let r = within(&mail(name), &mail(constraint), excluded);
            assert_eq!(r, expected, "{name} {constraint}");
        }
    }
    // Also those that are only in the subject
    let verdicts = chain_with(|_, end, ca| {
        end.subject_name.push(vec![Attribute {
            oid: OID_EMAIL_ADDRESS.into(),
            tag: IA5_STRING,
            value: b"a@example.org".into(),
            whole: Vec::new(),
        }]);
        ca.name_constraints = constraints(&[GeneralName::Email(b"example.com".into())], &[]);
    });
    assert_eq!(verdicts, [false; 2]);
}

/// x509-limbo, `permitted-self-issued`, `excluded-self-issued-leaf`, `ca-empty-subject`, `unknown-critical-extension-root`,
/// `root-with-aki-*`, `ca-as-leaf` and `explicit-curve`
#[test]
fn what_else_makes_a_chain_good() {
    // The names of a CA that renews its own certificate do not count.
    for (renewed, expected) in [(false, false), (true, true)] {
        let verdicts = chain_with(|store, end, ca| {
            store.0[0].name_constraints = constraints(&[dns("example.com")], &[]);
            ca.alternative_names = vec![dns("example.org")];
            end.alternative_names = vec![dns("example.com")];
            if renewed {
                ca.subject.clone_from(&ca.issuer);
                end.issuer.clone_from(&ca.issuer);
            }
        });
        assert_eq!(verdicts, [expected; 2]);
    }

    let all = [true; 2];
    assert_eq!(chain_with(|_, _, _| {}), all);
    assert_eq!(
        chain_with(|store, _, _| store.0[0].unknown_critical_extension = true),
        [false; 2]
    );
    assert_eq!(
        chain_with(|_, end, ca| {
            ca.subject.clear();
            end.issuer.clear();
        }),
        [false; 2]
    );
    // GnuTLS does not mind a CA with a new number.
    assert_eq!(
        chain_with(|_, end, _| end.authority_serial = Some(vec![7])),
        [false, true]
    );
    assert_eq!(
        chain_with(|_, end, ca| end.authority_serial = Some(ca.serial.clone())),
        all
    );
    assert_eq!(
        chain_with(|_, end, _| end.authority_issuer = Some(vec![7])),
        [false, true]
    );
    assert_eq!(
        chain_with(|_, end, ca| end.authority_issuer = Some(ca.issuer.clone())),
        all
    );
    // Keys that may only sign certificates, or only agree on others
    assert_eq!(
        chain_with(|_, end, _| end.key_usage = Some(KEY_USAGE_CERT_SIGN)),
        [false, true]
    );
    assert_eq!(chain_with(|_, end, _| end.key_usage = Some(0x08)), all);
    let nameless = [EC_PUBLIC_KEY, &[SEQUENCE, 0]].concat();
    assert_eq!(
        chain_with(|_, end, _| end.key_algorithm = nameless.clone()),
        [false; 2]
    );
    assert_eq!(
        chain_with(|_, _, ca| ca.key_algorithm = nameless.clone()),
        [false; 2]
    );
}

/// Extensions that nobody can make sense of. x509-limbo, `critical-aki`, `critical-ski`, `not-allowed-in-ee-*`,
/// `permitted-empty-sequence-excluded-nonempty`, `intermediate-permitted-excluded-subtrees-both-*`, and the malformed names of BetterTLS
#[test]
fn extensions() {
    let parse = |critical: bool, oid: u8, value: &[u8]| {
        let mut c = certificates(pem!("ca")).remove(0);
        let flag: &[u8] = if critical { &[BOOLEAN, 1, 0xff] } else { &[] };
        let e = [
            &[OID, 3, 0x55, 0x1d, oid],
            flag,
            &[OCTET_STRING, value.len() as u8],
            value,
        ]
        .concat();
        c.parse_extension(Der(&e))
            .map(|()| c.unknown_critical_extension)
    };
    for oid in [0x0e, 0x23] {
        let value: &[u8] = if oid == 0x0e {
            &[OCTET_STRING, 1, 7]
        } else {
            &[SEQUENCE, 3, 0x80, 1, 7]
        };
        assert_eq!(parse(false, oid, value), Some(false));
        assert_eq!(parse(true, oid, value), Some(true));
    }
    let subtree = [SEQUENCE, 3, 0x82, 1, b'a'];
    let list = |tag: u8, subtrees: &[u8]| [&[tag, subtrees.len() as u8], subtrees].concat();
    let sequence = |lists: &[Vec<u8>]| list(SEQUENCE, &lists.concat());
    let (some, none) = (Some(false), None);
    for (value, expected) in [
        (sequence(&[list(0xa0, &subtree)]), some),
        (sequence(&[list(0xa1, &subtree)]), some),
        (sequence(&[]), none),
        (sequence(&[list(0xa0, &[]), list(0xa1, &subtree)]), none),
        (sequence(&[list(0xa0, &subtree), list(0xa1, &[])]), none),
    ] {
        assert_eq!(parse(true, 0x1e, &value), expected, "{value:02x?}");
    }
    // Only a CA has constraints.
    let mut der = certificates(pem!("names-root")).remove(0).der;
    assert!(Certificate::from_der(&der).is_some());
    let ca = [SEQUENCE, 3, BOOLEAN, 1, 0xff];
    let at = der.windows(ca.len()).position(|w| w == ca).unwrap();
    der[at + 4] = 0;
    assert!(Certificate::from_der(&der).is_none());
    // A name in a directory that is a text, and tags that no name has
    for (tag, expected) in [
        (0x82, some),
        (0x86, some),
        (0xa0, some),
        (0x84, none),
        (0x80, none),
        (0x0c, none),
    ] {
        assert_eq!(
            parse(false, 0x11, &list(SEQUENCE, &[tag, 1, b'a'])),
            expected,
            "{tag:#x}"
        );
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

/// Three cases of OpenSSL's `test_verify`: "fail non-CA trust-store intermediate", "fail trusted Ed25519-signed self-issued X25519 cert"
/// and "Too many names and constraints to check"
#[test]
fn the_end_of_a_chain() {
    let (_, provider) = providers().remove(0);
    let algorithms = &provider.signature_verification_algorithms;
    let verdict = |store: &TrustStore, chain: &[Certificate]| {
        store.verify_to_root(chain, OID_SERVER_AUTH, NOW, algorithms)
    };
    let root = certificates(pem!("root")).remove(0);
    let mut end = certificates(pem!("eku-leaf")).remove(0);
    let mut ca = certificates(pem!("eku-ca")).remove(0);
    (end.purposes, ca.purposes) = (None, None);

    // Whoever is in the middle has to say that he may sign, trusted or not. For the last one its key usage is enough.
    ca.key_usage = Some(KEY_USAGE_CERT_SIGN);
    let mut root_by_usage = root.clone();
    root_by_usage.basic_constraints = None;
    root_by_usage.key_usage = Some(KEY_USAGE_CERT_SIGN);
    let store = TrustStore(vec![root_by_usage, ca.clone()]);
    assert_eq!(verdict(&store, &[end.clone()]), Ok(()));
    let mut plain = ca.clone();
    plain.basic_constraints = None;
    let store = TrustStore(vec![root.clone(), plain]);
    assert_eq!(verdict(&store, &[end.clone()]), Err(VerifyError::NotACa));

    // Its name alone does not make it one that signs itself.
    assert!(root.signs_itself(Library::OpenSsl));
    let mut x25519 = root.clone();
    x25519.key_algorithm = vec![6, 3, 0x2b, 0x65, 0x6e];
    x25519.key_usage = None;
    assert!(!x25519.signs_itself(Library::OpenSsl));
    let store = TrustStore(vec![x25519.clone()]);
    assert_eq!(verdict(&store, &[x25519]), Err(VerifyError::SelfSigned));

    // Names in the subject count like the others.
    let mail = |i: usize| Attribute {
        oid: OID_EMAIL_ADDRESS.to_vec(),
        tag: IA5_STRING,
        value: format!("{i}@example.com").into_bytes(),
        whole: Vec::new(),
    };
    for (n, expected) in [(1000, Ok(())), (1030, Err(VerifyError::UnknownIssuer))] {
        end.subject_name = (0..n).map(|i| vec![mail(i)]).collect();
        ca.name_constraints = constraints(&[], &vec![dns("example.org"); 1024]);
        let chain = [end.clone(), ca.clone()];
        assert_eq!(verdict(&TrustStore(vec![root.clone()]), &chain), expected);
    }
}
