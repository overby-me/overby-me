//! test-dns-rr.c

use sd_varlink::json::ParseFlags;

use super::*;

const IN: u16 = DNS_CLASS_IN;
const ANY: u16 = DNS_CLASS_ANY;
const WWW: &str = "www.example.com";

fn key(class: u16, type_: u16, name: &str) -> Rc<DnsResourceKey> {
    dns_resource_key_new(class, type_, name)
}

fn a_rr(class: u16, name: &str) -> Rc<DnsResourceRecord> {
    dns_resource_record_new_full(class, DNS_TYPE_A, name, DnsRData::A(V4))
}

fn rr(type_: u16, name: &str, rdata: DnsRData) -> Rc<DnsResourceRecord> {
    dns_resource_record_new_full(IN, type_, name, rdata)
}

const V4: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 127);
const V6: Ipv6Addr = Ipv6Addr::new(0xFF02, 0, 0, 0, 0, 0, 1, 3);

#[track_caller]
fn to_json_from_json(rr: &DnsResourceRecord) {
    let rr2 = dns_resource_record_from_json(&dns_resource_record_to_json(rr)).unwrap();
    assert_eq!(dns_resource_record_equal(rr, &rr2), Ok(true));
}

#[test]
fn dns_resource_record_rdata() {
    let w = WireFormat {
        data: b"abcdefghi".into(),
        rdata_offset: 3,
        canonical: false,
    };
    assert_eq!(w.rdata(), b"defghi");
}

#[test]
fn dns_resource_key_new_() {
    let key = key(IN, DNS_TYPE_A, WWW);
    assert_eq!((key.class, key.type_, key.name()), (IN, DNS_TYPE_A, WWW));
}

mod new_redirect {
    use super::*;

    #[track_caller]
    fn check(name: &str, (type_, from, to): (u16, &str, &str), expected: &str) {
        let key = key(IN, DNS_TYPE_A, name);
        let redirected =
            dns_resource_key_new_redirect(&key, &rr(type_, from, DnsRData::Ptr(to.into())))
                .unwrap();
        assert_eq!((redirected.class, redirected.type_), (IN, DNS_TYPE_A));
        assert_eq!(redirected.name(), expected);
    }

    const CNAME: (u16, &str, &str) = (DNS_TYPE_CNAME, WWW, "example.com");
    const DNAME: (u16, &str, &str) = (DNS_TYPE_DNAME, "example.com", "v2.example.com");

    #[test]
    fn cname() {
        check(WWW, CNAME, "example.com");
    }

    #[test]
    fn cname_no_match() {
        check("mail.example.com", CNAME, "example.com");
    }

    #[test]
    fn dname() {
        check(WWW, DNAME, "www.v2.example.com");
    }

    #[test]
    fn dname_no_match() {
        check("www.examples.com", DNAME, "www.examples.com");
    }
}

#[test]
fn dns_resource_key_new_append_suffix_root() {
    let source = key(IN, DNS_TYPE_A, WWW);
    for root in ["", "."] {
        let target = dns_resource_key_new_append_suffix(&source, root).unwrap();
        assert!(Rc::ptr_eq(&target, &source));
    }
}

#[test]
fn dns_resource_key_new_append_suffix_not_root() {
    let source = key(IN, DNS_TYPE_A, "www.example");
    let target = dns_resource_key_new_append_suffix(&source, "com").unwrap();
    assert!(!Rc::ptr_eq(&target, &source));
    assert_eq!(target.name(), WWW);
}

#[test]
fn dns_resource_key_is_address_() {
    for (type_, expected) in [
        (DNS_TYPE_A, true),
        (DNS_TYPE_AAAA, true),
        (DNS_TYPE_A6, false),
        (DNS_TYPE_CNAME, false),
    ] {
        assert_eq!(dns_resource_key_is_address(&key(IN, type_, WWW)), expected);
    }
}

#[test]
fn dns_resource_key_is_dnssd_ptr_() {
    for (type_, name, expected) in [
        (DNS_TYPE_PTR, "_tcp.local", true),
        (DNS_TYPE_PTR, "foo._tcp.local", true),
        (DNS_TYPE_PTR, "_udp.local", true),
        (DNS_TYPE_PTR, "bar._udp.local", true),
        (DNS_TYPE_A, "_tcp.local", false),
        (DNS_TYPE_PTR, "_abc.local", false),
        (DNS_TYPE_PTR, "foo_tcp.local", false),
    ] {
        let is = dns_resource_key_is_dnssd_ptr(&key(IN, type_, name));
        assert_eq!(is, expected, "{name}");
    }
}

#[test]
fn dns_resource_key_is_dnssd_two_label_ptr_() {
    for (type_, name, expected) in [
        (DNS_TYPE_PTR, "_tcp.local", false),
        (DNS_TYPE_PTR, "foo._tcp.local", true),
        (DNS_TYPE_PTR, "_udp.local", false),
        (DNS_TYPE_PTR, "bar._udp.local", true),
        (DNS_TYPE_A, "foo._tcp.local", false),
        (DNS_TYPE_PTR, "foo._abc.local", false),
        (DNS_TYPE_PTR, "foo_tcp.local", false),
    ] {
        let is = dns_resource_key_is_dnssd_two_label_ptr(&key(IN, type_, name));
        assert_eq!(is, expected, "{name}");
    }
}

