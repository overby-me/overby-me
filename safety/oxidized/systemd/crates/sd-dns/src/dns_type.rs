//! `src/shared/dns-type.c`: the types and classes of records.

use sd_basic::parse_util::safe_atou;
use sd_basic::{Errno, Result};

macro_rules! dns_types {
    ($($name:ident = $value:literal, $text:literal;)+) => {
        $(pub const $name: u16 = $value;)+

        const DNS_TYPE_NAMES: &[(u16, &str)] = &[$(($name, $text)),+];
    };
}

// From http://www.iana.org/assignments/dns-parameters/dns-parameters.xhtml
dns_types! {
    DNS_TYPE_A = 1, "A";
    DNS_TYPE_NS = 2, "NS";
    DNS_TYPE_MD = 3, "MD";
    DNS_TYPE_MF = 4, "MF";
    DNS_TYPE_CNAME = 5, "CNAME";
    DNS_TYPE_SOA = 6, "SOA";
    DNS_TYPE_MB = 7, "MB";
    DNS_TYPE_MG = 8, "MG";
    DNS_TYPE_MR = 9, "MR";
    DNS_TYPE_NULL = 10, "NULL";
    DNS_TYPE_WKS = 11, "WKS";
    DNS_TYPE_PTR = 12, "PTR";
    DNS_TYPE_HINFO = 13, "HINFO";
    DNS_TYPE_MINFO = 14, "MINFO";
    DNS_TYPE_MX = 15, "MX";
    DNS_TYPE_TXT = 16, "TXT";
    DNS_TYPE_RP = 17, "RP";
    DNS_TYPE_AFSDB = 18, "AFSDB";
    DNS_TYPE_X25 = 19, "X25";
    DNS_TYPE_ISDN = 20, "ISDN";
    DNS_TYPE_RT = 21, "RT";
    DNS_TYPE_NSAP = 22, "NSAP";
    DNS_TYPE_NSAP_PTR = 23, "NSAP-PTR";
    DNS_TYPE_SIG = 24, "SIG";
    DNS_TYPE_KEY = 25, "KEY";
    DNS_TYPE_PX = 26, "PX";
    DNS_TYPE_GPOS = 27, "GPOS";
    DNS_TYPE_AAAA = 28, "AAAA";
    DNS_TYPE_LOC = 29, "LOC";
    DNS_TYPE_NXT = 30, "NXT";
    DNS_TYPE_EID = 31, "EID";
    DNS_TYPE_NIMLOC = 32, "NIMLOC";
    DNS_TYPE_SRV = 33, "SRV";
    DNS_TYPE_ATMA = 34, "ATMA";
    DNS_TYPE_NAPTR = 35, "NAPTR";
    DNS_TYPE_KX = 36, "KX";
    DNS_TYPE_CERT = 37, "CERT";
    DNS_TYPE_A6 = 38, "A6";
    DNS_TYPE_DNAME = 39, "DNAME";
    DNS_TYPE_SINK = 40, "SINK";
    DNS_TYPE_OPT = 41, "OPT";
    DNS_TYPE_APL = 42, "APL";
    DNS_TYPE_DS = 43, "DS";
    DNS_TYPE_SSHFP = 44, "SSHFP";
    DNS_TYPE_IPSECKEY = 45, "IPSECKEY";
    DNS_TYPE_RRSIG = 46, "RRSIG";
    DNS_TYPE_NSEC = 47, "NSEC";
    DNS_TYPE_DNSKEY = 48, "DNSKEY";
    DNS_TYPE_DHCID = 49, "DHCID";
    DNS_TYPE_NSEC3 = 50, "NSEC3";
    DNS_TYPE_NSEC3PARAM = 51, "NSEC3PARAM";
    DNS_TYPE_TLSA = 52, "TLSA";
    DNS_TYPE_SMIMEA = 53, "SMIMEA";
    DNS_TYPE_HIP = 55, "HIP";
    DNS_TYPE_NINFO = 56, "NINFO";
    DNS_TYPE_RKEY = 57, "RKEY";
    DNS_TYPE_TALINK = 58, "TALINK";
    DNS_TYPE_CDS = 59, "CDS";
    DNS_TYPE_CDNSKEY = 60, "CDNSKEY";
    DNS_TYPE_OPENPGPKEY = 61, "OPENPGPKEY";
    DNS_TYPE_CSYNC = 62, "CSYNC";
    DNS_TYPE_ZONEMD = 63, "ZONEMD";
    DNS_TYPE_SVCB = 64, "SVCB";
    DNS_TYPE_HTTPS = 65, "HTTPS";
    DNS_TYPE_SPF = 99, "SPF";
    DNS_TYPE_UINFO = 100, "UINFO";
    DNS_TYPE_UID = 101, "UID";
    DNS_TYPE_GID = 102, "GID";
    DNS_TYPE_UNSPEC = 103, "UNSPEC";
    DNS_TYPE_NID = 104, "NID";
    DNS_TYPE_L32 = 105, "L32";
    DNS_TYPE_L64 = 106, "L64";
    DNS_TYPE_LP = 107, "LP";
    DNS_TYPE_EUI48 = 108, "EUI48";
    DNS_TYPE_EUI64 = 109, "EUI64";
    DNS_TYPE_TKEY = 249, "TKEY";
    DNS_TYPE_TSIG = 250, "TSIG";
    DNS_TYPE_IXFR = 251, "IXFR";
    DNS_TYPE_AXFR = 252, "AXFR";
    DNS_TYPE_MAILB = 253, "MAILB";
    DNS_TYPE_MAILA = 254, "MAILA";
    DNS_TYPE_ANY = 255, "ANY";
    DNS_TYPE_URI = 256, "URI";
    DNS_TYPE_CAA = 257, "CAA";
    DNS_TYPE_AVC = 258, "AVC";
    DNS_TYPE_DOA = 259, "DOA";
    DNS_TYPE_AMTRELAY = 260, "AMTRELAY";
    DNS_TYPE_RESINFO = 261, "RESINFO";
    DNS_TYPE_TA = 32768, "TA";
    DNS_TYPE_DLV = 32769, "DLV";
}

