//! `src/shared/dns-rr.c`: records and the keys they are found by.
//!
//! [`DnsResourceKey`] has the `Eq` and `Hash` of `dns_resource_key_hash_ops`, and [`DnsResourceRecord`] those of
//! `dns_resource_record_hash_ops`, which leave out the lifetime. Both are to be shared as `Rc`.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::fmt::{self, Display, Formatter};
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::rc::Rc;

use sd_basic::bitmap::Bitmap;
use sd_basic::escape::{cescape, decescape, octescape};
use sd_basic::hexdecoct::{base32hexmem, base64_append, hexmem};
use sd_basic::in_addr_util::{in_addr_is_link_local, in_addr_to_string};
use sd_basic::terminal_util::columns;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, localtime_or_gmtime_usec};
use sd_basic::{Errno, Result, log_debug};
use sd_varlink::dispatch_table;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, MANDATORY, Value, VariantType,
};

use crate::dns_answer::DnsAnswerFlags;
use crate::dns_domain::{
    DnsLabelFlags, dns_name_change_suffix, dns_name_compare_func, dns_name_concat,
    dns_name_endswith, dns_name_equal, dns_name_hash_func, dns_name_is_root, dns_name_is_valid,
    dns_name_parent, dns_name_reverse, dns_name_skip, dns_name_startswith,
};
use crate::dns_packet::*;
use crate::dns_type::*;

pub const DNSKEY_FLAG_SEP: u16 = 1 << 0;
pub const DNSKEY_FLAG_REVOKE: u16 = 1 << 7;
pub const DNSKEY_FLAG_ZONE_KEY: u16 = 1 << 8;

/// The highest bit of the class in mDNS: flush the cache in a record, and please reply by unicast in a question.
pub const MDNS_RR_CACHE_FLUSH_OR_QU: u16 = 1 << 15;

/// Numbers with a name each. Those without one are printed as numbers.
macro_rules! numbers {
    ($($to_string_alloc:ident, $from_string:ident { $($name:ident = $value:literal, $text:literal;)+ })+) => { $(
        $(pub const $name: u8 = $value;)+

        pub fn $to_string_alloc(i: u8) -> String {
            match i {
                $($name => $text.to_owned(),)+
                _ => i.to_string(),
            }
        }

        /// By name or by number.
        pub fn $from_string(s: &str) -> Option<u8> {
            match s {
                $($text => Some($name),)+
                _ => sd_basic::parse_util::safe_atou(s).ok()?.try_into().ok(),
            }
        }
    )+ };
}

numbers! {
    // http://tools.ietf.org/html/rfc4034#appendix-A.1 and
    // https://www.iana.org/assignments/dns-sec-alg-numbers/dns-sec-alg-numbers.xhtml
    dnssec_algorithm_to_string_alloc, dnssec_algorithm_from_string {
        DNSSEC_ALGORITHM_RSAMD5 = 1, "RSAMD5";
        DNSSEC_ALGORITHM_DH = 2, "DH";
        DNSSEC_ALGORITHM_DSA = 3, "DSA";
        DNSSEC_ALGORITHM_ECC = 4, "ECC";
        DNSSEC_ALGORITHM_RSASHA1 = 5, "RSASHA1";
        DNSSEC_ALGORITHM_DSA_NSEC3_SHA1 = 6, "DSA-NSEC3-SHA1";
        DNSSEC_ALGORITHM_RSASHA1_NSEC3_SHA1 = 7, "RSASHA1-NSEC3-SHA1";
        DNSSEC_ALGORITHM_RSASHA256 = 8, "RSASHA256";
        DNSSEC_ALGORITHM_RSASHA512 = 10, "RSASHA512";
        DNSSEC_ALGORITHM_ECC_GOST = 12, "ECC-GOST";
        DNSSEC_ALGORITHM_ECDSAP256SHA256 = 13, "ECDSAP256SHA256";
        DNSSEC_ALGORITHM_ECDSAP384SHA384 = 14, "ECDSAP384SHA384";
        DNSSEC_ALGORITHM_ED25519 = 15, "ED25519";
        DNSSEC_ALGORITHM_ED448 = 16, "ED448";
        DNSSEC_ALGORITHM_INDIRECT = 252, "INDIRECT";
        DNSSEC_ALGORITHM_PRIVATEDNS = 253, "PRIVATEDNS";
        DNSSEC_ALGORITHM_PRIVATEOID = 254, "PRIVATEOID";
    }

    // https://www.iana.org/assignments/ds-rr-types/ds-rr-types.xhtml
    dnssec_digest_to_string_alloc, dnssec_digest_from_string {
        DNSSEC_DIGEST_SHA1 = 1, "SHA-1";
        DNSSEC_DIGEST_SHA256 = 2, "SHA-256";
        DNSSEC_DIGEST_GOST_R_34_11_94 = 3, "GOST_R_34.11-94";
        DNSSEC_DIGEST_SHA384 = 4, "SHA-384";
    }

    // https://www.iana.org/assignments/dns-sshfp-rr-parameters/dns-sshfp-rr-parameters.xhtml, as the next one
    sshfp_algorithm_to_string_alloc, sshfp_algorithm_from_string {
        SSHFP_ALGORITHM_RSA = 1, "RSA";
        SSHFP_ALGORITHM_DSA = 2, "DSA";
        SSHFP_ALGORITHM_ECDSA = 3, "ECDSA";
        SSHFP_ALGORITHM_ED25519 = 4, "Ed25519";
        SSHFP_ALGORITHM_ED448 = 6, "Ed448";
    }

    sshfp_key_type_to_string_alloc, sshfp_key_type_from_string {
        SSHFP_KEY_TYPE_SHA1 = 1, "SHA-1";
        SSHFP_KEY_TYPE_SHA256 = 2, "SHA-256";
    }
}

/// <https://www.iana.org/assignments/dnssec-nsec3-parameters/dnssec-nsec3-parameters.xhtml>
pub const NSEC3_ALGORITHM_SHA1: u8 = 1;

/// What a question asks for and a record belongs to.
///
/// C's `DNS_RESOURCE_KEY_CONST()`, for a quick lookup, is [`DnsResourceKey::new`] without an `Rc` around it.
#[derive(Clone, Debug)]
pub struct DnsResourceKey {
    pub class: u16,
    pub type_: u16,
    name: String,
}

impl DnsResourceKey {
    pub fn new(class: u16, type_: u16, name: impl Into<String>) -> Self {
        Self {
            class,
            type_,
            name: name.into(),
        }
    }

    /// `dns_resource_key_name()`: the root is a dot, never empty.
    pub fn name(&self) -> &str {
        if self.name.is_empty() {
            "."
        } else {
            &self.name
        }
    }

    /// `dns_key_is_shared()`: whether several hosts may have records of this kind for a name, in mDNS.
    pub fn is_shared(&self) -> bool {
        self.type_ == DNS_TYPE_PTR
    }
}