mod key_equal {
    use super::*;

    #[track_caller]
    fn check(class: u16, type_: u16, name: &str, expected: bool) {
        let (a, b) = (key(IN, DNS_TYPE_A, WWW), key(class, type_, name));
        assert_eq!(dns_resource_key_equal(&a, &b), Ok(expected));
        assert_eq!(a == b, expected);
        assert_eq!(hash(&a) == hash(&b), expected);
    }

    #[test]
    fn same_pointer() {
        let a = key(IN, DNS_TYPE_A, WWW);
        assert_eq!(dns_resource_key_equal(&a, &a), Ok(true));
    }

    #[test]
    fn equal_name() {
        check(IN, DNS_TYPE_A, WWW, true);
    }

    #[test]
    fn case_insensitive_name() {
        check(IN, DNS_TYPE_A, "www.EXAMPLE.com", true);
    }

    #[test]
    fn trailing_dot() {
        check(IN, DNS_TYPE_A, "www.example.com.", true);
    }

    #[test]
    fn different_names() {
        check(IN, DNS_TYPE_A, "www.example.org", false);
    }

    #[test]
    fn different_classes() {
        check(ANY, DNS_TYPE_A, WWW, false);
    }

    #[test]
    fn different_types() {
        check(IN, DNS_TYPE_AAAA, WWW, false);
    }
}

fn hash<T: Hash>(t: &T) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

mod match_rr {
    use super::*;

    #[track_caller]
    fn check(key: (u16, u16, &str), type_: u16, search_domain: Option<&str>, e: Result<bool>) {
        let key = super::key(key.0, key.1, key.2);
        let rdata = match type_ {
            DNS_TYPE_AAAA => DnsRData::Aaaa(V6),
            _ => DnsRData::A(V4),
        };
        let r = dns_resource_key_match_rr(&key, &rr(type_, WWW, rdata), search_domain);
        assert_eq!(r, e);
    }

    #[test]
    fn simple() {
        check((IN, DNS_TYPE_A, WWW), DNS_TYPE_A, None, Ok(true));
    }

    #[test]
    fn any_class() {
        check((ANY, DNS_TYPE_A, WWW), DNS_TYPE_A, None, Ok(true));
    }

    #[test]
    fn any_type() {
        check((IN, DNS_TYPE_ANY, WWW), DNS_TYPE_A, None, Ok(true));
    }

    #[test]
    fn different_type() {
        check((IN, DNS_TYPE_A, WWW), DNS_TYPE_AAAA, None, Ok(false));
    }

    #[test]
    fn different_name() {
        check(
            (IN, DNS_TYPE_A, "www.other.com"),
            DNS_TYPE_A,
            None,
            Ok(false),
        );
    }

    #[test]
    fn case_insensitive_name() {
        check(
            (IN, DNS_TYPE_A, "www.EXAMPLE.com"),
            DNS_TYPE_A,
            None,
            Ok(true),
        );
    }

    #[test]
    fn escape_error() {
        let key = (IN, DNS_TYPE_A, "www.\\example.com");
        check(key, DNS_TYPE_A, None, Err(Errno::EINVAL));
    }

    const SHORT: (u16, u16, &str) = (IN, DNS_TYPE_A, "www.example");

    #[test]
    fn search_domain() {
        check(SHORT, DNS_TYPE_A, Some("com"), Ok(true));
    }

    #[test]
    fn no_search_domain() {
        check(SHORT, DNS_TYPE_A, None, Ok(false));
    }

    #[test]
    fn different_search_domain() {
        check(SHORT, DNS_TYPE_A, Some("org"), Ok(false));
    }
}

mod match_cname_or_dname {
    use super::*;

    #[track_caller]
    fn check(
        key: (u16, u16, &str),
        cname: (u16, &str),
        search_domain: Option<&str>,
        expected: bool,
    ) {
        let r = dns_resource_key_match_cname_or_dname(
            &super::key(key.0, key.1, key.2),
            &super::key(IN, cname.0, cname.1),
            search_domain,
        );
        assert_eq!(r, Ok(expected));
    }

    const CNAME: u16 = DNS_TYPE_CNAME;
    const DNAME: u16 = DNS_TYPE_DNAME;
    const A: u16 = DNS_TYPE_A;

    #[test]
    fn simple() {
        check((IN, A, WWW), (CNAME, WWW), None, true);
    }

    #[test]
    fn any_class() {
        check((ANY, A, WWW), (CNAME, WWW), None, true);
    }

    #[test]
    fn bad_type() {
        check((IN, DNS_TYPE_NSEC, WWW), (CNAME, WWW), None, false);
    }

    #[test]
    fn case_insensitive_cname() {
        check((IN, A, "www.EXAMPLE.com"), (CNAME, WWW), None, true);
    }

