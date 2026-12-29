//! test-dnssec.c

use sd_basic::hexdecoct::{unbase64mem, unhexmem};
use sd_dns::dns_answer::dns_answer_add;
use sd_shared::crypto_util::Pkey;

use super::*;
use crate::dns_dnssec_crypto::active_tests::{new_key, sign, skip};

const IN: u16 = DNS_CLASS_IN;

fn b64(s: &str) -> Vec<u8> {
    unbase64mem(s).unwrap()
}

fn hex(s: &str) -> Vec<u8> {
    unhexmem(s).unwrap()
}

fn rr(type_: u16, name: &str, rdata: DnsRData) -> Rc<DnsResourceRecord> {
    let rr = dns_resource_record_new_full(IN, type_, name, rdata);
    rr.ttl.set(3600);
    rr
}

fn a(name: &str, address: [u8; 4]) -> Rc<DnsResourceRecord> {
    rr(DNS_TYPE_A, name, DnsRData::A(address.into()))
}

fn mx(name: &str, priority: u16, exchange: &str) -> Rc<DnsResourceRecord> {
    let mx = Mx {
        priority,
        exchange: exchange.into(),
    };
    rr(DNS_TYPE_MX, name, DnsRData::Mx(mx))
}

fn dnskey(name: &str, flags: u16, algorithm: u8, key: Vec<u8>) -> Rc<DnsResourceRecord> {
    let dnskey = Dnskey {
        flags,
        protocol: 3,
        algorithm,
        key,
    };
    rr(DNS_TYPE_DNSKEY, name, DnsRData::Dnskey(dnskey))
}

fn ds(
    name: &str,
    key_tag: u16,
    algorithm: u8,
    digest_type: u8,
    digest: Vec<u8>,
) -> Rc<DnsResourceRecord> {
    let ds = Ds {
        key_tag,
        algorithm,
        digest_type,
        digest,
    };
    rr(DNS_TYPE_DS, name, DnsRData::Ds(ds))
}

pub fn answer(rrs: &[&Rc<DnsResourceRecord>]) -> DnsAnswer {
    let mut answer = DnsAnswer::default();
    for rr in rrs {
        dns_answer_add(&mut answer, rr, 0, DnsAnswerFlags::AUTHENTICATED, None).unwrap();
    }
    answer
}

/// A zone with a new key, that signs its records.
pub struct Zone {
    pub dnskey: Rc<DnsResourceRecord>,
    private: Pkey,
}

impl Zone {
    pub fn new(name: &str, flags: u16) -> Self {
        let (private, public) = new_key();
        let dnskey = dnskey(name, flags, DNSSEC_ALGORITHM_ECDSAP256SHA256, public);
        Self { dnskey, private }
    }

    /// The signature of a set of records, valid from 2001 to 2065.
    pub fn sign(&self, rrs: &[&Rc<DnsResourceRecord>]) -> Rc<DnsResourceRecord> {
        let key = &rrs[0].key;
        let mut sig = Rrsig {
            type_covered: key.type_,
            algorithm: DNSSEC_ALGORITHM_ECDSAP256SHA256,
            labels: dns_name_count_labels(key.name()).unwrap() as u8,
            original_ttl: 3600,
            expiration: 3000000000,
            inception: 1000000000,
            key_tag: dnssec_keytag(&self.dnskey, false),
            signer: self.dnskey.key.name().into(),
            signature: Vec::new(),
        };
        let mut list: Vec<_> = rrs
            .iter()
            .map(|rr| (*rr, dns_resource_record_to_wire_format(rr, true).unwrap()))
            .collect();
        list.sort_by(|(_, a), (_, b)| a.rdata().cmp(b.rdata()));
        let data = dnssec_rrset_serialize_sig(&sig, key.name(), &list, false).unwrap();
        sig.signature = sign(&self.private, &data);
        rrsig(key.name(), sig)
    }

    /// Of the key, as in the zone above.
    pub fn ds(&self) -> Rc<DnsResourceRecord> {
        let name = self.dnskey.key.name();
        let key = self.dnskey.dnskey().unwrap();
        let flags = key.flags & !DNSKEY_FLAG_REVOKE;
        let data = [
            &dns_name_to_wire_format(name, 255, true).unwrap(),
            &flags.to_be_bytes()[..],
            &[key.protocol, key.algorithm],
            &key.key,
        ];
        ds(
            name,
            dnssec_keytag(&self.dnskey, true),
            key.algorithm,
            DNSSEC_DIGEST_SHA256,
            digest(Digest::Sha256, &data).unwrap(),
        )
    }
}

/// Not in upstream's test: a chain of trust from the DS record to an address.
#[test]
fn chain() {
    if skip() {
        return;
    }
    let zone = Zone::new("Example.com", 257);
    assert_eq!(
        dnssec_verify_dnskey_by_ds_search(&zone.dnskey, &answer(&[&zone.ds()])),
        Ok(true)
    );
    let verify = |rrs: &[&Rc<DnsResourceRecord>], key: &DnsResourceKey| {
        let r =
            dnssec_verify_rrset_search(&answer(rrs), key, &answer(&[&zone.dnskey]), USEC_INFINITY);
        r.unwrap().result
    };
    let key_sig = zone.sign(&[&zone.dnskey]);
    assert_eq!(
        verify(&[&zone.dnskey, &key_sig], &zone.dnskey.key),
        DnssecResult::Validated
    );
    let (a1, a2) = (
        a("www.EXAMPLE.com", [2, 0, 0, 1]),
        a("www.example.com", [1, 0, 0, 2]),
    );
    let sig = zone.sign(&[&a1, &a2]);
    assert_eq!(verify(&[&a1, &sig, &a2], &a1.key), DnssecResult::Validated);
    assert_eq!(verify(&[&a1, &sig], &a1.key), DnssecResult::Invalid);

    // Of a wildcard, which does not count as a label, for itself and for what is made from it.
    let wildcard = a("*.example.com", [1, 0, 0, 1]);
    let DnsRData::Rrsig(mut d) = zone.sign(&[&wildcard]).rdata.clone() else {
        unreachable!()
    };
    d.labels = 2;
    let list = [(
        &wildcard,
        dns_resource_record_to_wire_format(&wildcard, true).unwrap(),
    )];
    d.signature = sign(
        &zone.private,
        &dnssec_rrset_serialize_sig(&d, "example.com", &list, true).unwrap(),
    );
    let sig = rrsig("*.example.com", d.clone());
    assert_eq!(
        verify(&[&wildcard, &sig], &wildcard.key),
        DnssecResult::Validated
    );
    assert_eq!(dns_resource_record_is_synthetic(&wildcard), Ok(false));
    let expanded = a("a.b.example.com", [1, 0, 0, 1]);
    let sig = rrsig("a.b.example.com", d);
    assert_eq!(
        verify(&[&expanded, &sig], &expanded.key),
        DnssecResult::ValidatedWildcard
    );
    assert_eq!(dns_resource_record_source(&expanded), Ok("example.com"));
    assert_eq!(dns_resource_record_is_synthetic(&expanded), Ok(true));
}