/// `dns_resource_key_compare_func()`
impl Ord for DnsResourceKey {
    fn cmp(&self, other: &Self) -> Ordering {
        dns_name_compare_func(self.name(), other.name())
            .then_with(|| (self.type_, self.class).cmp(&(other.type_, other.class)))
    }
}

impl PartialOrd for DnsResourceKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for DnsResourceKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for DnsResourceKey {}

/// `dns_resource_key_hash_func()`
impl Hash for DnsResourceKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        dns_name_hash_func(self.name(), state);
        (self.class, self.type_).hash(state);
    }
}

/// `dns_resource_key_to_string()`: what has no name is a number as in RFC 3597, section 5.
impl Display for DnsResourceKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let number = |prefix, name: Option<&str>, n: u16| match name {
            Some(name) => name.to_owned(),
            // As printf's "%.0u" does.
            None if n == 0 => String::from(prefix),
            None => format!("{prefix}{n}"),
        };
        write!(
            f,
            "{} {} {}",
            self.name(),
            number("CLASS", dns_class_to_string(self.class), self.class),
            number("TYPE", dns_type_to_string(self.type_), self.type_)
        )
    }
}

/// One of the strings of a TXT record, of any bytes.
pub type DnsTxtItem = Vec<u8>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DnsSvcParam {
    pub key: u16,
    /// As in the packet: addresses, for example, one after the other.
    pub value: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct Srv {
    pub name: String,
    pub priority: u16,
    pub weight: u16,
    pub port: u16,
}

#[derive(Clone, Debug, Default)]
pub struct Hinfo {
    pub cpu: String,
    pub os: String,
}

#[derive(Clone, Debug, Default)]
pub struct Soa {
    pub mname: String,
    pub rname: String,
    pub serial: u32,
    pub refresh: u32,
    pub retry: u32,
    pub expire: u32,
    pub minimum: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Mx {
    pub exchange: String,
    pub priority: u16,
}

/// RFC 1876
#[derive(Clone, Debug, Default)]
pub struct Loc {
    pub version: u8,
    pub size: u8,
    pub horiz_pre: u8,
    pub vert_pre: u8,
    pub latitude: u32,
    pub longitude: u32,
    pub altitude: u32,
}

/// RFC 4255, section 3.1
#[derive(Clone, Debug, Default)]
pub struct Sshfp {
    pub algorithm: u8,
    pub fptype: u8,
    pub fingerprint: Vec<u8>,
}

/// RFC 4034, section 2.1
#[derive(Clone, Debug, Default)]
pub struct Dnskey {
    pub flags: u16,
    pub protocol: u8,
    pub algorithm: u8,
    pub key: Vec<u8>,
}

/// RFC 4034, section 3.1
#[derive(Clone, Debug, Default)]
pub struct Rrsig {
    pub signer: String,
    pub signature: Vec<u8>,
    pub type_covered: u16,
    pub algorithm: u8,
    pub labels: u8,
    pub original_ttl: u32,
    pub expiration: u32,
    pub inception: u32,
    pub key_tag: u16,
}

/// RFC 4034, section 4.1
#[derive(Clone, Debug, Default)]
pub struct Nsec {
    pub next_domain_name: String,
    pub types: Bitmap,
}

/// RFC 4034, section 5.1
#[derive(Clone, Debug, Default)]
pub struct Ds {
    pub key_tag: u16,
    pub algorithm: u8,
    pub digest_type: u8,
    pub digest: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct Nsec3 {
    pub algorithm: u8,
    pub flags: u8,
    pub iterations: u16,
    pub salt: Vec<u8>,
    pub next_hashed_name: Vec<u8>,
    pub types: Bitmap,
}

/// <https://tools.ietf.org/html/draft-ietf-dane-protocol-23>
#[derive(Clone, Debug, Default)]
pub struct Tlsa {
    pub cert_usage: u8,
    pub selector: u8,
    pub matching_type: u8,
    pub data: Vec<u8>,
}

/// RFC 9460
#[derive(Clone, Debug, Default)]
pub struct Svcb {
    pub priority: u16,
    pub target_name: String,
    pub params: Vec<DnsSvcParam>,
}

/// RFC 6844
#[derive(Clone, Debug, Default)]
pub struct Caa {
    pub flags: u8,
    pub tag: String,
    pub value: Vec<u8>,
}

/// RFC 2915
#[derive(Clone, Debug, Default)]
pub struct Naptr {
    pub order: u16,
    pub preference: u16,
    pub flags: String,
    pub services: String,
    pub regexp: String,
    pub replacement: String,
}

/// The union in C's record. The type in the key of the record says which one it is.
#[derive(Clone, Debug)]
pub enum DnsRData {
    Srv(Srv),
    /// Of PTR, NS, CNAME and DNAME: all are just a name.
    Ptr(String),
    Hinfo(Hinfo),
    /// Of TXT and SPF.
    Txt(Vec<DnsTxtItem>),
    A(Ipv4Addr),
    Aaaa(Ipv6Addr),
    Soa(Soa),
    Mx(Mx),
    Loc(Loc),
    Sshfp(Sshfp),
    Dnskey(Dnskey),
    Rrsig(Rrsig),
    Nsec(Nsec),
    Ds(Ds),
    Nsec3(Nsec3),
    Tlsa(Tlsa),
    /// Of SVCB and HTTPS.
    Svcb(Svcb),
    Caa(Caa),
    Naptr(Naptr),
    /// Of OPT and OPENPGPKEY, of types we know nothing about, and of a record that is `unparsable`.
    Generic(Vec<u8>),
}

/// `dns_resource_record_to_wire_format()`
#[derive(Clone, Debug)]
pub struct WireFormat {
    pub data: Vec<u8>,
    pub rdata_offset: usize,
    pub canonical: bool,
}

impl WireFormat {
    /// `DNS_RESOURCE_RECORD_RDATA()`
    pub fn rdata(&self) -> &[u8] {
        &self.data[self.rdata_offset..]
    }
}

/// The fields in cells are changed in records that others hold as well, just as in C. For anything else there is
/// `Rc::make_mut()`, after which [`dns_resource_record_clear_wire_format`] has to be called.
#[derive(Debug)]
pub struct DnsResourceRecord {
    pub key: Rc<DnsResourceKey>,
    pub ttl: Cell<u32>,
    /// When the signature expires.
    pub expiry: Cell<Usec>,
    /// How many labels to take off the name to get the signer, which is the zone. `None` if there is no signature.
    pub n_skip_labels_signer: Cell<Option<u8>>,
    /// The same for the parent of the wildcard the record was made from.
    pub n_skip_labels_source: Cell<Option<u8>>,
    pub unparsable: bool,
    pub rdata: DnsRData,
    wire_format: RefCell<Option<Rc<WireFormat>>>,
}

macro_rules! rdata {
    ($($name:ident = $variant:ident($type:ty);)+) => {
        /// What the record is about, `None` if it is about something else.
        impl DnsResourceRecord {
            $(pub fn $name(&self) -> Option<&$type> {
                match &self.rdata {
                    DnsRData::$variant(d) => Some(d),
                    _ => None,
                }
            })+
        }
    };
}

rdata! {
    srv = Srv(Srv);
    ptr = Ptr(str);
    hinfo = Hinfo(Hinfo);
    txt = Txt([DnsTxtItem]);
    a = A(Ipv4Addr);
    aaaa = Aaaa(Ipv6Addr);
    soa = Soa(Soa);
    mx = Mx(Mx);
    loc = Loc(Loc);
    sshfp = Sshfp(Sshfp);
    dnskey = Dnskey(Dnskey);
    rrsig = Rrsig(Rrsig);
    nsec = Nsec(Nsec);
    ds = Ds(Ds);
    nsec3 = Nsec3(Nsec3);
    tlsa = Tlsa(Tlsa);
    svcb = Svcb(Svcb);
    caa = Caa(Caa);
    naptr = Naptr(Naptr);
    generic = Generic([u8]);
}

impl DnsResourceRecord {
    pub fn new(key: Rc<DnsResourceKey>, rdata: DnsRData) -> Self {
        Self {
            key,
            ttl: Cell::new(0),
            expiry: Cell::new(USEC_INFINITY),
            n_skip_labels_signer: Cell::new(None),
            n_skip_labels_source: Cell::new(None),
            unparsable: false,
            rdata,
            wire_format: RefCell::new(None),
        }
    }

    /// The address of A and AAAA.
    pub fn address(&self) -> Option<IpAddr> {
        match self.rdata {
            DnsRData::A(a) => Some(a.into()),
            DnsRData::Aaaa(a) => Some(a.into()),
            _ => None,
        }
    }

    /// `DNS_RESOURCE_RECORD_OPT_VERSION_SUPPORTED()`
    pub fn opt_version_supported(&self) -> bool {
        debug_assert_eq!(
            self.key.type_, DNS_TYPE_OPT,
            "only OPT records have a version"
        );
        self.ttl.get() >> 16 & 0xFF == 0
    }
}

/// `dns_resource_record_copy()`: without the cached wire format.
impl Clone for DnsResourceRecord {
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
            ttl: self.ttl.clone(),
            expiry: self.expiry.clone(),
            n_skip_labels_signer: self.n_skip_labels_signer.clone(),
            n_skip_labels_source: self.n_skip_labels_source.clone(),
            unparsable: self.unparsable,
            rdata: self.rdata.clone(),
            wire_format: RefCell::new(None),
        }
    }
}

/// `dns_resource_record_compare_func()`
impl PartialEq for DnsResourceRecord {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && dns_resource_record_payload_equal(self, other) == Ok(true)
    }
}