    #[test]
    fn prefix_cname() {
        check((IN, A, WWW), (CNAME, "example.com"), None, false);
    }

    #[test]
    fn suffix_cname() {
        check((IN, A, "example.com"), (CNAME, WWW), None, false);
    }

    #[test]
    fn search_domain_cname_pass() {
        check((IN, A, "www.example"), (CNAME, WWW), Some("com"), true);
    }

    #[test]
    fn search_domain_cname_fail() {
        check((IN, A, "www.example"), (CNAME, WWW), Some("org"), false);
    }

    #[test]
    fn case_insensitive_dname() {
        check((IN, A, "www.EXAMPLE.com"), (DNAME, WWW), None, true);
    }

    #[test]
    fn prefix_dname() {
        check((IN, A, WWW), (DNAME, "example.com"), None, true);
    }

    #[test]
    fn suffix_dname() {
        check((IN, A, "example.com"), (DNAME, WWW), None, false);
    }

    #[test]
    fn search_domain_dname_pass() {
        let dname = (DNAME, "example.com");
        check((IN, A, "www.example"), dname, Some("com"), true);
    }

    #[test]
    fn search_domain_dname_fail() {
        let dname = (DNAME, "example.com");
        check((IN, A, "www.example"), dname, Some("org"), false);
    }
}

mod match_soa {
    use super::*;

    #[track_caller]
    fn check(class: u16, name: &str, soa: (u16, &str), expected: bool) {
        let (key, soa) = (key(class, DNS_TYPE_A, name), key(IN, soa.0, soa.1));
        assert_eq!(dns_resource_key_match_soa(&key, &soa), Ok(expected));
    }

    #[test]
    fn simple() {
        check(IN, WWW, (DNS_TYPE_SOA, WWW), true);
    }

    #[test]
    fn any_class() {
        check(ANY, WWW, (DNS_TYPE_SOA, WWW), false);
    }

    #[test]
    fn bad_type() {
        check(IN, WWW, (DNS_TYPE_A, WWW), false);
    }

    #[test]
    fn child_domain() {
        check(IN, WWW, (DNS_TYPE_SOA, "example.com"), true);
    }

    #[test]
    fn parent_domain() {
        check(IN, "example.com", (DNS_TYPE_SOA, WWW), false);
    }
}

#[test]
fn dns_resource_key_to_string_() {
    let to_string = |class, type_, name| dns_resource_key_to_string(&key(class, type_, name));
    assert_eq!(
        to_string(IN, DNS_TYPE_CNAME, WWW),
        "www.example.com IN CNAME"
    );
    // Not in upstream's test.
    assert_eq!(to_string(7, 1234, ""), ". CLASS7 TYPE1234");
    assert_eq!(to_string(0, 0, "."), ". CLASS TYPE");
}

#[test]
fn dns_resource_key_from_json_() {
    let key = key(IN, DNS_TYPE_A, WWW);
    let copy = dns_resource_key_from_json(&dns_resource_key_to_json(&key)).unwrap();
    assert_eq!((copy.class, copy.type_, copy.name()), (IN, DNS_TYPE_A, WWW));
}

#[test]
fn dns_resource_key_reduce_same_pointer() {
    let mut a = key(IN, DNS_TYPE_A, WWW);
    let mut b = a.clone();
    assert!(dns_resource_key_reduce(&mut a, &mut b) && Rc::ptr_eq(&a, &b));
}

#[test]
fn dns_resource_key_reduce_same_values() {
    let (mut a, mut b) = (key(IN, DNS_TYPE_A, WWW), key(IN, DNS_TYPE_A, WWW));
    assert!(!Rc::ptr_eq(&a, &b));
    assert!(dns_resource_key_reduce(&mut a, &mut b) && Rc::ptr_eq(&a, &b));
}

#[test]
fn dns_resource_key_reduce_different_values() {
    let (mut a, mut b) = (key(IN, DNS_TYPE_A, "example.com"), key(IN, DNS_TYPE_A, WWW));
    assert!(!dns_resource_key_reduce(&mut a, &mut b) && !Rc::ptr_eq(&a, &b));
}

#[test]
fn dns_resource_key_reduce_refcount() {
    let (mut a, mut b) = (key(IN, DNS_TYPE_A, WWW), key(IN, DNS_TYPE_A, WWW));
    let (kept, _a) = (a.clone(), a.clone());
    let c = b.clone();
    assert!(dns_resource_key_reduce(&mut a, &mut b));
    assert!(Rc::ptr_eq(&a, &b) && Rc::ptr_eq(&a, &kept));
    assert_eq!((Rc::strong_count(&a), Rc::strong_count(&c)), (4, 1));
}

#[test]
fn dns_resource_record_new_address_ipv4() {
    let rr = dns_resource_record_new_address(V4.into(), WWW);
    assert_eq!((rr.key.class, rr.key.type_), (IN, DNS_TYPE_A));
    assert_eq!((rr.key.name(), rr.a()), (WWW, Some(&V4)));
    to_json_from_json(&rr);
}