/// The two DS records in effect for nasa.gov on 2015-12-01.
#[test]
fn dnssec_verify_dns_key() {
    if skip() {
        return;
    }
    const RSASHA256: u8 = DNSSEC_ALGORITHM_RSASHA256;
    let ds1 = ds(
        "nasa.gov",
        47857,
        RSASHA256,
        DNSSEC_DIGEST_SHA1,
        b64("RovI3cfoJwNAu4ofOy5FnYBnFAE="),
    );
    let ds2 = ds(
        "NASA.GOV",
        47857,
        RSASHA256,
        DNSSEC_DIGEST_SHA256,
        b64("iu6ARwVfg9FIuo/23adgzpT3x15STPLpULkuy++WuZg="),
    );
    let key = b64("\
        AwEAAagS2k/SfVQUDsxbXkWclpjAwIWBsUeMfeg5UMzF0PIAgWd59sydrWy7e29IlxUc/Qv+09d9n4Em08VlSc9G\
        YrBVbkfHMO9R+z7G794nP/pXLacdgEaaXxSzsCy+csrfsv82W0/sWI6NAemp37VgrVJN/Kk+jTWVs04PykUb9+86\
        iCUIx04GwWIazth3vQJl+En7zvaoCfzesgmdOfhjnDJCfKAwhnJ6SsbUsy0k75Y/wtrT8hVv2mVLgSho9P4+cU9Q\
        lnJYoYndAWE5OcZ2pNoCcD3A3I1wcgSQedTsZc9JNSU6FBpFIOsxr5K6INPNpxNE3M/wJzS55yRvc+fqdwM=");
    let dnskey = dnskey("nasa.GOV", 257, RSASHA256, key.clone());

    assert_eq!(dnssec_verify_dnskey_by_ds(&dnskey, &ds1, false), Ok(true));
    assert_eq!(dnssec_verify_dnskey_by_ds(&dnskey, &ds2, false), Ok(true));

    // The rest is not in upstream's test.
    let verify = |dnskey: &_, ds: &_, mask| dnssec_verify_dnskey_by_ds(dnskey, ds, mask);
    let revoked = super::tests::dnskey("nasa.gov", 257 | 128, RSASHA256, key.clone());
    assert_eq!(verify(&revoked, &ds1, false), Err(Errno::EKEYREJECTED));
    assert_eq!(verify(&revoked, &ds1, true), Ok(true));
    let not_zone = super::tests::dnskey("nasa.gov", 1, RSASHA256, key.clone());
    assert_eq!(verify(&not_zone, &ds1, false), Err(Errno::EKEYREJECTED));
    let other = super::tests::dnskey("nasa.org", 257, RSASHA256, key);
    assert_eq!(verify(&other, &ds1, false), Ok(false));
    assert_eq!(verify(&ds1, &ds1, false), Err(Errno::EINVAL));

    let gost = ds(
        "nasa.gov",
        47857,
        RSASHA256,
        DNSSEC_DIGEST_GOST_R_34_11_94,
        vec![0; 32],
    );
    assert_eq!(verify(&dnskey, &gost, false), Err(Errno::EOPNOTSUPP));
    let search = |rrs: &[_]| dnssec_verify_dnskey_by_ds_search(&dnskey, &answer(rrs));
    assert_eq!(search(&[&gost, &ds2]), Ok(true));
    assert_eq!(search(&[&gost]), Err(Errno::EOPNOTSUPP));
    assert_eq!(search(&[&dnskey]), Ok(false));
    let mut unauthenticated = DnsAnswer::default();
    dns_answer_add(&mut unauthenticated, &ds2, 0, DnsAnswerFlags::empty(), None).unwrap();
    assert_eq!(
        dnssec_verify_dnskey_by_ds_search(&dnskey, &unauthenticated),
        Ok(false)
    );
}

/// Verifies the first record of the answer, now that it is valid.
fn verify(
    answer: &DnsAnswer,
    rrsig: &Rc<DnsResourceRecord>,
    dnskey: &Rc<DnsResourceRecord>,
    time: u32,
) -> Result<DnssecResult> {
    for item in answer {
        assert_eq!(dnssec_key_match_rrsig(&item.rr.key, rrsig), Ok(true));
    }
    assert_eq!(dnssec_rrsig_match_dnskey(rrsig, dnskey, false), Ok(true));
    let key = &answer.iter().next().unwrap().rr.key;
    dnssec_verify_rrset(answer, key, rrsig, dnskey, Usec::from(time) * USEC_PER_SEC)
}

fn rrsig(name: &str, rrsig: Rrsig) -> Rc<DnsResourceRecord> {
    rr(DNS_TYPE_RRSIG, name, DnsRData::Rrsig(rrsig))
}