impl Eq for DnsResourceRecord {}

/// `dns_resource_record_hash_func()`: without the types of NSEC and NSEC3.
impl Hash for DnsResourceRecord {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key.hash(state);
        match &self.rdata {
            DnsRData::Srv(d) => {
                (d.priority, d.weight, d.port).hash(state);
                dns_name_hash_func(&d.name, state);
            }
            DnsRData::Ptr(name) => dns_name_hash_func(name, state),
            DnsRData::Hinfo(d) => {
                for s in [&d.cpu, &d.os] {
                    s.to_ascii_lowercase().hash(state);
                }
            }
            DnsRData::Txt(items) => items.hash(state),
            DnsRData::A(a) => a.hash(state),
            DnsRData::Aaaa(a) => a.hash(state),
            DnsRData::Soa(d) => {
                dns_name_hash_func(&d.mname, state);
                dns_name_hash_func(&d.rname, state);
                (d.serial, d.refresh, d.retry, d.expire, d.minimum).hash(state);
            }
            DnsRData::Mx(d) => {
                d.priority.hash(state);
                dns_name_hash_func(&d.exchange, state);
            }
            DnsRData::Loc(d) => {
                (d.version, d.size, d.horiz_pre, d.vert_pre).hash(state);
                (d.latitude, d.longitude, d.altitude).hash(state);
            }
            DnsRData::Sshfp(d) => (d.algorithm, d.fptype, &d.fingerprint).hash(state),
            DnsRData::Dnskey(d) => (d.flags, d.protocol, d.algorithm, &d.key).hash(state),
            DnsRData::Rrsig(d) => {
                (d.type_covered, d.algorithm, d.labels, d.original_ttl).hash(state);
                (d.expiration, d.inception, d.key_tag).hash(state);
                dns_name_hash_func(&d.signer, state);
                d.signature.hash(state);
            }
            DnsRData::Nsec(d) => dns_name_hash_func(&d.next_domain_name, state),
            DnsRData::Ds(d) => (d.key_tag, d.algorithm, d.digest_type, &d.digest).hash(state),
            DnsRData::Nsec3(d) => {
                (d.algorithm, d.flags, d.iterations).hash(state);
                (&d.salt, &d.next_hashed_name).hash(state);
            }
            DnsRData::Tlsa(d) => {
                (d.cert_usage, d.selector, d.matching_type, &d.data).hash(state);
            }
            DnsRData::Svcb(d) => {
                dns_name_hash_func(&d.target_name, state);
                (d.priority, &d.params).hash(state);
            }
            DnsRData::Caa(d) => (d.flags, &d.tag, &d.value).hash(state),
            DnsRData::Naptr(d) => {
                (d.order, d.preference).hash(state);
                (&d.flags, &d.services, &d.regexp).hash(state);
                dns_name_hash_func(&d.replacement, state);
            }
            DnsRData::Generic(data) => data.hash(state),
        }
    }
}

fn format_location(d: &Loc) -> String {
    let split = |v: u32, positive, negative| {
        let (v, c) = match v.checked_sub(1 << 31) {
            Some(v) => (v as i32, positive),
            None => (((1 << 31) - v) as i32, negative),
        };
        format!(
            "{} {} {:.3} {c}",
            v / 60000 / 60,
            v / 60000 % 60,
            f64::from(v % 60000) / 1000.0
        )
    };
    // Four bits of a factor, and four of a power of ten.
    let size = |v: u8| f64::from(v >> 4) * 10f64.powi((v & 0xF).into()) / 100.0;
    format!(
        "{} {} {:.2}m {:.2}m {:.2}m {:.2}m",
        split(d.latitude, 'N', 'S'),
        split(d.longitude, 'E', 'W'),
        (f64::from(d.altitude) - 10000000.0) / 100.0,
        size(d.size),
        size(d.horiz_pre),
        size(d.vert_pre)
    )
}