#[test]
fn dns_resource_record_new_address_ipv6() {
    let rr = dns_resource_record_new_address(V6.into(), WWW);
    assert_eq!((rr.key.class, rr.key.type_), (IN, DNS_TYPE_AAAA));
    assert_eq!((rr.key.name(), rr.aaaa()), (WWW, Some(&V6)));
    to_json_from_json(&rr);
}

#[test]
fn dns_resource_record_new_reverse_() {
    let rr = dns_resource_record_new_reverse(V4.into(), WWW);
    assert_eq!((rr.key.class, rr.key.type_), (IN, DNS_TYPE_PTR));
    assert_eq!(rr.key.name(), "127.1.168.192.in-addr.arpa");
    assert_eq!(rr.ptr(), Some(WWW));
}

mod equal {
    use super::*;

    #[track_caller]
    fn check(a: &DnsResourceRecord, b: &DnsResourceRecord, expected: bool) {
        assert_eq!(dns_resource_record_equal(a, b), Ok(expected));
        assert_eq!(a == b, expected);
        assert!(!expected || hash(a) == hash(b));
    }

    #[test]
    fn same_pointer() {
        let a = a_rr(IN, WWW);
        check(&a, &a, true);
    }

    #[test]
    fn equal_name() {
        check(&a_rr(IN, WWW), &a_rr(IN, WWW), true);
    }

    #[test]
    fn case_insensitive_name() {
        check(&a_rr(IN, WWW), &a_rr(IN, "www.EXAMPLE.com"), true);
    }

    #[test]
    fn trailing_dot() {
        check(&a_rr(IN, WWW), &a_rr(IN, "www.example.com."), true);
    }

    #[test]
    fn different_names() {
        check(&a_rr(IN, WWW), &a_rr(IN, "www.example.org"), false);
    }

    #[test]
    fn different_classes() {
        check(&a_rr(IN, WWW), &a_rr(ANY, WWW), false);
    }

    #[test]
    fn different_types() {
        let b = rr(DNS_TYPE_AAAA, WWW, DnsRData::Aaaa(V6));
        check(&a_rr(IN, WWW), &b, false);
    }

    /// One test for each change that is made to a copy of a record, and whether both are equal then.
    macro_rules! copies {
        ($($module:ident: $variant:ident($type:expr, $name:expr, $data:expr) {
            $($test:ident: |$d:ident| $change:expr => $expected:expr;)+
        })+) => { $(
            mod $module {
                use super::*;

                $(#[test]
                fn $test() {
                    let a = rr($type, $name, DnsRData::$variant($data));
                    let mut b = (*a).clone();
                    #[allow(irrefutable_let_patterns)]
                    let DnsRData::$variant($d) = &mut b.rdata else { unreachable!() };
                    #[allow(clippy::unused_unit)]
                    { $change; }
                    check(&a, &b, $expected);
                })+
            }
        )+ };
    }

    fn soa() -> Soa {
        Soa {
            mname: "ns.example.com".into(),
            rname: "admin.example.com".into(),
            serial: 1111111111,
            refresh: 86400,
            retry: 7200,
            expire: 4000000,
            minimum: 3600,
        }
    }

    fn hinfo() -> Hinfo {
        Hinfo {
            cpu: "intel x64".into(),
            os: "linux".into(),
        }
    }

    fn mx() -> Mx {
        Mx {
            priority: 10,
            exchange: "mail.example.com".into(),
        }
    }

    fn txt() -> Vec<DnsTxtItem> {
        vec![b"the quick brown fox and so on".into()]
    }

    fn loc() -> Loc {
        Loc {
            version: 0,
            size: 0x29,
            horiz_pre: 0x34,
            vert_pre: 0x53,
            latitude: 2332887285,
            longitude: 2146974024,
            altitude: 10000000,
        }
    }

    fn srv() -> Srv {
        Srv {
            name: "mail.example.com".into(),
            priority: 10,
            weight: 5,
            port: 587,
        }
    }

    const E164: &str = "4.3.2.1.5.5.5.0.0.8.1.e164.arpa";

    fn naptr() -> Naptr {
        Naptr {
            order: 102,
            preference: 10,
            flags: "U".into(),
            services: "E2U+sip".into(),
            regexp: "!^.*$!sip:customer-service@example.com!".into(),
            replacement: "_sip._udp.example.com".into(),
        }
    }

    fn rrsig() -> Rrsig {
        Rrsig {
            type_covered: DNS_TYPE_A,
            algorithm: DNSSEC_ALGORITHM_ECC,
            labels: 3,
            original_ttl: 3600,
            expiration: 1720361303,
            inception: 1717769303,
            key_tag: 0x1234,
            signer: "example.com".into(),
            signature: vec![0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10],
        }
    }

    const WSS: &str = "_443._wss.example.com";

    fn svcb(params: &[(u16, &[u8])]) -> Svcb {
        Svcb {
            priority: 9,
            target_name: "sock.example.com".into(),
            params: super::params(params),
        }
    }

