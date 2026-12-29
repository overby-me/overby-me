//! `src/resolve/resolved-dns-trust-anchor.c`: domains that we know DS or DNSKEY records for, and domains that are not signed for sure.

use std::collections::HashMap;
use std::io::BufReader;

use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::constants::conf_paths;
use sd_basic::errno::errno_of;
use sd_basic::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use sd_basic::fileio::{LONG_LINE_MAX, read_stripped_line};
use sd_basic::hexdecoct::{unbase64mem, unhexmem};
use sd_basic::parse_util::safe_atou16;
use sd_basic::sd_messages::SD_MESSAGE_DNSSEC_TRUST_ANCHOR_REVOKED;
use sd_basic::{log_struct, log_warning_errno_field};
use sd_dns::dns_answer::{DnsAnswerFlags, dns_answer_add, dns_answer_remove_by_rr};
use sd_dns::dns_domain::{dns_name_compare_func, dns_name_is_valid, dns_name_parent};
use sd_dns::dns_rr::*;
use sd_dns::dns_type::*;

use crate::dns_dnssec::{
    dnssec_rrsig_match_dnskey, dnssec_verify_dnskey_by_ds, dnssec_verify_rrset,
};
use crate::prelude::*;

/// Of <https://data.iana.org/root-anchors/root-anchors.xml>, with the key tag.
const ROOT_DIGESTS: [(u16, [u8; 32]); 2] = [
    (
        20326,
        [
            0xE0, 0x6D, 0x44, 0xB8, 0x0B, 0x8F, 0x1D, 0x39, 0xA9, 0x5C, 0x0B, 0x0D, 0x7C, 0x65,
            0xD0, 0x84, 0x58, 0xE8, 0x80, 0x40, 0x9B, 0xBC, 0x68, 0x34, 0x57, 0x10, 0x42, 0x37,
            0xC7, 0xF8, 0xEC, 0x8D,
        ],
    ),
    (
        38696,
        [
            0x68, 0x3D, 0x2D, 0x0A, 0xCB, 0x8C, 0x9B, 0x71, 0x2A, 0x19, 0x48, 0xB2, 0x7F, 0x74,
            0x12, 0x19, 0x29, 0x8D, 0x0A, 0x45, 0x0D, 0x61, 0x2C, 0x48, 0x3A, 0xF4, 0x44, 0xA4,
            0xC0, 0xFB, 0x2B, 0x16,
        ],
    ),
];

/// Domains that are very unlikely to ever be in the root zone. If they exist they are private, and thus not signed.
///
/// There is no need for `alt`, which is never looked up at all, see `dns_name_dont_resolve()`.
const PRIVATE_DOMAINS: &[&str] = &[
    // RFC 6761: for tests, and for the addresses of private networks.
    "test",
    "10.in-addr.arpa",
    "16.172.in-addr.arpa",
    "17.172.in-addr.arpa",
    "18.172.in-addr.arpa",
    "19.172.in-addr.arpa",
    "20.172.in-addr.arpa",
    "21.172.in-addr.arpa",
    "22.172.in-addr.arpa",
    "23.172.in-addr.arpa",
    "24.172.in-addr.arpa",
    "25.172.in-addr.arpa",
    "26.172.in-addr.arpa",
    "27.172.in-addr.arpa",
    "28.172.in-addr.arpa",
    "29.172.in-addr.arpa",
    "30.172.in-addr.arpa",
    "31.172.in-addr.arpa",
    "168.192.in-addr.arpa",
    "d.f.ip6.arpa",
    // RFC 6762 reserves it for mDNS, but a search domain may cause queries by DNS.
    "local",
    // Popular private zones that are never going to be delegated,
    // https://www.ietf.org/archive/id/draft-chapin-additional-reserved-tlds-02.txt
    "home",
    "corp",
    // RFC 6762, appendix G suggests them for private zones.
    "lan",
    "intranet",
    "internal",
    "private",
    // RFC 8375
    "home.arpa",
    // RFC 9462 does not mention DNSSEC, but it cannot be signed really.
    "resolver.arpa",
    // RFC 8880 says that the zone has to be an insecure delegation.
    "ipv4only.arpa",
    "170.0.0.192.in-addr.arpa",
    "171.0.0.192.in-addr.arpa",
];