fn format_timestamp_dns(sec: u32) -> String {
    // The years up to 2106 are all possible.
    localtime_or_gmtime_usec(Usec::from(sec) * USEC_PER_SEC, true)
        .map(|tm| {
            format!(
                "{:04}{:02}{:02}{:02}{:02}{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            )
        })
        .unwrap_or_default()
}

fn format_type(type_: u16) -> String {
    dns_type_to_string(type_).map_or_else(|| format!("TYPE{type_}"), str::to_owned)
}

fn format_types(types: &Bitmap) -> String {
    let types: Vec<_> = types.iter().map(|t| format_type(t as u16)).collect();
    format!("( {} )", types.join(" "))
}

fn format_txt(items: &[DnsTxtItem]) -> String {
    let item = |item: &DnsTxtItem| {
        let text: String = item
            .iter()
            .map(|c| match c {
                b'"' | ..b' ' | 127.. => format!("\\{c:03}"),
                c => char::from(*c).to_string(),
            })
            .collect();
        format!("\"{text}\"")
    };
    items.iter().map(item).collect::<Vec<_>>().join(" ")
}

fn format_svc_param_value(i: &DnsSvcParam) -> String {
    fn addresses<const N: usize>(value: &[u8]) -> String
    where
        IpAddr: From<[u8; N]>,
    {
        let (addresses, _) = value.as_chunks::<N>();
        let addresses: Vec<_> = addresses
            .iter()
            .map(|a| in_addr_to_string(IpAddr::from(*a)))
            .collect();
        addresses.join(",")
    }

    match (i.key, &i.value[..]) {
        (DNS_SVC_PARAM_KEY_ALPN, mut value) => {
            let mut alpns = Vec::new();
            while let [size, rest @ ..] = value {
                let (alpn, rest) = rest.split_at(rest.len().min((*size).into()));
                alpns.push(cescape(alpn));
                value = rest;
            }
            format!("\"{}\"", alpns.join(","))
        }
        (DNS_SVC_PARAM_KEY_PORT, [a, b, ..]) => u16::from_be_bytes([*a, *b]).to_string(),
        (DNS_SVC_PARAM_KEY_IPV4HINT, value) => addresses::<4>(value),
        (DNS_SVC_PARAM_KEY_IPV6HINT, value) => addresses::<16>(value),
        (_, value) => format!("\"{}\"", decescape(value, " ,")),
    }
}

fn format_svc_params(params: &[DnsSvcParam]) -> String {
    let param = |i: &DnsSvcParam| {
        let key = format_dns_svc_param_key(i.key);
        if i.value.is_empty() {
            key
        } else {
            key + "=" + &format_svc_param_value(i)
        }
    };
    params.iter().map(param).collect::<Vec<_>>().join(" ")
}

/// `dns_resource_record_to_string()`
impl Display for DnsResourceRecord {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let k = &self.key;
        // In lines that fit the terminal.
        let base64 = |mut s: String, p: &[u8]| {
            base64_append(&mut s, p, 8, columns() as usize);
            s
        };
        match &self.rdata {
            DnsRData::Srv(d) => {
                write!(f, "{k} {} {} {} {}", d.priority, d.weight, d.port, d.name)
            }
            DnsRData::Ptr(name) => write!(f, "{k} {name}"),
            DnsRData::Hinfo(d) => write!(f, "{k} {} {}", d.cpu, d.os),
            DnsRData::Txt(items) => write!(f, "{k} {}", format_txt(items)),
            DnsRData::A(a) => write!(f, "{k} {}", in_addr_to_string((*a).into())),
            DnsRData::Aaaa(a) => write!(f, "{k} {}", in_addr_to_string((*a).into())),
            DnsRData::Soa(d) => write!(
                f,
                "{k} {} {} {} {} {} {} {}",
                d.mname, d.rname, d.serial, d.refresh, d.retry, d.expire, d.minimum
            ),
            DnsRData::Mx(d) => write!(f, "{k} {} {}", d.priority, d.exchange),
            DnsRData::Loc(d) => write!(f, "{k} {}", format_location(d)),
            DnsRData::Ds(d) => write!(
                f,
                "{k} {} {} {} {}",
                d.key_tag,
                d.algorithm,
                d.digest_type,
                hexmem(&d.digest)
            ),
            DnsRData::Sshfp(d) => write!(
                f,
                "{k} {:<7} {:<7} {}",
                sshfp_algorithm_to_string_alloc(d.algorithm),
                sshfp_key_type_to_string_alloc(d.fptype),
                hexmem(&d.fingerprint)
            ),
            DnsRData::Dnskey(d) => {
                let algorithm = dnssec_algorithm_to_string_alloc(d.algorithm);
                let t = format!("{k} {} {} {algorithm}", d.flags, d.protocol);
                let flag = |flag, name| if d.flags & flag != 0 { name } else { "" };
                write!(
                    f,
                    "{}\n        -- Flags:{}{}{}\n        -- Key tag: {}",
                    base64(t, &d.key),
                    flag(DNSKEY_FLAG_SEP, " SEP"),
                    flag(DNSKEY_FLAG_REVOKE, " REVOKE"),
                    flag(DNSKEY_FLAG_ZONE_KEY, " ZONE_KEY"),
                    dnssec_keytag(self, true)
                )
            }
            DnsRData::Rrsig(d) => {
                let s = format!(
                    "{k} {} {} {} {} {} {} {} {}",
                    format_type(d.type_covered),
                    dnssec_algorithm_to_string_alloc(d.algorithm),
                    d.labels,
                    d.original_ttl,
                    format_timestamp_dns(d.expiration),
                    format_timestamp_dns(d.inception),
                    d.key_tag,
                    d.signer
                );
                f.write_str(&base64(s, &d.signature))
            }
            DnsRData::Nsec(d) => {
                write!(f, "{k} {} {}", d.next_domain_name, format_types(&d.types))
            }
            DnsRData::Nsec3(d) => write!(
                f,
                "{k} {} {} {} {} {} {}",
                d.algorithm,
                d.flags,
                d.iterations,
                if d.salt.is_empty() {
                    "-".to_owned()
                } else {
                    hexmem(&d.salt)
                },
                base32hexmem(&d.next_hashed_name, false),
                format_types(&d.types)
            ),
            DnsRData::Tlsa(d) => write!(
                f,
                "{k} {} {} {} {}\n        -- Cert. usage: {}\n        -- Selector: {}\n        \
                 -- Matching type: {}",
                d.cert_usage,
                d.selector,
                d.matching_type,
                hexmem(&d.data),
                tlsa_cert_usage_to_string(d.cert_usage),
                tlsa_selector_to_string(d.selector),
                tlsa_matching_type_to_string(d.matching_type)
            ),
            DnsRData::Caa(d) => {
                write!(f, "{k} {} {} \"{}\"", d.flags, d.tag, octescape(&d.value))?;
                if d.flags != 0 {
                    f.write_str("\n        -- Flags:")?;
                }
                if d.flags & CAA_FLAG_CRITICAL != 0 {
                    f.write_str(" critical")?;
                }
                match d.flags & !CAA_FLAG_CRITICAL {
                    0 => Ok(()),
                    flags => write!(f, " {flags}"),
                }
            }
            DnsRData::Svcb(d) => {
                let target = match &d.target_name[..] {
                    "" => ".",
                    name => name,
                };
                let params = format_svc_params(&d.params);
                write!(f, "{k} {} {target} {params}", d.priority)
            }
            // Without the key: C forgets it here.
            DnsRData::Naptr(d) => write!(
                f,
                "{} {} \"{}\" \"{}\" \"{}\" {}.",
                d.order,
                d.preference,
                octescape(&d.flags),
                octescape(&d.services),
                octescape(&d.regexp),
                d.replacement
            ),
            DnsRData::Generic(data) if k.type_ == DNS_TYPE_OPENPGPKEY && !self.unparsable => {
                f.write_str(&base64(k.to_string(), data))
            }
            // RFC 3597, section 5
            DnsRData::Generic(data) if data.is_empty() => write!(f, "{k} \\# 0"),
            DnsRData::Generic(data) => write!(f, "{k} \\# {} {}", data.len(), hexmem(data)),
        }
    }
}