    const ALPN: (u16, &[u8]) = (DNS_SVC_PARAM_KEY_ALPN, b"\x09websocket");
    const EMPTY: (u16, &[u8]) = (99, b"");

    copies! {
        a: A(DNS_TYPE_A, WWW, V4) {
            copy: |_d| () => true;
            fail: |d| *d = Ipv4Addr::new(192, 168, 1, 128) => false;
        }
        aaaa: Aaaa(DNS_TYPE_AAAA, WWW, V6) {
            copy: |_d| () => true;
            fail: |d| *d = Ipv6Addr::new(0xFF02, 0, 0, 0, 0, 0, 1, 4) => false;
        }
        ns: Ptr(DNS_TYPE_NS, WWW, "ns1.example.com".into()) {
            copy: |_d| () => true;
            fail: |d| *d = "ns2.example.com".into() => false;
        }
        cname: Ptr(DNS_TYPE_CNAME, WWW, "example.com".into()) {
            copy: |_d| () => true;
            fail: |d| *d = "example.orb".into() => false;
        }
        dname: Ptr(DNS_TYPE_DNAME, WWW, "example.com".into()) {
            copy: |_d| () => true;
            fail: |d| *d = "example.orb".into() => false;
        }
        soa_: Soa(DNS_TYPE_SOA, WWW, soa()) {
            copy: |_d| () => true;
            bad_mname: |d| d.mname = "ns.example.org".into() => false;
            bad_rname: |d| d.rname = "admin.example.org".into() => false;
            bad_serial: |d| d.serial = 1111111112 => false;
            bad_refresh: |d| d.refresh = 86401 => false;
            bad_retry: |d| d.retry = 7201 => false;
            bad_expire: |d| d.expire = 4000001 => false;
            bad_minimum: |d| d.minimum = 3601 => false;
        }
        ptr: Ptr(DNS_TYPE_PTR, "127.1.168.192.in-addr-arpa", "example.com".into()) {
            copy: |_d| () => true;
            fail: |d| *d = "example.org".into() => false;
        }
        hinfo_: Hinfo(DNS_TYPE_HINFO, WWW, hinfo()) {
            copy: |_d| () => true;
            case_insensitive: |d| *d = Hinfo { cpu: "INTEL x64".into(), os: "LINUX".into() } => true;
            bad_cpu: |d| d.cpu = "arm64".into() => false;
            bad_os: |d| d.os = "windows".into() => false;
        }
        mx_: Mx(DNS_TYPE_MX, WWW, mx()) {
            copy: |_d| () => true;
            bad_priority: |d| d.priority = 9 => false;
            bad_exchange: |d| d.exchange = "mail.example.org".into() => false;
        }
        txt_: Txt(DNS_TYPE_TXT, WWW, txt()) {
            copy: |_d| () => true;
            missing: |d| *d = dns_txt_item_new_empty() => false;
            different_text: |d| d[0] = b"jumped over, etc".into() => false;
        }
        loc_: Loc(DNS_TYPE_LOC, WWW, loc()) {
            copy: |_d| () => true;
            bad_size: |d| d.size = 0x28 => false;
            bad_horiz_pre: |d| d.horiz_pre = 0x35 => false;
            vert_pre: |d| d.vert_pre = 0x54 => false;
            bad_latitude: |d| d.latitude = 2332887286 => false;
            bad_longitude: |d| d.longitude = 2146974023 => false;
            bad_altitude: |d| d.altitude = 10000001 => false;
        }
        srv_: Srv(DNS_TYPE_SRV, WWW, srv()) {
            copy: |_d| () => true;
            bad_name: |d| d.name = "example.com".into() => false;
            bad_priority: |d| d.priority = 9 => false;
            bad_weight: |d| d.weight = 6 => false;
            bad_port: |d| d.port = 588 => false;
        }
        naptr_: Naptr(DNS_TYPE_NAPTR, E164, naptr()) {
            copy: |_d| () => true;
            bad_order: |d| d.order = 103 => false;
            bad_preference: |d| d.preference = 9 => false;
            bad_flags: |d| d.flags = "S".into() => false;
            bad_services: |d| d.services = "E2U-sip".into() => false;
            bad_regexp: |d| d.regexp = "a*".into() => false;
            bad_replacement: |d| d.replacement = "_sip._udp.example.org".into() => false;
        }
        rrsig_: Rrsig(DNS_TYPE_RRSIG, WWW, rrsig()) {
            copy: |_d| () => true;
            bad_type_covered: |d| d.type_covered = DNS_TYPE_AAAA => false;
            bad_algorithm: |d| d.algorithm = DNSSEC_ALGORITHM_DSA => false;
            bad_labels: |d| d.labels = 2 => false;
            bad_original_ttl: |d| d.original_ttl = 3601 => false;
            bad_expiration: |d| d.expiration += 1 => false;
            bad_inception: |d| d.inception -= 1 => false;
            bad_key_tag: |d| d.key_tag = 0x4321 => false;
            bad_signer: |d| d.signer = WWW.into() => false;
            bad_signature: |d| d.signature.truncate(7) => false;
        }
        svcb_: Svcb(DNS_TYPE_SVCB, WSS, svcb(&[ALPN, EMPTY])) {
            copy: |_d| () => true;
            bad_priority: |d| d.priority = 8 => false;
            bad_target_name: |d| d.target_name = "other.example.com".into() => false;
            param_missing: |d| d.params.truncate(1) => false;
        }
        svcb_with_one_parameter: Svcb(DNS_TYPE_SVCB, WSS, svcb(&[ALPN])) {
            param_extra: |d| d.params.extend(params(&[EMPTY])) => false;
            param_different: |d| d.params[0].value = b"\x04xmpp".into() => false;
        }
    }