#[derive(Default)]
pub struct DnsTrustAnchor {
    pub positive_by_key: HashMap<Rc<DnsResourceKey>, DnsAnswer>,
    pub negative_by_name: IndexSet<DnsName>,
    pub revoked_by_rr: IndexSet<Rc<DnsResourceRecord>>,
}

fn dns_trust_anchor_knows_domain_positive(d: &DnsTrustAnchor, name: &str) -> bool {
    [DNS_TYPE_DNSKEY, DNS_TYPE_DS].into_iter().any(|type_| {
        d.positive_by_key
            .contains_key(&DnsResourceKey::new(DNS_CLASS_IN, type_, name))
    })
}

/// Unless there are records for the root domain already, so that it is easy to override them.
fn dns_trust_anchor_add_builtin_positive(d: &mut DnsTrustAnchor) -> Result {
    if dns_trust_anchor_knows_domain_positive(d, ".") {
        return Ok(());
    }
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_DS, "");
    let mut answer = DnsAnswer::default();
    for (key_tag, digest) in ROOT_DIGESTS {
        let ds = Ds {
            key_tag,
            algorithm: DNSSEC_ALGORITHM_RSASHA256,
            digest_type: DNSSEC_DIGEST_SHA256,
            digest: digest.into(),
        };
        let rr = dns_resource_record_new(&key, DnsRData::Ds(ds));
        dns_answer_add(&mut answer, &rr, 0, DnsAnswerFlags::AUTHENTICATED, None)?;
    }
    d.positive_by_key.insert(key, answer);
    Ok(())
}

/// Unless there is any other one, so that it is easy to override them.
fn dns_trust_anchor_add_builtin_negative(d: &mut DnsTrustAnchor) {
    if !d.negative_by_name.is_empty() {
        return;
    }
    for name in PRIVATE_DOMAINS {
        if !dns_trust_anchor_knows_domain_positive(d, name) {
            d.negative_by_name.insert(DnsName::from(*name));
        }
    }
}

/// The domain at the beginning of a line. `at` is the file and the number of the line.
fn load_domain(p: &mut Option<&str>, at: &str, what: &str) -> Result<String> {
    let domain = extract_first_word(p, None, ExtractFlags::UNQUOTE)
        .map_err(|e| log_warning_errno!(e, "Unable to parse {what} {at}"))?
        .unwrap_or_default();
    if !dns_name_is_valid(&domain) {
        log_warning!("Domain name {domain} is invalid, at line {at}, ignoring line.");
        return Err(Errno::EINVAL);
    }
    Ok(domain)
}

/// Logs a warning, for `EINVAL`.
macro_rules! invalid {
    ($($arg:tt)+) => {{
        log_warning!($($arg)+);
        Errno::EINVAL
    }};
}