pub fn dns_resource_key_new(class: u16, type_: u16, name: impl Into<String>) -> Rc<DnsResourceKey> {
    Rc::new(DnsResourceKey::new(class, type_, name))
}

/// The key to go on with after a CNAME or DNAME. A DNAME which does not apply leaves it as it is.
pub fn dns_resource_key_new_redirect(
    key: &Rc<DnsResourceKey>,
    cname: &DnsResourceRecord,
) -> Result<Rc<DnsResourceKey>> {
    let target = cname.ptr().ok_or(Errno::EINVAL)?;
    if cname.key.type_ == DNS_TYPE_CNAME {
        return Ok(dns_resource_key_new(key.class, key.type_, target));
    }
    let destination = dns_name_change_suffix(key.name(), Some(cname.key.name()), Some(target))?;
    Ok(destination.map_or_else(
        || key.clone(),
        |name| dns_resource_key_new(key.class, key.type_, name),
    ))
}

pub fn dns_resource_key_new_append_suffix(
    key: &Rc<DnsResourceKey>,
    name: &str,
) -> Result<Rc<DnsResourceKey>> {
    if dns_name_is_root(name) {
        return Ok(key.clone());
    }
    let joined = concat(key.name(), name)?;
    Ok(dns_resource_key_new(key.class, key.type_, joined))
}

fn concat(a: &str, b: &str) -> Result<String> {
    dns_name_concat(Some(a), Some(b), DnsLabelFlags::empty())
}

pub fn dns_resource_key_is_address(key: &DnsResourceKey) -> bool {
    key.class == DNS_CLASS_IN && matches!(key.type_, DNS_TYPE_A | DNS_TYPE_AAAA)
}

/// Whether the key enumerates the instances of a service, RFC 6763, section 4.1.
pub fn dns_resource_key_is_dnssd_ptr(key: &DnsResourceKey) -> bool {
    key.type_ == DNS_TYPE_PTR
        && ["_tcp.local", "_udp.local"]
            .into_iter()
            .any(|suffix| dns_name_endswith(key.name(), suffix).unwrap_or(true))
}

/// The same without the selective ones of RFC 6763, section 7.1.
pub fn dns_resource_key_is_dnssd_two_label_ptr(key: &DnsResourceKey) -> bool {
    let mut name = key.name();
    key.type_ == DNS_TYPE_PTR
        && dns_name_parent(&mut name) == Ok(true)
        && ["_tcp.local", "_udp.local"]
            .into_iter()
            .any(|parent| dns_name_equal(name, parent) == Ok(true))
}

/// Unlike `==`, fails for names that are not valid.
pub fn dns_resource_key_equal(a: &DnsResourceKey, b: &DnsResourceKey) -> Result<bool> {
    Ok(std::ptr::eq(a, b)
        || (dns_name_equal(a.name(), b.name())? && (a.class, a.type_) == (b.class, b.type_)))
}

/// Whether the record is a reply to the key, or to the key with the search domain after it.
pub fn dns_resource_key_match_rr(
    key: &DnsResourceKey,
    rr: &DnsResourceRecord,
    search_domain: Option<&str>,
) -> Result<bool> {
    if std::ptr::eq(key, &*rr.key) {
        return Ok(true);
    }
    if (rr.key.class != key.class && key.class != DNS_CLASS_ANY)
        || (rr.key.type_ != key.type_ && key.type_ != DNS_TYPE_ANY)
    {
        return Ok(false);
    }
    if dns_name_equal(rr.key.name(), key.name())? {
        return Ok(true);
    }
    match search_domain {
        Some(domain) => dns_name_equal(rr.key.name(), &concat(key.name(), domain)?),
        None => Ok(false),
    }
}

pub fn dns_resource_key_match_cname_or_dname(
    key: &DnsResourceKey,
    cname: &DnsResourceKey,
    search_domain: Option<&str>,
) -> Result<bool> {
    if (cname.class != key.class && key.class != DNS_CLASS_ANY) || !dns_type_may_redirect(key.type_)
    {
        return Ok(false);
    }
    let matches = match cname.type_ {
        DNS_TYPE_CNAME => dns_name_equal,
        DNS_TYPE_DNAME => dns_name_endswith,
        _ => return Ok(false),
    };
    if matches(key.name(), cname.name())? {
        return Ok(true);
    }
    match search_domain {
        Some(domain) => matches(&concat(key.name(), domain)?, cname.name()),
        None => Ok(false),
    }
}

pub fn dns_resource_key_match_soa(key: &DnsResourceKey, soa: &DnsResourceKey) -> Result<bool> {
    Ok(soa.class == key.class
        && soa.type_ == DNS_TYPE_SOA
        && dns_name_endswith(key.name(), soa.name())?)
}

pub fn dns_resource_key_to_string(key: &DnsResourceKey) -> String {
    key.to_string()
}

/// Makes both the same object if they are equal, to save memory.
pub fn dns_resource_key_reduce(a: &mut Rc<DnsResourceKey>, b: &mut Rc<DnsResourceKey>) -> bool {
    if Rc::ptr_eq(a, b) {
        return true;
    }
    if dns_resource_key_equal(a, b) != Ok(true) {
        return false;
    }
    // Keep the one that has more references already.
    if Rc::strong_count(a) > Rc::strong_count(b) {
        *b = a.clone();
    } else {
        *a = b.clone();
    }
    true
}

/// The TTL is 0, to be set through its cell.
pub fn dns_resource_record_new(key: &Rc<DnsResourceKey>, rdata: DnsRData) -> Rc<DnsResourceRecord> {
    Rc::new(DnsResourceRecord::new(key.clone(), rdata))
}