    #[test]
    fn json_of_the_copies() {
        for (type_, name) in [
            (DNS_TYPE_CNAME, WWW),
            (DNS_TYPE_PTR, "127.1.168.192.in-addr-arpa"),
        ] {
            to_json_from_json(&rr(type_, name, DnsRData::Ptr("example.com".into())));
        }
    }
}

fn params(params: &[(u16, &[u8])]) -> Vec<DnsSvcParam> {
    params
        .iter()
        .map(|(key, value)| DnsSvcParam {
            key: *key,
            value: value.to_vec(),
        })
        .collect()
}

fn soa() -> Soa {
    Soa {
        mname: "ns0.example.com".into(),
        rname: "ns0.example.com".into(),
        serial: 1111111111,
        refresh: 86400,
        retry: 7200,
        expire: 4000000,
        minimum: 3600,
    }
}

mod to_string {
    use super::*;

    #[track_caller]
    fn check(type_: u16, name: &str, rdata: DnsRData, expected: &str) {
        let rr = rr(type_, name, rdata);
        assert_eq!(dns_resource_record_to_string(&rr), expected);
    }

    #[test]
    fn a() {
        check(
            DNS_TYPE_A,
            WWW,
            DnsRData::A(V4),
            "www.example.com IN A 192.168.1.127",
        );
    }

    #[test]
    fn aaaa() {
        check(
            DNS_TYPE_AAAA,
            WWW,
            DnsRData::Aaaa(V6),
            "www.example.com IN AAAA ff02::1:3",
        );
    }

    #[test]
    fn ns() {
        check(
            DNS_TYPE_NS,
            WWW,
            DnsRData::Ptr("ns1.example.com".into()),
            "www.example.com IN NS ns1.example.com",
        );
    }

    #[test]
    fn cname() {
        check(
            DNS_TYPE_CNAME,
            WWW,
            DnsRData::Ptr("example.com".into()),
            "www.example.com IN CNAME example.com",
        );
    }

    #[test]
    fn soa() {
        check(
            DNS_TYPE_SOA,
            WWW,
            DnsRData::Soa(super::soa()),
            "www.example.com IN SOA ns0.example.com ns0.example.com 1111111111 86400 7200 4000000 \
             3600",
        );
    }

    #[test]
    fn ptr() {
        let rr = dns_resource_record_new_reverse(V4.into(), WWW);
        assert_eq!(
            rr.to_string(),
            "127.1.168.192.in-addr.arpa IN PTR www.example.com"
        );
    }

    #[test]
    fn hinfo() {
        check(
            DNS_TYPE_HINFO,
            WWW,
            DnsRData::Hinfo(Hinfo {
                cpu: "Intel x64".into(),
                os: "GNU/Linux".into(),
            }),
            "www.example.com IN HINFO Intel x64 GNU/Linux",
        );
    }

    #[test]
    fn mx() {
        check(
            DNS_TYPE_MX,
            "mail.example.com",
            DnsRData::Mx(Mx {
                priority: 6,
                exchange: "exchange.example.com".into(),
            }),
            "mail.example.com IN MX 6 exchange.example.com",
        );
    }

    #[test]
    fn srv() {
        check(
            DNS_TYPE_SRV,
            "_ldap._tcp.example.com",
            DnsRData::Srv(Srv {
                name: "cloud.example.com".into(),
                priority: 17185,
                weight: 25976,
                port: 389,
            }),
            "_ldap._tcp.example.com IN SRV 17185 25976 389 cloud.example.com",
        );
    }