fn rfc8080_ed25519(key_tag: u16, key: &str, digest: &str, signature: &str) {
    if skip() {
        return;
    }
    let name = "example.com.";
    let dnskey = dnskey(name, 257, DNSSEC_ALGORITHM_ED25519, b64(key));
    // Upstream only prints it, and has the digest in base64, which it is not.
    let ds = ds(
        name,
        key_tag,
        DNSSEC_ALGORITHM_ED25519,
        DNSSEC_DIGEST_SHA256,
        hex(digest),
    );
    assert_eq!(dnssec_verify_dnskey_by_ds(&dnskey, &ds, false), Ok(true));

    let inception = 1438207200;
    let mx = mx(name, 10, "mail.example.com.");
    let rrsig = rrsig(
        name,
        Rrsig {
            type_covered: DNS_TYPE_MX,
            algorithm: DNSSEC_ALGORITHM_ED25519,
            labels: 2,
            original_ttl: 3600,
            expiration: 1440021600,
            inception,
            key_tag,
            signer: name.into(),
            signature: b64(signature),
        },
    );
    let answer = answer(&[&mx]);
    assert_eq!(
        verify(&answer, &rrsig, &dnskey, inception),
        Ok(DnssecResult::Validated)
    );
}

#[test]
fn dnssec_verify_rfc8080_ed25519_example1() {
    rfc8080_ed25519(
        3613,
        "l02Woi0iS8Aa25FQkUd9RMzZHJpBoRQwAQEX1SxZJA4=",
        "3aa5ab37efce57f737fc1627013fee07bdf241bd10f3b1964ab55c78e79a304b",
        "oL9krJun7xfBOIWcGHi7mag5/hdZrKWw15jPGrHpjQeRAvTdszaPD+QLs3fx8A4M3e23mRZ9VrbpMngwcrqNAg==",
    );
}

#[test]
fn dnssec_verify_rfc8080_ed25519_example2() {
    rfc8080_ed25519(
        35217,
        "zPnZ/QwEe7S8C5SPz2OfS5RR40ATk2/rYnE9xHIEijs=",
        "401781b934e392de492ec77ae2e15d70f6575a1c0bc59c5275c04ebe80c6614c",
        "zXQ0bkYgQTEFyfLyi9QoiY6D8ZdYo4wyUhVioYZXFdT410QPRITQSqJSnzQoSm5poJ7gD7AQR0O7KuI5k2pcBg==",
    );
}

fn rfc6605(
    (key_tag, algorithm, digest_type): (u16, u8, u8),
    (inception, expiration): (u32, u32),
    key: &str,
    digest: &str,
    signature: &str,
) {
    if skip() {
        return;
    }
    let dnskey = dnskey("example.net.", 257, algorithm, b64(key));
    let ds = ds("example.net.", key_tag, algorithm, digest_type, hex(digest));
    assert_eq!(dnssec_verify_dnskey_by_ds(&dnskey, &ds, false), Ok(true));

    let rrsig = rrsig(
        "www.example.net.",
        Rrsig {
            type_covered: DNS_TYPE_A,
            algorithm,
            labels: 3,
            original_ttl: 3600,
            expiration,
            inception,
            key_tag,
            signer: "example.net.".into(),
            signature: b64(signature),
        },
    );
    let answer = answer(&[&a("www.example.net", [192, 0, 2, 1])]);
    assert_eq!(
        verify(&answer, &rrsig, &dnskey, inception),
        Ok(DnssecResult::Validated)
    );
}

#[test]
fn dnssec_verify_rfc6605_example1() {
    rfc6605(
        (
            55648,
            DNSSEC_ALGORITHM_ECDSAP256SHA256,
            DNSSEC_DIGEST_SHA256,
        ),
        (1281607479, 1284026679),
        "GojIhhXUN/u4v54ZQqGSnyhWJwaubCvTmeexv7bR6edbkrSqQpF64cYbcB7wNcP+e+MAnLr+Wi9xMWyQLc8NAA==",
        "b4c8c1fe2e7477127b27115656ad6256f424625bf5c1e2770ce6d6e37df61d17",
        "qx6wLYqmh+l9oCKTN6qIc+bw6ya+KJ8oMz0YP107epXAyGmt+3SNruPFKG7tZoLBLlUzGGus7ZwmwWep666VCw==",
    );
}

#[test]
fn dnssec_verify_rfc6605_example2() {
    rfc6605(
        (
            10771,
            DNSSEC_ALGORITHM_ECDSAP384SHA384,
            DNSSEC_DIGEST_SHA384,
        ),
        (1281608425, 1284027625),
        "xKYaNhWdGOfJ+nPrL8/arkwf2EY3MDJ+SErKivBVSum1w/egsXvSADtNJhyem5RCOpgQ6K8X1DRSEkrbYQ+OB+v8\
         /uX45NBwY8rp65F6Glur8I/mlVNgF6W/qTI37m40",
        "72d7b62976ce06438e9c0bf319013cf801f09ecc84b8d7e9495f27e305c6a9b0563a9b5f4d288405c3008a946df9\
         83d6",
        "/L5hDKIvGDyI1fcARX3z65qrmPsVz73QD1Mr5CEqOiLP95hxQouuroGCeZOvzFaxsT8Glr74hbavRKayJNuydCuz\
         WTSSPdz7wnqXL5bdcJzusdnI0RSMROxxwGipWcJm",
    );
}

/// The A record of nasa.gov as it was on 2015-12-02, with its signature and key.
fn nasa() -> [Rc<DnsResourceRecord>; 3] {
    let rrsig = rrsig(
        "NaSa.GOV.",
        Rrsig {
            type_covered: DNS_TYPE_A,
            algorithm: DNSSEC_ALGORITHM_RSASHA256,
            labels: 2,
            original_ttl: 600,
            expiration: 0x5683135c,
            inception: 0x565b7da8,
            key_tag: 63876,
            signer: "Nasa.Gov.".into(),
            signature: b64("\
                f3ndXol5GNA0hoxyd3VITcN9OASrzZ5MgrCSyulm6W5Hx2iMlPZpy3WU5jCm+2hklhqE4dwWTINsRPJ0\
                TXR5j/P0Yw3vWufi/fIrOHwolp22zVw7V+IkeGXQnneDCWz/PVI/btHtLvnujqa+mqiHdth3zJagmKHR\
                aAlDz1bZ0WY="),
        },
    );
    let dnskey = dnskey(
        "nASA.gOV",
        256,
        DNSSEC_ALGORITHM_RSASHA256,
        b64("\
            AwEAAZtJm8H5muBOz8sURS7J+XSnGLXz3jlJ32Mzl1LgjqxQMI4J1SQ9JqRJNyuwaxvf3oWDyyJOYAqRGh/F\
            QLHDFcFUd4ZlU+wQkAyRAF4V3AgCTIwNwKxuxD4bgBnk9193UQaHYd6iGA9Ai3ly+o0aREcNjjotxzm/ViiX\
            2SBPAFE7"),
    );
    [a("nAsA.gov", [52, 0, 14, 116]), rrsig, dnskey]
}