pub fn dns_resource_record_new_full(
    class: u16,
    type_: u16,
    name: impl Into<String>,
    rdata: DnsRData,
) -> Rc<DnsResourceRecord> {
    dns_resource_record_new(&dns_resource_key_new(class, type_, name), rdata)
}

/// The PTR record of an address.
pub fn dns_resource_record_new_reverse(address: IpAddr, name: &str) -> Rc<DnsResourceRecord> {
    let reverse = dns_name_reverse(address);
    let rdata = DnsRData::Ptr(name.to_owned());
    dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_PTR, reverse, rdata)
}

/// The A or AAAA record of a name.
pub fn dns_resource_record_new_address(address: IpAddr, name: &str) -> Rc<DnsResourceRecord> {
    let (type_, rdata) = match address {
        IpAddr::V4(a) => (DNS_TYPE_A, DnsRData::A(a)),
        IpAddr::V6(a) => (DNS_TYPE_AAAA, DnsRData::Aaaa(a)),
    };
    dns_resource_record_new_full(DNS_CLASS_IN, type_, name, rdata)
}

/// Unlike `==`, fails for names that are not valid.
pub fn dns_resource_record_equal(a: &DnsResourceRecord, b: &DnsResourceRecord) -> Result<bool> {
    Ok(std::ptr::eq(a, b)
        || (dns_resource_key_equal(&a.key, &b.key)? && dns_resource_record_payload_equal(a, b)?))
}

/// The same without the keys.
pub fn dns_resource_record_payload_equal(
    a: &DnsResourceRecord,
    b: &DnsResourceRecord,
) -> Result<bool> {
    use DnsRData::*;

    if a.unparsable != b.unparsable {
        return Ok(false);
    }
    Ok(match (&a.rdata, &b.rdata) {
        (Srv(a), Srv(b)) => {
            dns_name_equal(&a.name, &b.name)?
                && (a.priority, a.weight, a.port) == (b.priority, b.weight, b.port)
        }
        (Ptr(a), Ptr(b)) => dns_name_equal(a, b)?,
        (Hinfo(a), Hinfo(b)) => {
            a.cpu.eq_ignore_ascii_case(&b.cpu) && a.os.eq_ignore_ascii_case(&b.os)
        }
        (Txt(a), Txt(b)) => a == b,
        (A(a), A(b)) => a == b,
        (Aaaa(a), Aaaa(b)) => a == b,
        (Soa(a), Soa(b)) => {
            dns_name_equal(&a.mname, &b.mname)?
                && dns_name_equal(&a.rname, &b.rname)?
                && (a.serial, a.refresh, a.retry) == (b.serial, b.refresh, b.retry)
                && (a.expire, a.minimum) == (b.expire, b.minimum)
        }
        (Mx(a), Mx(b)) => a.priority == b.priority && dns_name_equal(&a.exchange, &b.exchange)?,
        (Loc(a), Loc(b)) => {
            (a.size, a.horiz_pre, a.vert_pre) == (b.size, b.horiz_pre, b.vert_pre)
                && (a.latitude, a.longitude, a.altitude) == (b.latitude, b.longitude, b.altitude)
        }
        (Ds(a), Ds(b)) => {
            (a.key_tag, a.algorithm, a.digest_type) == (b.key_tag, b.algorithm, b.digest_type)
                && a.digest == b.digest
        }
        (Sshfp(a), Sshfp(b)) => {
            (a.algorithm, a.fptype) == (b.algorithm, b.fptype) && a.fingerprint == b.fingerprint
        }
        (Dnskey(a), Dnskey(b)) => {
            (a.flags, a.protocol, a.algorithm) == (b.flags, b.protocol, b.algorithm)
                && a.key == b.key
        }
        (Rrsig(a), Rrsig(b)) => {
            (a.type_covered, a.algorithm, a.labels) == (b.type_covered, b.algorithm, b.labels)
                && (a.original_ttl, a.expiration) == (b.original_ttl, b.expiration)
                && (a.inception, a.key_tag) == (b.inception, b.key_tag)
                && a.signature == b.signature
                && dns_name_equal(&a.signer, &b.signer)?
        }
        (Nsec(a), Nsec(b)) => {
            dns_name_equal(&a.next_domain_name, &b.next_domain_name)? && a.types == b.types
        }
        (Nsec3(a), Nsec3(b)) => {
            (a.algorithm, a.flags, a.iterations) == (b.algorithm, b.flags, b.iterations)
                && a.salt == b.salt
                && a.next_hashed_name == b.next_hashed_name
                && a.types == b.types
        }
        (Tlsa(a), Tlsa(b)) => {
            (a.cert_usage, a.selector, a.matching_type)
                == (b.cert_usage, b.selector, b.matching_type)
                && a.data == b.data
        }
        (Svcb(a), Svcb(b)) => {
            a.priority == b.priority
                && a.params == b.params
                && dns_name_equal(&a.target_name, &b.target_name)?
        }
        (Caa(a), Caa(b)) => a.flags == b.flags && a.tag == b.tag && a.value == b.value,
        (Naptr(a), Naptr(b)) => {
            dns_name_equal(&a.replacement, &b.replacement)?
                && (a.order, a.preference) == (b.order, b.preference)
                && (&a.flags, &a.services, &a.regexp) == (&b.flags, &b.services, &b.regexp)
        }
        (Generic(a), Generic(b)) => a == b,
        _ => false,
    })
}

pub fn dns_resource_record_to_string(rr: &DnsResourceRecord) -> String {
    rr.to_string()
}

/// The data of records that are little else, `EINVAL` for others.
pub fn dns_resource_record_payload(rr: &DnsResourceRecord) -> Result<Vec<u8>> {
    match &rr.rdata {
        DnsRData::A(a) => Ok(a.octets().into()),
        DnsRData::Aaaa(a) => Ok(a.octets().into()),
        DnsRData::Sshfp(d) => Ok(d.fingerprint.clone()),
        DnsRData::Tlsa(d) => Ok(d.data.clone()),
        DnsRData::Generic(data) => Ok(data.clone()),
        _ => Err(Errno::EINVAL),
    }
}

pub fn dns_resource_record_clear_wire_format(rr: &DnsResourceRecord) {
    rr.wire_format.replace(None);
}

/// Without compression, and if `canonical` in the form of RFC 4034, section 6.2. The record keeps the result for the next
/// call with the same `canonical`, even when the TTL has changed.
pub fn dns_resource_record_to_wire_format(
    rr: &DnsResourceRecord,
    canonical: bool,
) -> Result<Rc<WireFormat>> {
    if let Some(w) = &*rr.wire_format.borrow()
        && w.canonical == canonical
    {
        return Ok(w.clone());
    }

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX)?;
    // There is no header in front of it.
    dns_packet_truncate(&mut packet, 0);
    packet.refuse_compression = true;
    packet.canonical_form = canonical;

    let (_, rdata_offset) = dns_packet_append_rr(&mut packet, rr, DnsAnswerFlags::empty())?;
    let w = Rc::new(WireFormat {
        data: packet.data().to_vec(),
        rdata_offset,
        canonical,
    });
    rr.wire_format.replace(Some(w.clone()));
    Ok(w)
}