/// One more than the last of the types above.
pub const DNS_TYPE_MAX: u16 = DNS_TYPE_DLV + 1;

pub const DNS_CLASS_IN: u16 = 0x01;
pub const DNS_CLASS_ANY: u16 = 0xFF;

/// Of `caa.flags`, RFC 6844, section 5.1
pub const CAA_FLAG_CRITICAL: u8 = 1 << 7;

pub fn dns_type_to_string(type_: u16) -> Option<&'static str> {
    DNS_TYPE_NAMES
        .iter()
        .find(|(t, _)| *t == type_)
        .map(|(_, name)| *name)
}

/// By name, or `TYPE` and a number as in RFC 3597, section 5. The case does not matter.
pub fn dns_type_from_string(s: &str) -> Option<u16> {
    if let Some((t, _)) = DNS_TYPE_NAMES
        .iter()
        .find(|(_, name)| name.eq_ignore_ascii_case(s))
    {
        return Some(*t);
    }
    let (prefix, number) = s.split_at_checked(4)?;
    if !prefix.eq_ignore_ascii_case("TYPE") {
        return None;
    }
    safe_atou(number).ok()?.try_into().ok()
}

pub fn dns_class_to_string(class: u16) -> Option<&'static str> {
    match class {
        DNS_CLASS_IN => Some("IN"),
        DNS_CLASS_ANY => Some("ANY"),
        _ => None,
    }
}

pub fn dns_class_from_string(s: &str) -> Option<u16> {
    [DNS_CLASS_IN, DNS_CLASS_ANY]
        .into_iter()
        .find(|c| dns_class_to_string(*c).is_some_and(|name| name.eq_ignore_ascii_case(s)))
}

/// Types that no server stores as a record, and that are not cached either. They are not allowed in the bitmaps of NSEC.
pub fn dns_type_is_pseudo(type_: u16) -> bool {
    matches!(
        type_,
        0 | DNS_TYPE_ANY
            | DNS_TYPE_AXFR
            | DNS_TYPE_IXFR
            | DNS_TYPE_OPT
            | DNS_TYPE_TSIG
            | DNS_TYPE_TKEY
    )
}

pub fn dns_class_is_pseudo(class: u16) -> bool {
    class == DNS_CLASS_ANY
}

/// RRSIG would be valid, but is refused: those are not payload but signatures of it, and nothing could validate them.
pub fn dns_type_is_valid_query(type_: u16) -> bool {
    !matches!(
        type_,
        0 | DNS_TYPE_OPT | DNS_TYPE_TSIG | DNS_TYPE_TKEY | DNS_TYPE_RRSIG
    )
}

pub fn dns_type_is_zone_transfer(type_: u16) -> bool {
    matches!(type_, DNS_TYPE_AXFR | DNS_TYPE_IXFR)
}

/// The types of records in packets, which servers do not necessarily store.
pub fn dns_type_is_valid_rr(type_: u16) -> bool {
    !matches!(type_, DNS_TYPE_ANY | DNS_TYPE_AXFR | DNS_TYPE_IXFR)
}