fn dns_trust_anchor_load_positive(d: &mut DnsTrustAnchor, at: &str, line: &str) -> Result {
    let mut p = Some(line);
    let domain = load_domain(&mut p, at, "domain in line")?;

    let words = extract_many_words::<2>(&mut p, None, ExtractFlags::empty())
        .map_err(|e| log_warning_errno!(e, "Unable to parse class and type in line {at}"))?;
    let [Some(class), Some(type_)] = words else {
        return Err(invalid!("Missing class or type in line {at}"));
    };
    if !class.eq_ignore_ascii_case("IN") {
        return Err(invalid!(
            "RR class {class} is not supported, ignoring line {at}."
        ));
    }

    let rr = if type_.eq_ignore_ascii_case("DS") {
        let words = extract_many_words::<3>(&mut p, None, ExtractFlags::empty()).map_err(|e| {
            log_warning_errno!(e, "Failed to parse DS parameters on line {at}");
            Errno::EINVAL
        })?;
        let [Some(key_tag), Some(algorithm), Some(digest_type)] = words else {
            return Err(invalid!("Missing DS parameters on line {at}"));
        };
        let kt = safe_atou16(&key_tag).map_err(|e| {
            log_warning_errno!(e, "Failed to parse DS key tag {key_tag} on line {at}")
        })?;
        let a = dnssec_algorithm_from_string(&algorithm)
            .ok_or_else(|| invalid!("Failed to parse DS algorithm {algorithm} on line {at}"))?;
        let dt = dnssec_digest_from_string(&digest_type)
            .ok_or_else(|| invalid!("Failed to parse DS digest type {digest_type} on line {at}"))?;
        let p = p
            .filter(|p| !p.is_empty())
            .ok_or_else(|| invalid!("Missing DS digest on line {at}"))?;
        let digest =
            unhexmem(p).map_err(|_e| invalid!("Failed to parse DS digest {p} on line {at}"))?;
        let ds = Ds {
            key_tag: kt,
            algorithm: a,
            digest_type: dt,
            digest,
        };
        dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_DS, domain, DnsRData::Ds(ds))
    } else if type_.eq_ignore_ascii_case("DNSKEY") {
        let words = extract_many_words::<3>(&mut p, None, ExtractFlags::empty())
            .map_err(|e| log_warning_errno!(e, "Failed to parse DNSKEY parameters on line {at}"))?;
        let [Some(flags), Some(protocol), Some(algorithm)] = words else {
            return Err(invalid!("Missing DNSKEY parameters on line {at}"));
        };
        if protocol != "3" {
            return Err(invalid!("DNSKEY Protocol is not 3 on line {at}"));
        }
        let f = safe_atou16(&flags).map_err(|e| {
            log_warning_errno_field!(e, "Failed to parse DNSKEY flags field {flags} on line {at}")
        })?;
        if f & DNSKEY_FLAG_ZONE_KEY == 0 {
            return Err(invalid!("DNSKEY lacks zone key bit set on line {at}"));
        }
        if f & DNSKEY_FLAG_REVOKE != 0 {
            return Err(invalid!("DNSKEY is already revoked on line {at}"));
        }
        let a = dnssec_algorithm_from_string(&algorithm)
            .ok_or_else(|| invalid!("Failed to parse DNSKEY algorithm {algorithm} on line {at}"))?;
        let p = p
            .filter(|p| !p.is_empty())
            .ok_or_else(|| invalid!("Missing DNSKEY key on line {at}"))?;
        let key = unbase64mem(p).map_err(|e| {
            log_warning_errno_field!(e, "Failed to parse DNSKEY key data {p} on line {at}")
        })?;
        let dnskey = Dnskey {
            flags: f,
            protocol: 3,
            algorithm: a,
            key,
        };
        let rdata = DnsRData::Dnskey(dnskey);
        dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_DNSKEY, domain, rdata)
    } else {
        return Err(invalid!(
            "RR type {type_} is not supported, ignoring line {at}."
        ));
    };

    let answer = d.positive_by_key.entry(rr.key.clone()).or_default();
    dns_answer_add(answer, &rr, 0, DnsAnswerFlags::AUTHENTICATED, None)
        .map_err(|e| log_error_errno!(e, "Failed to add trust anchor RR"))?;
    Ok(())
}

fn dns_trust_anchor_load_negative(d: &mut DnsTrustAnchor, at: &str, line: &str) -> Result {
    let mut p = Some(line);
    let domain = load_domain(&mut p, at, "line")?;
    if p.is_some_and(|p| !p.is_empty()) {
        return Err(invalid!("Trailing garbage at line {at}, ignoring line."));
    }
    d.negative_by_name.insert(DnsName(domain));
    Ok(())
}