/// The name of the record without as many labels as `n` says.
fn skip_labels(rr: &DnsResourceRecord, n: Option<u8>) -> Result<&str> {
    let n = n.ok_or(Errno::ENODATA)?;
    dns_name_skip(rr.key.name(), n.into())?.ok_or(Errno::EINVAL)
}

/// `ENODATA` if it is not known.
pub fn dns_resource_record_signer(rr: &DnsResourceRecord) -> Result<&str> {
    skip_labels(rr, rr.n_skip_labels_signer.get())
}

/// `ENODATA` if it is not known.
pub fn dns_resource_record_source(rr: &DnsResourceRecord) -> Result<&str> {
    skip_labels(rr, rr.n_skip_labels_source.get())
}

/// `ENODATA` if the signer is not known.
pub fn dns_resource_record_is_signer(rr: &DnsResourceRecord, zone: &str) -> Result<bool> {
    dns_name_equal(zone, dns_resource_record_signer(rr)?)
}

/// Whether the record was made from a wildcard, and is not the wildcard itself. `ENODATA` if that is not known.
pub fn dns_resource_record_is_synthetic(rr: &DnsResourceRecord) -> Result<bool> {
    match rr.n_skip_labels_source.get().ok_or(Errno::ENODATA)? {
        0 => Ok(false),
        1 => Ok(!dns_name_startswith(rr.key.name(), "*")?),
        _ => Ok(true),
    }
}

/// Whether that changed something. Others who have the record do not see it.
pub fn dns_resource_record_clamp_ttl(rr: &mut Rc<DnsResourceRecord>, max_ttl: u32) -> Result<bool> {
    if rr.key.type_ == DNS_TYPE_OPT {
        return Err(Errno::EINVAL);
    }
    if rr.ttl.get() <= max_ttl {
        return Ok(false);
    }
    let rr = Rc::make_mut(rr);
    rr.ttl.set(max_ttl);
    dns_resource_record_clear_wire_format(rr);
    Ok(true)
}

pub fn dns_resource_record_is_link_local_address(rr: &DnsResourceRecord) -> bool {
    rr.key.class == DNS_CLASS_IN && rr.address().is_some_and(in_addr_is_link_local)
}

/// `EUNATCH` if `cname` is not a CNAME or DNAME that applies to the key.
pub fn dns_resource_record_get_cname_target(
    key: &DnsResourceKey,
    cname: &DnsResourceRecord,
) -> Result<String> {
    if (key.class != cname.key.class && key.class != DNS_CLASS_ANY)
        || !dns_type_may_redirect(key.type_)
    {
        return Err(Errno::EUNATCH);
    }
    let target = cname.ptr().ok_or(Errno::EUNATCH)?;
    match cname.key.type_ {
        DNS_TYPE_CNAME if dns_name_equal(key.name(), cname.key.name())? => Ok(target.to_owned()),
        DNS_TYPE_DNAME => dns_name_change_suffix(key.name(), Some(cname.key.name()), Some(target))?
            .ok_or(Errno::EUNATCH),
        _ => Err(Errno::EUNATCH),
    }
}

/// The one empty string that RFC 6763, section 6.1 suggests to read into an empty record.
pub fn dns_txt_item_new_empty() -> Vec<DnsTxtItem> {
    vec![Vec::new()]
}

pub fn dns_resource_record_new_from_raw(data: &[u8]) -> Result<Rc<DnsResourceRecord>> {
    let mut p = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX)?;
    p.refuse_compression = true;
    dns_packet_append_blob(&mut p, data)?;
    dns_packet_read_rr(&p).map(|(rr, _)| rr)
}

pub fn dns_resource_key_to_json(key: &DnsResourceKey) -> Value {
    Builder::new()
        .integer("class", key.class)
        .integer("type", key.type_)
        .string("name", key.name())
        .build()
}

pub fn dns_resource_key_from_json(v: &Value) -> Result<Rc<DnsResourceKey>> {
    struct Params {
        type_: u16,
        class: u16,
        name: Option<String>,
    }
    const TABLE: &[DispatchField<Params>] = dispatch_table! { Params;
        "class", _,                   json::dispatch_uint16, class, 0;
        "type",  _,                   json::dispatch_uint16, type_, MANDATORY;
        "name",  VariantType::String, json::dispatch_string, name,  MANDATORY;
    };
    let mut p = Params {
        type_: 0,
        class: DNS_CLASS_IN,
        name: None,
    };
    json::dispatch(v, TABLE, DispatchFlags::empty(), &mut p)?;

    let name = p.name.unwrap_or_default();
    if !dns_name_is_valid(&name) {
        return Err(Errno::EBADMSG);
    }
    Ok(dns_resource_key_new(p.class, p.type_, name))
}

fn type_bitmap_to_json(types: &Bitmap) -> Value {
    types.iter().collect::<Vec<_>>().into()
}

/// Null if there is none.
fn svc_params_to_json(params: &[DnsSvcParam]) -> Value {
    if params.is_empty() {
        return Value::Null;
    }
    params
        .iter()
        .fold(Builder::new(), |b, i| {
            b.base64(&format_dns_svc_param_key(i.key), &i.value)
        })
        .build()
}