const NASA_TIME: u32 = 1449092754;

#[test]
fn dnssec_verify_rrset_() {
    if skip() {
        return;
    }
    let [a, rrsig, dnskey] = nasa();
    assert_eq!(
        verify(&answer(&[&a]), &rrsig, &dnskey, NASA_TIME),
        Ok(DnssecResult::Validated)
    );

    // The rest is not in upstream's test: the record knows about the signature now, even in other answers.
    assert_eq!(a.ttl.get(), 600);
    assert_eq!(a.expiry.get(), 0x5683135c * USEC_PER_SEC);
    assert_eq!(rrsig.expiry.get(), 0x5683135c * USEC_PER_SEC);
    assert_eq!(dns_resource_record_signer(&a), Ok("nAsA.gov"));
    assert_eq!(dns_resource_record_is_synthetic(&a), Ok(false));
}

#[test]
fn dnssec_verify_rrset_invalid_rsa_dnskey() {
    if skip() {
        return;
    }
    let name = "example.com.";
    let answer = answer(&[&a(name, [192, 0, 2, 1])]);
    for key in [vec![0], vec![]] {
        let dnskey = dnskey(name, DNSKEY_FLAG_ZONE_KEY, DNSSEC_ALGORITHM_RSASHA256, key);
        let rrsig = rrsig(
            name,
            Rrsig {
                type_covered: DNS_TYPE_A,
                algorithm: DNSSEC_ALGORITHM_RSASHA256,
                labels: 2,
                original_ttl: 3600,
                expiration: 2000000000,
                inception: 1000000000,
                key_tag: dnssec_keytag(&dnskey, false),
                signer: name.into(),
                signature: vec![0],
            },
        );
        assert_eq!(
            verify(&answer, &rrsig, &dnskey, 1000000000),
            Err(Errno::EINVAL)
        );
    }
}

/// On 2015-12-11.
#[test]
fn dnssec_verify_rrset2() {
    if skip() {
        return;
    }
    let mut types = Bitmap::new();
    for type_ in [
        DNS_TYPE_A,
        DNS_TYPE_NS,
        DNS_TYPE_SOA,
        DNS_TYPE_MX,
        DNS_TYPE_TXT,
        DNS_TYPE_RRSIG,
        DNS_TYPE_NSEC,
        DNS_TYPE_DNSKEY,
        65534,
    ] {
        types.set(type_.into()).unwrap();
    }
    let nsec = Nsec {
        next_domain_name: "3D-Printing.nasa.gov".into(),
        types,
    };
    let nsec = rr(DNS_TYPE_NSEC, "nasa.gov", DnsRData::Nsec(nsec));
    let rrsig = rrsig(
        "NaSa.GOV.",
        Rrsig {
            type_covered: DNS_TYPE_NSEC,
            algorithm: DNSSEC_ALGORITHM_RSASHA256,
            labels: 2,
            original_ttl: 300,
            expiration: 0x5689002f,
            inception: 0x56617230,
            key_tag: 30390,
            signer: "Nasa.Gov.".into(),
            signature: b64("\
                SEXIi8AUkvUVxoSdL+MyEX3x5oe5QtOLnq+SMQpTrYunXIM5jCiszm6cGOMxFm7KODGv2ZTxhLHfWsJz\
                IvbLoueMdwx0L8ITsJNRqU+uCtpFzP1DmTaaDSHg6zBl1KAnNzvkwcWhKtF2xH5kDlqmUCTVLMxt5Tfq\
                vQk07SQGoSI="),
        },
    );
    let dnskey = dnskey(
        "nASA.gOV",
        256,
        DNSSEC_ALGORITHM_RSASHA256,
        b64("\
            AwEAAcN/HdEcl7ETNDqa6u7ZWhEbF8fj1NogvF26dOM3mewlzpN/vSJzfhRx4GAH1DmLXum6JehJ6TTv/gRc\
            pSfNqdpwBSGrFYIkw5T117fEZssybmArVVkoiYpy3ohWJ5XZrIhPZSto/OZBwRvvTtbCD2SIlV7dOgIHUKna\
            pEl0Yv7X"),
    );
    assert_eq!(
        verify(&answer(&[&nsec]), &rrsig, &dnskey, 1449849318),
        Ok(DnssecResult::Validated)
    );
}