    #[test]
    fn svcb() {
        let ipv6 = b"\xf2\x34\x32\x2e\xb8\x25\x38\x35\x2f\xd7\xdb\x7b\x28\x7e\x60\xbb";
        check(
            DNS_TYPE_SVCB,
            "_443._wss.example.com",
            DnsRData::Svcb(Svcb {
                priority: 9,
                target_name: "sock.example.com".into(),
                params: params(&[
                    (DNS_SVC_PARAM_KEY_MANDATORY, b"\x00\x01\x00\x03"),
                    (DNS_SVC_PARAM_KEY_ALPN, b"\x09websocket"),
                    (DNS_SVC_PARAM_KEY_NO_DEFAULT_ALPN, b""),
                    (DNS_SVC_PARAM_KEY_PORT, b"\x01\xbb"),
                    (
                        DNS_SVC_PARAM_KEY_IPV4HINT,
                        b"\x72\x84\xfd\x3a\x48\xbc\xc7\xc0",
                    ),
                    (DNS_SVC_PARAM_KEY_IPV6HINT, ipv6),
                    (99, b""),
                ]),
            }),
            "_443._wss.example.com IN SVCB 9 sock.example.com mandatory=\"\\000\\001\\000\\003\" \
             alpn=\"websocket\" no-default-alpn port=443 ipv4hint=114.132.253.58,72.188.199.192 \
             ipv6hint=f234:322e:b825:3835:2fd7:db7b:287e:60bb key99",
        );
    }
}

#[test]
fn dns_resource_record_to_json_soa() {
    let j = dns_resource_record_to_json(&rr(
        DNS_TYPE_SOA,
        WWW,
        DnsRData::Soa(Soa {
            rname: "hostmaster.example.com".into(),
            ..soa()
        }),
    ));
    assert_eq!(j["mname"], "ns0.example.com");
    assert_eq!(j["rname"], "hostmaster.example.com");
    assert_eq!(j["serial"], 1111111111);
    assert_eq!(j["refresh"], 86400);
    assert_eq!(j["retry"], 7200);
    assert_eq!(j["expire"], 4000000);
    assert_eq!(j["minimum"], 3600);
}

#[test]
fn dns_resource_record_to_json_openpgpkey() {
    let rr = rr(
        DNS_TYPE_OPENPGPKEY,
        WWW,
        DnsRData::Generic(vec![0, 1, 2, 3]),
    );
    let j = dns_resource_record_to_json(&rr);
    assert_eq!(j["key"]["type"], DNS_TYPE_OPENPGPKEY);
    assert_eq!(j["data"], "AAECAw==");
}

#[test]
fn dns_resource_record_to_wire_format_() {
    let rr = rr(DNS_TYPE_CNAME, WWW, DnsRData::Ptr("example.com".into()));
    rr.ttl.set(3600);
    let w = dns_resource_record_to_wire_format(&rr, true).unwrap();
    let expected = [
        &b"\x03www\x07example\x03com\x00"[..],
        b"\x00\x05\x00\x01\x00\x00\x0e\x10",
        b"\x00\x0d\x07example\x03com\x00",
    ]
    .concat();
    assert_eq!(w.data, expected);
    assert_eq!((w.rdata_offset, w.canonical), (27, true));
}

fn prepare_rrsig(name: &str) -> Rc<DnsResourceRecord> {
    let rrsig = Rrsig {
        type_covered: DNS_TYPE_A,
        algorithm: DNSSEC_ALGORITHM_ECC,
        labels: 1,
        original_ttl: 3600,
        expiration: 1720361303,
        inception: 1717769303,
        key_tag: 0x1234,
        signer: "example.com".into(),
        signature: Vec::new(),
    };
    let rr = rr(DNS_TYPE_RRSIG, name, DnsRData::Rrsig(rrsig));
    rr.ttl.set(3600);
    // As dnssec_rrsig_prepare() does.
    rr.n_skip_labels_signer.set(Some(1));
    rr.n_skip_labels_source.set(Some(2));
    rr
}

#[test]
fn dns_resource_record_signer_() {
    let rr = prepare_rrsig(WWW);
    assert_eq!(dns_resource_record_signer(&rr), Ok("example.com"));
}

#[test]
fn dns_resource_record_is_signer_() {
    let rr = prepare_rrsig(WWW);
    assert_eq!(dns_resource_record_is_signer(&rr, "example.com"), Ok(true));
    assert_eq!(dns_resource_record_is_signer(&rr, WWW), Ok(false));
    assert_eq!(dns_resource_record_is_signer(&rr, "com"), Ok(false));
}

#[test]
fn dns_resource_record_source_() {
    let rr = prepare_rrsig(WWW);
    assert_eq!(dns_resource_record_source(&rr), Ok("com"));
}

#[test]
fn dns_resource_record_is_synthetic_() {
    let rr = prepare_rrsig(WWW);
    let check = |rr: &DnsResourceRecord, n, expected| {
        rr.n_skip_labels_source.set(n);
        assert_eq!(dns_resource_record_is_synthetic(rr), expected);
    };
    check(&rr, Some(2), Ok(true));
    check(&rr, None, Err(Errno::ENODATA));
    check(&rr, Some(0), Ok(false));
    check(&rr, Some(1), Ok(true));
    check(&prepare_rrsig("*.example.com"), Some(1), Ok(false));
}