/// Null for types that have no form in JSON.
pub fn dns_resource_record_to_json(rr: &DnsResourceRecord) -> Value {
    let b = Builder::new().pair("key", dns_resource_key_to_json(&rr.key));
    let b = match &rr.rdata {
        DnsRData::Srv(d) => b
            .unsigned("priority", d.priority)
            .unsigned("weight", d.weight)
            .unsigned("port", d.port)
            .string("name", d.name.as_str()),
        DnsRData::Ptr(name) => b.string("name", name.as_str()),
        DnsRData::Hinfo(d) => b.string("cpu", d.cpu.as_str()).string("os", d.os.as_str()),
        DnsRData::Txt(items) => b.pair(
            "items",
            items.iter().map(|i| json::octescape(i)).collect::<Value>(),
        ),
        DnsRData::A(a) => b.byte_array("address", &a.octets()),
        DnsRData::Aaaa(a) => b.byte_array("address", &a.octets()),
        DnsRData::Soa(d) => b
            .string("mname", d.mname.as_str())
            .string("rname", d.rname.as_str())
            .unsigned("serial", d.serial)
            .unsigned("refresh", d.refresh)
            .unsigned("retry", d.retry)
            .unsigned("expire", d.expire)
            .unsigned("minimum", d.minimum),
        DnsRData::Mx(d) => b
            .unsigned("priority", d.priority)
            .string("exchange", d.exchange.as_str()),
        DnsRData::Loc(d) => b
            .unsigned("version", d.version)
            .unsigned("size", d.size)
            .unsigned("horiz_pre", d.horiz_pre)
            .unsigned("vert_pre", d.vert_pre)
            .unsigned("latitude", d.latitude)
            .unsigned("longitude", d.longitude)
            .unsigned("altitude", d.altitude),
        DnsRData::Ds(d) => b
            .unsigned("keyTag", d.key_tag)
            .unsigned("algorithm", d.algorithm)
            .unsigned("digestType", d.digest_type)
            .hex("digest", &d.digest),
        DnsRData::Sshfp(d) => b
            .unsigned("algorithm", d.algorithm)
            .unsigned("fptype", d.fptype)
            .hex("fingerprint", &d.fingerprint),
        DnsRData::Dnskey(d) => b
            .unsigned("flags", d.flags)
            .unsigned("protocol", d.protocol)
            .unsigned("algorithm", d.algorithm)
            .base64("dnskey", &d.key),
        DnsRData::Rrsig(d) => b
            .string("signer", d.signer.as_str())
            .unsigned("typeCovered", d.type_covered)
            .unsigned("algorithm", d.algorithm)
            .unsigned("labels", d.labels)
            .unsigned("originalTtl", d.original_ttl)
            .unsigned("expiration", d.expiration)
            .unsigned("inception", d.inception)
            .unsigned("keyTag", d.key_tag)
            .base64("signature", &d.signature),
        DnsRData::Nsec(d) => b
            .string("nextDomain", d.next_domain_name.as_str())
            .pair("types", type_bitmap_to_json(&d.types)),
        DnsRData::Nsec3(d) => b
            .unsigned("algorithm", d.algorithm)
            .unsigned("flags", d.flags)
            .unsigned("iterations", d.iterations)
            .hex("salt", &d.salt)
            .pair("hash", json::base32hex(&d.next_hashed_name))
            .pair("types", type_bitmap_to_json(&d.types)),
        DnsRData::Tlsa(d) => b
            .unsigned("certUsage", d.cert_usage)
            .unsigned("selector", d.selector)
            .unsigned("matchingType", d.matching_type)
            .hex("data", &d.data),
        DnsRData::Svcb(d) => b
            .unsigned("priority", d.priority)
            .string("target", d.target_name.as_str())
            .pair("svcparams", svc_params_to_json(&d.params)),
        DnsRData::Caa(d) => b
            .unsigned("flags", d.flags)
            .string("tag", d.tag.as_str())
            .pair("value", json::octescape(&d.value)),
        // Not "flags", which has another type in other records.
        DnsRData::Naptr(d) => b
            .unsigned("order", d.order)
            .unsigned("preference", d.preference)
            .string("naptrFlags", d.flags.as_str())
            .string("services", d.services.as_str())
            .string("regexp", d.regexp.as_str())
            .string("replacement", d.replacement.as_str()),
        DnsRData::Generic(data) if rr.key.type_ == DNS_TYPE_OPENPGPKEY && !rr.unparsable => {
            b.base64("data", data)
        }
        DnsRData::Generic(_) => return Value::Null,
    };
    b.build()
}

/// `EOPNOTSUPP` for all but a few types.
pub fn dns_resource_record_from_json(v: &Value) -> Result<Rc<DnsResourceRecord>> {
    struct Data<T> {
        data: T,
    }
    fn dispatch<T>(v: &Value, table: &[DispatchField<Data<T>>], data: T) -> Result<T> {
        let mut d = Data { data };
        json::dispatch(v, table, DispatchFlags::empty(), &mut d)?;
        Ok(d.data)
    }

    let Some(k) = v.get("key") else {
        log_debug!("Resource record entry lacks key field, refusing.");
        return Err(Errno::EBADMSG);
    };
    let key = dns_resource_key_from_json(k)?;

    let rdata = match key.type_ {
        DNS_TYPE_PTR | DNS_TYPE_NS | DNS_TYPE_CNAME | DNS_TYPE_DNAME => {
            const TABLE: &[DispatchField<Data<Option<String>>>] = dispatch_table! { Data<Option<String>>;
                "name", VariantType::String, json::dispatch_string, data, MANDATORY;
                "key", VariantType::Object;
            };
            let name = dispatch(v, TABLE, None)?.unwrap_or_default();
            if !dns_name_is_valid(&name) {
                return Err(Errno::EBADMSG);
            }
            DnsRData::Ptr(name)
        }
        DNS_TYPE_A => {
            const TABLE: &[DispatchField<Data<Ipv4Addr>>] = dispatch_table! { Data<Ipv4Addr>;
                "address", _,                   json::dispatch_in_addr, data, MANDATORY;
                "key", VariantType::Object;
            };
            DnsRData::A(dispatch(v, TABLE, Ipv4Addr::UNSPECIFIED)?)
        }
        DNS_TYPE_AAAA => {
            const TABLE: &[DispatchField<Data<Ipv6Addr>>] = dispatch_table! { Data<Ipv6Addr>;
                "address", _,                   json::dispatch_in6_addr, data, MANDATORY;
                "key", VariantType::Object;
            };
            DnsRData::Aaaa(dispatch(v, TABLE, Ipv6Addr::UNSPECIFIED)?)
        }
        type_ => {
            log_debug!(
                "Decoding DNS type {} is currently not supported.",
                dns_type_to_string(type_).unwrap_or("(null)")
            );
            return Err(Errno::EOPNOTSUPP);
        }
    };
    Ok(dns_resource_record_new(&key, rdata))
}

/// RFC 4034, appendix B. With `mask_revoke` it is the tag the key had before it was revoked.
pub fn dnssec_keytag(dnskey: &DnsResourceRecord, mask_revoke: bool) -> u16 {
    let Some(d) = dnskey.dnskey() else {
        return 0;
    };
    let flags = if mask_revoke {
        d.flags & !DNSKEY_FLAG_REVOKE
    } else {
        d.flags
    };
    let mut sum = u32::from(flags) + (u32::from(d.protocol) << 8) + u32::from(d.algorithm);
    for (i, b) in d.key.iter().enumerate() {
        sum = sum.wrapping_add(u32::from(*b) << if i % 2 == 0 { 8 } else { 0 });
    }
    (sum.wrapping_add(sum >> 16)) as u16
}

pub fn dns_json_dispatch_resource_key(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    key: &mut Option<Rc<DnsResourceKey>>,
) -> Result {
    *key = Some(dns_resource_key_from_json(v).map_err(|_e| {
        sd_varlink::json::json_log(
            flags,
            format_args!("JSON field '{name}' is not a valid resource record key."),
        );
        Errno::EINVAL
    })?);
    Ok(())
}

#[cfg(test)]
#[path = "tests/dns_rr.rs"]
mod tests;