/// On 2020-02-24.
#[test]
fn dnssec_verify_rrset3() {
    if skip() {
        return;
    }
    let name = "kodapan.se";
    let mx1 = mx(name, 1, "ASPMX.L.GOOGLE.COM");
    let mx2 = mx(name, 5, "ALT2.ASPMX.L.GOOGLE.COM");
    let mx3 = mx(name, 10, "ASPMX2.GOOGLEMAIL.COM");
    let mx4 = mx(name, 10, "ASPMX3.GOOGLEMAIL.COM");
    let rrsig = rrsig(
        name,
        Rrsig {
            type_covered: DNS_TYPE_MX,
            algorithm: DNSSEC_ALGORITHM_RSASHA256,
            labels: 2,
            original_ttl: 900,
            expiration: 0x5e608a84,
            inception: 0x5e4e1584,
            key_tag: 44028,
            signer: "kodapan.se.".into(),
            signature: b64("\
                QQkIZ1FtAvIXHmEDxoB6go9sjExobxyqSuCbct9/FforxWNvUqJgWSS2w0M9RzjYDMxsEEmSl2x9MsJi\
                gzSW3735zM/ZTYuKqTwficSt1bt0+O5gVHrsNkXy7LlzZq5XLdSRApnNur1u+6b2NM5MRAvSZttOXgBy\
                G+UvJNLIcjeXK9DNqWuEMlZ6iW49jwOanW335RPXS7zibNEYYA4a4/nANEscghde34Ey11swHeApgGux\
                ab8/ElawgJEiGjHVXT3dcF7Lxy24PlQ001CJdwjB9xFuV9cJlCADOMM605OP0GXFoeBpLPYKzgG2DZWg\
                XZeUw/HNSeog06mmZ5RkFw=="),
        },
    );
    let dnskey = dnskey(
        name,
        256,
        DNSSEC_ALGORITHM_RSASHA256,
        b64("\
            AwEAAb/dJJUhcKhbGaZ201s3z1kNPNsMz9YZAseOVk0Ut51x9N0kNsgyHGP3wPzjg6Yii2o0QXKqlZgGrAPs\
            w6Ftixv9pAVy5uC5mAdUerJVMJajIjvgnWH23DErySwSBn88XSl2AWLjQUFPpgf6LQxkiNFWGEsrwhl+0BqM\
            LY0G302v2eMxWbzDNiLnFfmyRIoz12zxzDcFaTJxdthQBq4n7TvbGpeboz5AQimvdRz/Ha+FArMumWcIE9Xa\
            bWWyNm8vZOD604GGa0E+kaoK07KS2UI2ihELW7DqrXbVtIEwylxP2ernSxAKCUtzZu2OhKJPk34p3Gq9EqE9\
            0tYqZ5lN80M="),
    );
    let answer = answer(&[&mx1, &mx2, &mx3, &mx4]);
    assert_eq!(
        verify(&answer, &rrsig, &dnskey, 1582534685),
        Ok(DnssecResult::Validated)
    );
}

/// The NSEC3 record of eurid.eu on 2015-12-14.
#[test]
fn dnssec_nsec3_hash_() {
    if skip() {
        return;
    }
    let nsec3 = Nsec3 {
        algorithm: NSEC3_ALGORITHM_SHA1,
        flags: 1,
        iterations: 1,
        salt: vec![0xB0, 0x1D, 0xFA, 0xCE],
        next_hashed_name: b64("hBAmU8n6TYVsl4Lij98tXodpxFI="),
        types: Bitmap::new(),
    };
    let hash = |change: fn(&mut Nsec3)| {
        let mut nsec3 = nsec3.clone();
        change(&mut nsec3);
        let name = "PJ8S08RR45VIQDAQGE7EN3VHKNROTBMM.eurid.eu.";
        dnssec_nsec3_hash(
            &rr(DNS_TYPE_NSEC3, name, DnsRData::Nsec3(nsec3)),
            "eurid.eu",
        )
    };
    assert_eq!(
        base32hexmem(hash(|_| ()).unwrap(), false),
        "PJ8S08RR45VIQDAQGE7EN3VHKNROTBMM"
    );
    // Not in upstream's test.
    assert_eq!(hash(|d| d.iterations = 101), Err(Errno::EOPNOTSUPP));
    assert_eq!(hash(|d| d.algorithm = 2), Err(Errno::EOPNOTSUPP));
    assert_eq!(
        hash(|d| d.next_hashed_name = vec![0; 19]),
        Err(Errno::EINVAL)
    );
}

/// Not in upstream's test: what makes a set invalid.
#[test]
fn dnssec_verify_rrset_invalid() {
    if skip() {
        return;
    }
    let [a, rrsig, dnskey] = nasa();
    let check = |rrs: &[&Rc<DnsResourceRecord>], rrsig: &Rc<_>, time, expected| {
        assert_eq!(verify(&answer(rrs), rrsig, &dnskey, time), expected);
    };
    let changed = |change: fn(&mut Rrsig)| {
        let mut rrsig = (*rrsig).clone();
        let DnsRData::Rrsig(sig) = &mut rrsig.rdata else {
            unreachable!()
        };
        change(sig);
        // As if it was not checked before.
        rrsig.n_skip_labels_signer.set(None);
        rrsig.n_skip_labels_source.set(None);
        Rc::new(rrsig)
    };

    let forged = super::tests::a("nasa.gov", [52, 0, 14, 117]);
    check(&[&forged], &rrsig, NASA_TIME, Ok(DnssecResult::Invalid));
    // One more that was not signed.
    check(&[&a, &forged], &rrsig, NASA_TIME, Ok(DnssecResult::Invalid));
    assert_eq!(
        (forged.n_skip_labels_signer.get(), forged.ttl.get()),
        (None, 3600)
    );

    // With 70 minutes of tolerance, as the signature is valid for a month.
    let expired = Ok(DnssecResult::SignatureExpired);
    let (inception, expiration) = (0x565b7da8, 0x5683135c);
    check(&[&a], &rrsig, inception - 4200, Ok(DnssecResult::Validated));
    check(&[&a], &rrsig, inception - 4201, expired);
    check(
        &[&a],
        &rrsig,
        expiration + 4200,
        Ok(DnssecResult::Validated),
    );
    check(&[&a], &rrsig, expiration + 4201, expired);

    let invalid = |change: fn(&mut Rrsig), expected| {
        check(&[&a], &changed(change), NASA_TIME, expected);
    };
    invalid(|s| s.signature[7] ^= 1, Ok(DnssecResult::Invalid));
    invalid(|s| s.original_ttl += 1, Ok(DnssecResult::Invalid));
    invalid(|s| s.expiration += 1, Ok(DnssecResult::Invalid));
    invalid(|s| s.signature.truncate(127), Err(Errno::EINVAL));
    invalid(|s| s.labels = 3, Err(Errno::EINVAL));
    invalid(|s| s.labels = 1, Err(Errno::EINVAL));
    invalid(|s| s.inception = u32::MAX, Err(Errno::EINVAL));

    let other = rr(DNS_TYPE_NS, "nasa.gov", DnsRData::Ptr("a".into()));
    let key = DnsResourceKey::new(IN, DNS_TYPE_A, "nasa.gov");
    let time = Usec::from(NASA_TIME) * USEC_PER_SEC;
    assert_eq!(
        dnssec_verify_rrset(&answer(&[&other]), &key, &rrsig, &dnskey, time),
        Err(Errno::ENODATA)
    );
}