/// Calls the function with every line that is neither empty nor a comment. What it returns does not matter.
fn dns_trust_anchor_load_files(
    d: &mut DnsTrustAnchor,
    dirs: &[String],
    suffix: &str,
    loader: fn(&mut DnsTrustAnchor, &str, &str) -> Result,
) -> Result {
    let files = conf_files_list_strv(Some(suffix), None, ConfFilesFlags::WARN, dirs)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate {suffix} trust anchor files"))?;
    for f in files {
        let g = match std::fs::File::open(&f) {
            Ok(g) => g,
            Err(e) => {
                let e = errno_of(&e);
                if e != Errno::ENOENT {
                    log_warning_errno!(e, "Failed to open '{f}', ignoring");
                }
                continue;
            }
        };
        let mut g = BufReader::new(g);
        let mut n = 0;
        loop {
            let line = match read_stripped_line(&mut g, LONG_LINE_MAX) {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(e) => {
                    log_warning_errno!(e, "Failed to read '{f}', ignoring");
                    break;
                }
            };
            n += 1;
            if !line.is_empty() && !line.starts_with(';') {
                let _ = loader(d, &format!("{f}:{n}"), &line);
            }
        }
    }
    Ok(())
}

fn dns_trust_anchor_dump(d: &DnsTrustAnchor) {
    if d.positive_by_key.is_empty() {
        log_info!("No positive trust anchors defined.");
    } else {
        log_info!("Positive Trust Anchors:");
        for item in d.positive_by_key.values().flatten() {
            log_info!("{}", item.rr);
        }
    }

    if d.negative_by_name.is_empty() {
        log_info!("No negative trust anchors defined.");
    } else {
        let mut l: Vec<_> = d.negative_by_name.iter().map(|name| &**name).collect();
        l.sort_by(|a, b| dns_name_compare_func(a, b));
        log_info!("Negative trust anchors: {}", l.join(" "));
    }
}

/// From the files, and what is built in. Files that cannot be loaded are no reason to fail.
pub fn dns_trust_anchor_load(d: &mut DnsTrustAnchor) -> Result {
    load_from(d, &conf_paths("dnssec-trust-anchors.d"))
}

fn load_from(d: &mut DnsTrustAnchor, dirs: &[String]) -> Result {
    let _ = dns_trust_anchor_load_files(d, dirs, ".positive", dns_trust_anchor_load_positive);
    let _ = dns_trust_anchor_load_files(d, dirs, ".negative", dns_trust_anchor_load_negative);

    dns_trust_anchor_add_builtin_positive(d)
        .map_err(|e| log_error_errno!(e, "Failed to add built-in positive trust anchor"))?;
    dns_trust_anchor_add_builtin_negative(d);
    dns_trust_anchor_dump(d);
    Ok(())
}

pub fn dns_trust_anchor_flush(d: &mut DnsTrustAnchor) {
    *d = DnsTrustAnchor::default();
}

/// `None` if there is nothing about it, as for all but DS and DNSKEY.
pub fn dns_trust_anchor_lookup_positive(
    d: &DnsTrustAnchor,
    key: &DnsResourceKey,
) -> Result<Option<DnsAnswer>> {
    if !matches!(key.type_, DNS_TYPE_DS | DNS_TYPE_DNSKEY) {
        return Ok(None);
    }
    Ok(d.positive_by_key.get(key).cloned())
}

/// Whether the name is below a domain that is known not to be signed, RFC 7646, section 1.1.
pub fn dns_trust_anchor_lookup_negative(d: &DnsTrustAnchor, name: &str) -> Result<bool> {
    let mut name = name;
    loop {
        if d.negative_by_name.contains(&DnsName::from(name)) {
            return Ok(true);
        }
        if dns_trust_anchor_knows_domain_positive(d, name) || !dns_name_parent(&mut name)? {
            return Ok(false);
        }
    }
}