#[test]
fn dns_resource_record_clamp_ttl_in_place() {
    let mut rr = a_rr(IN, WWW);
    let orig = Rc::as_ptr(&rr);
    rr.ttl.set(3600);

    assert_eq!(dns_resource_record_clamp_ttl(&mut rr, 4800), Ok(false));
    assert_eq!(rr.ttl.get(), 3600);
    let before = dns_resource_record_to_wire_format(&rr, false).unwrap();

    assert_eq!(dns_resource_record_clamp_ttl(&mut rr, 2400), Ok(true));
    assert_eq!(rr.ttl.get(), 2400);
    let after = dns_resource_record_to_wire_format(&rr, false).unwrap();
    assert_eq!(after.data.len(), before.data.len());
    assert_ne!(after.data, before.data);
    assert_eq!(Rc::as_ptr(&rr), orig);
}

#[test]
fn dns_resource_record_clamp_ttl_copy() {
    let mut rr = a_rr(IN, WWW);
    let orig = rr.clone();
    rr.ttl.set(3600);
    assert_eq!(dns_resource_record_clamp_ttl(&mut rr, 4800), Ok(false));
    assert_eq!(rr.ttl.get(), 3600);
    assert_eq!(dns_resource_record_clamp_ttl(&mut rr, 2400), Ok(true));
    assert_eq!((rr.ttl.get(), orig.ttl.get()), (2400, 3600));
    assert!(!Rc::ptr_eq(&rr, &orig));
}

#[test]
fn from_bad_json() {
    let (n63, n64) = ("a".repeat(63), "a".repeat(64));
    let with_address = |name: &str| {
        format!("{{\"key\":{{\"name\":\"{name}\",\"type\":1}},\"address\":[1,2,3,4]}}")
    };
    for (text, expected) in [
        ("{}".to_owned(), Some(Errno::EBADMSG)),
        (r#"{"key":{}}"#.into(), Some(Errno::ENXIO)),
        (
            r#"{"key":{"name":"foobar","type":9}}"#.into(),
            Some(Errno::EOPNOTSUPP),
        ),
        (r#"{"key":{"name":"foobar"}}"#.into(), Some(Errno::ENXIO)),
        (r#"{"key":{"type":9}}"#.into(), Some(Errno::ENXIO)),
        (
            r#"{"key":{"name":"foobar","type":1}}"#.into(),
            Some(Errno::ENXIO),
        ),
        (with_address("foobar"), None),
        (with_address(&n63), None),
        (with_address(&n64), Some(Errno::EBADMSG)),
        (with_address("a.a"), None),
        (with_address("a..a"), Some(Errno::EBADMSG)),
    ] {
        let j = json::parse(&text, ParseFlags::empty()).unwrap();
        assert_eq!(dns_resource_record_from_json(&j).err(), expected, "{text}");
    }
}

/// Records of all types, as in upstream's `*.pkts` files: each after its length.
fn all_types() -> Vec<Rc<DnsResourceRecord>> {
    let mut d = &include_bytes!("all_types.pkts")[..];
    let mut rrs = Vec::new();
    while let Some((size, rest)) = d.split_first_chunk() {
        let (raw, rest) = rest.split_at(u64::from_le_bytes(*size) as usize);
        rrs.push(dns_resource_record_new_from_raw(raw).unwrap());
        d = rest;
    }
    rrs
}

/// Not in upstream's test: against what its test-dns-packet prints when it is compiled from C.
#[test]
fn all_types_to_string() {
    if columns() != 80 {
        eprintln!("skipped: the text is for a terminal of 80 columns");
        return;
    }
    let text: String = all_types().iter().map(|rr| format!("{rr}\n")).collect();
    assert_eq!(text, include_str!("all_types.txt"));
}

/// Not in upstream's test.
#[test]
fn all_types_to_wire_format() {
    for rr in all_types() {
        for canonical in [false, true] {
            let w = dns_resource_record_to_wire_format(&rr, canonical).unwrap();
            let copy = dns_resource_record_new_from_raw(&w.data).unwrap();
            assert_eq!(dns_resource_record_equal(&rr, &copy), Ok(true), "{rr}");
            assert_eq!(hash(&*rr), hash(&*copy));
            assert_eq!(copy.ttl.get(), 300);
        }
    }
}

/// Not in upstream's test: against the definition of the interface.
#[test]
fn all_types_to_json() {
    use sd_varlink::interfaces::varlink_io_systemd_resolve::{
        METHOD_RESOLVE_RECORD, VL_INTERFACE_IO_SYSTEMD_RESOLVE,
    };
    use sd_varlink::sd_varlink_idl::varlink_idl_validate_method_reply;

    for rr in all_types() {
        let w = dns_resource_record_to_wire_format(&rr, false).unwrap();
        let j = dns_resource_record_to_json(&rr);
        assert_eq!(j.is_null(), rr.key.type_ == 4711);
        let record = Builder::new().non_null("rr", j).base64("raw", &w.data);
        let reply = Builder::new()
            .pair("rrs", vec![Value::from(record)])
            .unsigned("flags", 0u32)
            .build();
        let valid = varlink_idl_validate_method_reply(
            &VL_INTERFACE_IO_SYSTEMD_RESOLVE,
            &METHOD_RESOLVE_RECORD,
            &reply,
            Default::default(),
        );
        assert!(valid.is_ok(), "{valid:?}: {rr}");
    }
}