/// Not in upstream's test.
#[test]
fn dnssec_verify_rrset_search_() {
    if skip() {
        return;
    }
    let [a, rrsig, key] = nasa();
    let time = Usec::from(NASA_TIME) * USEC_PER_SEC;
    let search = |rrs: &[&Rc<DnsResourceRecord>], keys: &DnsAnswer, time| {
        let r = dnssec_verify_rrset_search(&answer(rrs), &a.key, keys, time).unwrap();
        (r.result, r.rrsig.is_some(), r.n_validations)
    };
    use DnssecResult::*;

    let keys = answer(&[&key]);
    assert_eq!(search(&[&a, &rrsig], &keys, time), (Validated, true, 1));
    assert_eq!(
        search(&[&a, &rrsig], &keys, USEC_INFINITY),
        (SignatureExpired, false, 1)
    );
    assert_eq!(search(&[&a], &keys, time), (NoSignature, false, 0));
    let none = DnsAnswer::default();
    assert_eq!(search(&[&a, &rrsig], &none, time), (MissingKey, false, 0));
    let mut unauthenticated = DnsAnswer::default();
    dns_answer_add(&mut unauthenticated, &key, 0, DnsAnswerFlags::empty(), None).unwrap();
    assert_eq!(
        search(&[&a, &rrsig], &unauthenticated, time),
        (UnsupportedAlgorithm, false, 0)
    );
    assert_eq!(
        dnssec_verify_rrset_search(&none, &a.key, &keys, time).err(),
        Some(Errno::ENODATA)
    );
    assert_eq!(dnssec_has_rrsig(&answer(&[&a, &rrsig]), &a.key), Ok(true));
    assert_eq!(dnssec_has_rrsig(&answer(&[&a]), &a.key), Ok(false));

    // Many bad signatures, as an attack on our CPU.
    let bad: Vec<_> = (0..20u8)
        .map(|i| {
            let mut rrsig = (*rrsig).clone();
            let DnsRData::Rrsig(sig) = &mut rrsig.rdata else {
                unreachable!()
            };
            sig.signature[5] ^= i + 1;
            Rc::new(rrsig)
        })
        .collect();
    let mut rrs: Vec<_> = bad.iter().take(5).collect();
    rrs.insert(0, &a);
    assert_eq!(search(&rrs, &keys, time), (Invalid, false, 5));
    rrs.push(&rrsig);
    assert_eq!(search(&rrs, &keys, time), (Validated, true, 6));
    rrs = bad.iter().collect();
    rrs.insert(0, &a);
    assert_eq!(search(&rrs, &keys, time), (TooManyValidations, false, 6));
}

fn types(types: &[u16]) -> Bitmap {
    let mut b = Bitmap::new();
    for t in types {
        b.set((*t).into()).unwrap();
    }
    b
}

fn signed(rr: Rc<DnsResourceRecord>, signer: u8, source: u8, ttl: u32) -> Rc<DnsResourceRecord> {
    rr.n_skip_labels_signer.set(Some(signer));
    rr.n_skip_labels_source.set(Some(source));
    rr.ttl.set(ttl);
    rr
}

/// Of the zone example, with the names of RFC 4035, appendix A.
fn nsec(name: &str, next: &str, t: &[u16], ttl: u32) -> Rc<DnsResourceRecord> {
    let labels = dns_name_count_labels(name).unwrap() as u8;
    let nsec = Nsec {
        next_domain_name: next.into(),
        types: types(t),
    };
    signed(
        rr(DNS_TYPE_NSEC, name, DnsRData::Nsec(nsec)),
        labels - 1,
        0,
        ttl,
    )
}

/// Not in upstream's test: the replies of RFC 4035, appendix B, as far as they are about NSEC.
#[test]
fn dnssec_nsec_test_() {
    use DnssecNsecResult::*;

    let apex = nsec(
        "example",
        "a.example",
        &[
            DNS_TYPE_NS,
            DNS_TYPE_SOA,
            DNS_TYPE_MX,
            DNS_TYPE_RRSIG,
            DNS_TYPE_NSEC,
            DNS_TYPE_DNSKEY,
        ],
        100,
    );
    let b = nsec(
        "b.example",
        "ns1.example",
        &[DNS_TYPE_NS, DNS_TYPE_RRSIG, DNS_TYPE_NSEC],
        200,
    );
    let ns1 = nsec(
        "ns1.example",
        "ns2.example",
        &[DNS_TYPE_A, DNS_TYPE_RRSIG, DNS_TYPE_NSEC],
        300,
    );
    let test = |rrs: &[&Rc<DnsResourceRecord>], type_, name| {
        dnssec_nsec_test(&answer(rrs), &DnsResourceKey::new(IN, type_, name))
    };

    // Name Error
    assert_eq!(
        test(&[&apex, &b], DNS_TYPE_A, "ml.example"),
        Ok((Nxdomain, true, 100))
    );
    // The first shows that there is no wildcard, and is missing.
    assert_eq!(
        test(&[&b], DNS_TYPE_A, "ml.example"),
        Ok((NoRr, false, u32::MAX))
    );
    // No Data Error
    assert_eq!(
        test(&[&ns1], DNS_TYPE_MX, "ns1.example"),
        Ok((Nodata, true, 300))
    );
    assert_eq!(
        test(&[&ns1], DNS_TYPE_A, "ns1.example"),
        Ok((Found, true, 300))
    );
    // Referral to Unsigned Zone
    assert_eq!(
        test(&[&b], DNS_TYPE_DS, "b.example"),
        Ok((Nodata, true, 200))
    );
    // For anything else the record of the parent zone says nothing.
    assert_eq!(
        test(&[&b], DNS_TYPE_A, "b.example"),
        Ok((NoRr, false, u32::MAX))
    );
    // DS Child Zone No Data Error
    let child = nsec("example", "a.example", &[DNS_TYPE_SOA, DNS_TYPE_NS], 100);
    assert_eq!(
        test(&[&child], DNS_TYPE_DS, "example"),
        Ok((NoRr, false, u32::MAX))
    );

    // A name that has others below it, but no records.
    let ent = nsec("x.example", "a.b.y.example", &[DNS_TYPE_A], 50);
    assert_eq!(
        test(&[&ent], DNS_TYPE_A, "b.y.example"),
        Ok((Nodata, true, 50))
    );
    assert_eq!(
        test(&[&ent], DNS_TYPE_A, "y.example"),
        Ok((Nodata, true, 50))
    );

    // Wildcard No Data Error
    let wildcard = nsec(
        "*.w.example",
        "x.w.example",
        &[DNS_TYPE_MX, DNS_TYPE_RRSIG],
        70,
    );
    wildcard.n_skip_labels_source.set(Some(1));
    assert_eq!(
        test(&[&wildcard], DNS_TYPE_AAAA, "a.z.w.example"),
        Ok((Nodata, true, 70))
    );
    let cname = nsec("ns3.example", "ns4.example", &[DNS_TYPE_CNAME], 70);
    assert_eq!(
        test(&[&cname], DNS_TYPE_A, "ns3.example"),
        Ok((Cname, true, 70))
    );

    // One that is not signed does not count.
    let unsigned = nsec("ns1.example", "ns2.example", &[DNS_TYPE_A], 300);
    unsigned.n_skip_labels_source.set(None);
    assert_eq!(
        test(&[&unsigned], DNS_TYPE_MX, "ns1.example"),
        Ok((NoRr, false, u32::MAX))
    );

    let mut a = answer(&[&apex]);
    dns_answer_add(&mut a, &b, 0, DnsAnswerFlags::empty(), None).unwrap();
    assert_eq!(
        dnssec_nsec_test(&a, &DnsResourceKey::new(IN, DNS_TYPE_A, "ml.example")),
        Ok((Nxdomain, false, 100))
    );
}