pub fn dns_class_is_valid_rr(class: u16) -> bool {
    class != DNS_CLASS_ANY
}

/// Whether CNAME and DNAME apply, RFC 4035, section 2.5.
pub fn dns_type_may_redirect(type_: u16) -> bool {
    !dns_type_is_pseudo(type_)
        && !matches!(
            type_,
            DNS_TYPE_CNAME
                | DNS_TYPE_DNAME
                | DNS_TYPE_NSEC3
                | DNS_TYPE_NSEC
                | DNS_TYPE_RRSIG
                | DNS_TYPE_NXT
                | DNS_TYPE_SIG
                | DNS_TYPE_KEY
        )
}

/// Whether wildcards may be expanded to it. RFC 4592, section 4.4 prohibits DNAME.
pub fn dns_type_may_wildcard(type_: u16) -> bool {
    !dns_type_is_pseudo(type_) && !matches!(type_, DNS_TYPE_NSEC3 | DNS_TYPE_SOA | DNS_TYPE_DNAME)
}

/// Types that have a signature in the apex of a zone only. NS can be elsewhere, but without one.
pub fn dns_type_apex_only(type_: u16) -> bool {
    matches!(
        type_,
        DNS_TYPE_SOA | DNS_TYPE_NS | DNS_TYPE_DNSKEY | DNS_TYPE_NSEC3PARAM
    )
}

pub fn dns_type_is_dnssec(type_: u16) -> bool {
    matches!(
        type_,
        DNS_TYPE_DS
            | DNS_TYPE_DNSKEY
            | DNS_TYPE_RRSIG
            | DNS_TYPE_NSEC
            | DNS_TYPE_NSEC3
            | DNS_TYPE_NSEC3PARAM
    )
}

/// By RFC 973, 2505, 1127, 6563, 1035, and DNSSEC-bis.
pub fn dns_type_is_obsolete(type_: u16) -> bool {
    matches!(
        type_,
        DNS_TYPE_MD
            | DNS_TYPE_MF
            | DNS_TYPE_MAILA
            | DNS_TYPE_MB
            | DNS_TYPE_MG
            | DNS_TYPE_MR
            | DNS_TYPE_MINFO
            | DNS_TYPE_MAILB
            | DNS_TYPE_WKS
            | DNS_TYPE_A6
            | DNS_TYPE_NXT
            | DNS_TYPE_NULL
    )
}

/// Records with keys, which are of no use if they are not authenticated.
pub fn dns_type_needs_authentication(type_: u16) -> bool {
    matches!(
        type_,
        DNS_TYPE_CERT
            | DNS_TYPE_SSHFP
            | DNS_TYPE_IPSECKEY
            | DNS_TYPE_DS
            | DNS_TYPE_DNSKEY
            | DNS_TYPE_TLSA
            | DNS_TYPE_CDNSKEY
            | DNS_TYPE_OPENPGPKEY
            | DNS_TYPE_CAA
    )
}

pub fn dns_type_to_af(type_: u16) -> Result<i32> {
    match type_ {
        DNS_TYPE_A => Ok(libc::AF_INET),
        DNS_TYPE_AAAA => Ok(libc::AF_INET6),
        DNS_TYPE_ANY => Ok(libc::AF_UNSPEC),
        _ => Err(Errno::EINVAL),
    }
}

/// <https://tools.ietf.org/html/draft-ietf-dane-protocol-23#section-7.2>
pub fn tlsa_cert_usage_to_string(cert_usage: u8) -> &'static str {
    match cert_usage {
        0 => "CA constraint",
        1 => "Service certificate constraint",
        2 => "Trust anchor assertion",
        3 => "Domain-issued certificate",
        4..=254 => "Unassigned",
        255 => "Private use",
    }
}

/// <https://tools.ietf.org/html/draft-ietf-dane-protocol-23#section-7.3>
pub fn tlsa_selector_to_string(selector: u8) -> &'static str {
    match selector {
        0 => "Full Certificate",
        1 => "SubjectPublicKeyInfo",
        2..=254 => "Unassigned",
        255 => "Private use",
    }
}

/// <https://tools.ietf.org/html/draft-ietf-dane-protocol-23#section-7.4>
pub fn tlsa_matching_type_to_string(matching_type: u8) -> &'static str {
    match matching_type {
        0 => "No hash used",
        1 => "SHA-256",
        2 => "SHA-512",
        3..=254 => "Unassigned",
        255 => "Private use",
    }
}

#[cfg(test)]
#[path = "tests/dns_type.rs"]
mod tests;