/// Whether it was a trust anchor.
fn dns_trust_anchor_remove_revoked(
    d: &mut DnsTrustAnchor,
    rr: &Rc<DnsResourceRecord>,
) -> Result<bool> {
    d.revoked_by_rr.insert(rr.clone());

    let Some(answer) = d.positive_by_key.get_mut(&*rr.key) else {
        return Ok(false);
    };
    if !dns_answer_remove_by_rr(answer, rr)? {
        return Ok(false);
    }
    log_struct!(
        LOG_WARNING,
        ["MESSAGE_ID" => SD_MESSAGE_DNSSEC_TRUST_ANCHOR_REVOKED, "TRUST_ANCHOR" => rr],
        "DNSSEC trust anchor {rr} has been revoked.\n\
         Please update the trust anchor, or upgrade your operating system."
    );
    if answer.is_empty() {
        d.positive_by_key.remove(&*rr.key);
    }
    Ok(true)
}

fn dns_trust_anchor_check_revoked_one(
    d: &mut DnsTrustAnchor,
    revoked_dnskey: &DnsResourceRecord,
    revoked: &Dnskey,
) -> Result {
    let key = &revoked_dnskey.key;

    if let Some(a) = d.positive_by_key.get(&**key).cloned() {
        // The key itself, which is not revoked in our version of it.
        let anchor = a.iter().find(|item| {
            item.rr.dnskey().is_some_and(|anchor| {
                (anchor.protocol, anchor.algorithm) == (revoked.protocol, revoked.algorithm)
                    && (anchor.flags ^ revoked.flags) & !DNSKEY_FLAG_REVOKE == 0
                    && anchor.key == revoked.key
            })
        });
        if let Some(anchor) = anchor {
            let _ = dns_trust_anchor_remove_revoked(d, &anchor.rr);
        }
    }

    let ds_key = DnsResourceKey::new(key.class, DNS_TYPE_DS, key.name());
    if let Some(a) = d.positive_by_key.get(&ds_key).cloned() {
        for anchor in &a {
            // Our digest is the one of the key without the bit, but the one we got has it.
            if dnssec_verify_dnskey_by_ds(revoked_dnskey, &anchor.rr, true)? {
                let _ = dns_trust_anchor_remove_revoked(d, &anchor.rr);
                break;
            }
        }
    }
    Ok(())
}

/// Whether the DNSKEY is revoked, says so with a signature of its own among `rrs`, and is one of a domain that we have a trust anchor
/// for. If it is a trust anchor itself, that is removed.
pub fn dns_trust_anchor_check_revoked(
    d: &mut DnsTrustAnchor,
    dnskey: &Rc<DnsResourceRecord>,
    rrs: &DnsAnswer,
) -> Result<bool> {
    let Some(key) = dnskey.dnskey() else {
        return Ok(false);
    };
    if key.flags & DNSKEY_FLAG_REVOKE == 0
        || !dns_trust_anchor_knows_domain_positive(d, dnskey.key.name())
    {
        return Ok(false);
    }

    for item in rrs {
        let rrsig = &item.rr;
        if rrsig.rrsig().is_none() || !dnssec_rrsig_match_dnskey(rrsig, dnskey, true)? {
            continue;
        }
        let result = dnssec_verify_rrset(rrs, &dnskey.key, rrsig, dnskey, USEC_INFINITY)?;
        if result == DnssecResult::Validated {
            dns_trust_anchor_check_revoked_one(d, dnskey, key)?;
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn dns_trust_anchor_is_revoked(d: &DnsTrustAnchor, rr: &DnsResourceRecord) -> Result<bool> {
    Ok(matches!(rr.key.type_, DNS_TYPE_DS | DNS_TYPE_DNSKEY) && d.revoked_by_rr.contains(rr))
}

#[cfg(test)]
#[path = "tests/dns_trust_anchor.rs"]
mod tests;