/// Not in upstream's test: the zone and the replies of RFC 5155, appendix A and B.
mod nsec3 {
    use super::*;

    fn nsec3(hash: &str, next: &str, t: &[u16]) -> Rc<DnsResourceRecord> {
        let nsec3 = Nsec3 {
            algorithm: NSEC3_ALGORITHM_SHA1,
            flags: 1,
            iterations: 12,
            salt: hex("aabbccdd"),
            next_hashed_name: sd_basic::hexdecoct::unbase32hexmem(next.to_uppercase(), false)
                .unwrap(),
            types: types(t),
        };
        let name = format!("{hash}.example");
        signed(
            rr(DNS_TYPE_NSEC3, &name, DnsRData::Nsec3(nsec3)),
            1,
            0,
            3600,
        )
    }

    const MX: &[u16] = &[DNS_TYPE_MX, DNS_TYPE_RRSIG];

    fn zone() -> Vec<Rc<DnsResourceRecord>> {
        [
            (
                "0p9mhaveqvm6t7vbl5lop2u3t2rp3tom",
                &[
                    DNS_TYPE_MX,
                    DNS_TYPE_DNSKEY,
                    DNS_TYPE_NS,
                    DNS_TYPE_SOA,
                    DNS_TYPE_RRSIG,
                ][..],
            ),
            (
                "2t7b4g4vsa5smi47k61mv5bv1a22bojr",
                &[DNS_TYPE_A, DNS_TYPE_RRSIG],
            ),
            (
                "2vptu5timamqttgl4luu9kg21e0aor3s",
                &[DNS_TYPE_A, DNS_TYPE_RRSIG],
            ),
            (
                "35mthgpgcu1qg68fab165klnsnk3dpvl",
                &[DNS_TYPE_NS, DNS_TYPE_DS, DNS_TYPE_RRSIG],
            ),
            ("b4um86eghhds6nea196smvmlo4ors995", MX),
            ("gjeqe526plbf1g8mklp59enfd789njgi", MX),
            (
                "ji6neoaepv8b5o6k4ev33abha8ht9fgc",
                &[DNS_TYPE_HINFO, DNS_TYPE_A, DNS_TYPE_RRSIG],
            ),
            ("k8udemvp1j2f7eg6jebps17vp3n8i58h", &[]),
            ("kohar7mbb8dc2ce8a9qvl8hon4k53uhi", &[]),
            (
                "q04jkcevqvmu85r014c7dkba38o0ji5r",
                &[DNS_TYPE_A, DNS_TYPE_RRSIG],
            ),
            ("r53bq7cc2uvmubfu5ocmm6pers9tk9en", MX),
            (
                "t644ebqk9bibcna874givr6joj62mlhv",
                &[DNS_TYPE_HINFO, DNS_TYPE_A],
            ),
        ]
        .into_iter()
        .collect::<Vec<_>>()
        .windows(2)
        .map(|w| nsec3(w[0].0, w[1].0, w[0].1))
        .collect()
    }

    /// Those with these hashes.
    fn reply(hashes: &[&str]) -> DnsAnswer {
        let zone = zone();
        let find = |hash: &&str| {
            zone.iter()
                .find(|rr| rr.key.name().starts_with(hash))
                .unwrap()
        };
        answer(&hashes.iter().map(find).collect::<Vec<_>>())
    }

    fn test(hashes: &[&str], type_: u16, name: &str) -> Result<(DnssecNsecResult, bool, u32)> {
        dnssec_nsec_test(&reply(hashes), &DnsResourceKey::new(IN, type_, name))
    }

    #[test]
    fn hashes() {
        if skip() {
            return;
        }
        let zone = zone();
        for (name, hash) in [
            ("example", "0p9mhaveqvm6t7vbl5lop2u3t2rp3tom"),
            ("a.example", "35mthgpgcu1qg68fab165klnsnk3dpvl"),
            ("ai.example", "gjeqe526plbf1g8mklp59enfd789njgi"),
            ("ns1.example", "2t7b4g4vsa5smi47k61mv5bv1a22bojr"),
            ("ns2.example", "q04jkcevqvmu85r014c7dkba38o0ji5r"),
            ("w.example", "k8udemvp1j2f7eg6jebps17vp3n8i58h"),
            ("*.w.example", "r53bq7cc2uvmubfu5ocmm6pers9tk9en"),
            ("x.w.example", "b4um86eghhds6nea196smvmlo4ors995"),
            ("y.w.example", "ji6neoaepv8b5o6k4ev33abha8ht9fgc"),
            ("x.y.w.example", "2vptu5timamqttgl4luu9kg21e0aor3s"),
            ("xx.example", "t644ebqk9bibcna874givr6joj62mlhv"),
        ] {
            let h = dnssec_nsec3_hash(&zone[0], name).unwrap();
            assert!(base32hexmem(h, false).eq_ignore_ascii_case(hash), "{name}");
        }
    }

    use DnssecNsecResult::*;

    /// The records have the opt-out bit, so that it is not clear that the name does not exist.
    #[test]
    fn name_error() {
        if skip() {
            return;
        }
        // Closest encloser, next closer name and wildcard
        let hashes = ["b4um86", "0p9mha", "35mthg"];
        assert_eq!(
            test(&hashes, DNS_TYPE_A, "a.c.x.w.example"),
            Ok((Optout, true, 3600))
        );

        // The same without that bit.
        let mut a = DnsAnswer::default();
        for item in &reply(&hashes) {
            let mut rr = item.rr.clone();
            let DnsRData::Nsec3(d) = &mut Rc::make_mut(&mut rr).rdata else {
                unreachable!()
            };
            d.flags = 0;
            dns_answer_add(&mut a, &rr, 0, item.flags, None).unwrap();
        }
        let key = DnsResourceKey::new(IN, DNS_TYPE_A, "a.c.x.w.example");
        assert_eq!(dnssec_nsec_test(&a, &key), Ok((Nxdomain, true, 3600)));
    }

    #[test]
    fn no_data_error() {
        if skip() {
            return;
        }
        assert_eq!(
            test(&["2t7b4g"], DNS_TYPE_MX, "ns1.example"),
            Ok((Nodata, true, 3600))
        );
        // An empty non-terminal
        assert_eq!(
            test(&["ji6neo"], DNS_TYPE_A, "y.w.example"),
            Ok((Found, true, 3600))
        );
        assert_eq!(
            test(&["k8udem"], DNS_TYPE_A, "w.example"),
            Ok((Nodata, true, 3600))
        );
        // Of the child for a DS record, and of the parent for another one
        assert_eq!(
            test(&["0p9mha"], DNS_TYPE_DS, "example"),
            Err(Errno::EBADMSG)
        );
        assert_eq!(
            test(&["35mthg"], DNS_TYPE_A, "a.example"),
            Err(Errno::EBADMSG)
        );
        assert_eq!(
            test(&["35mthg"], DNS_TYPE_DS, "a.example"),
            Ok((Found, true, 3600))
        );
    }

    /// Referral to an Opt-Out Unsigned Zone
    #[test]
    fn opt_out() {
        if skip() {
            return;
        }
        assert_eq!(
            test(&["35mthg", "0p9mha"], DNS_TYPE_DS, "c.example"),
            Ok((Optout, true, 3600))
        );
        assert_eq!(
            test(&["0p9mha"], DNS_TYPE_DS, "c.example"),
            Ok((NoRr, false, u32::MAX))
        );
        assert_eq!(
            test(&["35mthg"], DNS_TYPE_DS, "c.example"),
            Ok((NoRr, false, u32::MAX))
        );
    }

    #[test]
    fn wildcard() {
        if skip() {
            return;
        }
        // x.y.w.example does not exist, so that a.z.w.example can be from *.w.example.
        let name = "a.z.w.example";
        let proof = reply(&["q04jkc"]);
        assert_eq!(
            dnssec_test_positive_wildcard(&proof, name, "w.example", "example"),
            Ok((true, true))
        );
        assert_eq!(
            dnssec_test_positive_wildcard(&reply(&["35mthg"]), name, "w.example", "example"),
            Ok((false, false))
        );
    }

    #[test]
    fn excessive_iterations() {
        if skip() {
            return;
        }
        let mut a = DnsAnswer::default();
        for item in &reply(&["2t7b4g"]) {
            let mut rr = item.rr.clone();
            let DnsRData::Nsec3(d) = &mut Rc::make_mut(&mut rr).rdata else {
                unreachable!()
            };
            d.iterations = 101;
            dns_answer_add(&mut a, &rr, 0, item.flags, None).unwrap();
        }
        let key = DnsResourceKey::new(IN, DNS_TYPE_MX, "ns1.example");
        assert_eq!(dnssec_nsec_test(&a, &key), Ok((NoRr, false, u32::MAX)));
    }
}

/// Not in upstream's test: RFC 4035, appendix B.6.
#[test]
fn dnssec_test_positive_wildcard_() {
    // From x.y.w.example to xx.example is a.z.w.example, and *.z.w.example and z.w.example as well.
    let nsec = nsec("x.y.w.example", "xx.example", &[DNS_TYPE_MX], 60);
    let test = |a: &DnsAnswer, name| dnssec_test_positive_wildcard(a, name, "w.example", "example");
    let a = answer(&[&nsec]);
    assert_eq!(test(&a, "a.z.w.example"), Ok((true, true)));
    assert_eq!(test(&a, "a.a.w.example"), Ok((false, false)));
    assert_eq!(
        test(&DnsAnswer::default(), "a.z.w.example"),
        Ok((false, false))
    );

    let mut a = DnsAnswer::default();
    dns_answer_add(&mut a, &nsec, 0, DnsAnswerFlags::empty(), None).unwrap();
    assert_eq!(test(&a, "a.z.w.example"), Ok((true, false)));
}

/// The part of test-resolve-tables.c that is about DNSSEC.
#[test]
fn tables() {
    for r in DnssecResult::ALL {
        assert_eq!(DnssecResult::from_string(r.as_str()), Some(*r));
    }
    for v in DnssecVerdict::ALL {
        assert_eq!(DnssecVerdict::from_string(v.as_str()), Some(*v));
    }
}
