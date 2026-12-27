//! `src/resolve/resolved-dns-dnssec.c`: validating answers with signatures.
//!
//! The chain of trust: records are protected by RRSIG records together with DNSKEY records of the same zone. Those are protected in
//! the same way, or by a DS record of a zone higher up, which is protected like any other record.

use std::ops::ControlFlow;

use sd_basic::bitmap::Bitmap;
use sd_basic::hexdecoct::base32hexmem;
use sd_basic::string_table;
use sd_basic::time::{USEC_PER_HOUR, USEC_PER_MINUTE, now};
use sd_dns::dns_answer::{DnsAnswerFlags, DnsAnswerItem, dns_answer_contains_zone_nsec3};
use sd_dns::dns_domain::*;
use sd_dns::dns_rr::*;
use sd_dns::dns_type::*;

use crate::dns_dnssec_crypto::*;
use crate::prelude::*;

const VERIFY_RRS_MAX: usize = 256;

/// How wrong the clock may be: enough for confusion about daylight saving time.
const SKEW_MAX: Usec = USEC_PER_HOUR + 10 * USEC_PER_MINUTE;

/// RFC 5155 says that more than 2500 are never useful, but RFC 9276, section 3.2 that we should accept less.
const NSEC3_ITERATIONS_MAX: u16 = 100;

string_table! {
    pub enum DnssecResult {
        // By dnssec_verify_rrset().
        Validated = "validated",
        /// By the signature of a wildcard, NSEC or NSEC3 have to be checked as well.
        ValidatedWildcard = "validated-wildcard",
        Invalid = "invalid",
        SignatureExpired = "signature-expired",
        UnsupportedAlgorithm = "unsupported-algorithm",
        TooManyValidations = "too-many-validations",

        // By dnssec_verify_rrset_search() as well.
        NoSignature = "no-signature",
        MissingKey = "missing-key",

        // By transactions.
        Unsigned = "unsigned",
        FailedAuxiliary = "failed-auxiliary",
        NsecMismatch = "nsec-mismatch",
        IncompatibleServer = "incompatible-server",
        UpstreamFailure = "upstream-failure",
    }
}

string_table! {
    pub enum DnssecVerdict {
        Secure = "secure",
        Insecure = "insecure",
        Bogus = "bogus",
        Indeterminate = "indeterminate",
    }
}

/// How many invalid signatures of a set we put up with.
pub const DNSSEC_INVALID_MAX: u32 = 5;

/// How many signatures are checked for one transaction.
pub const DNSSEC_VALIDATION_MAX: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnssecNsecResult {
    /// There is no NSEC or NSEC3 that fits.
    NoRr,
    /// There is none for what was asked, but one for a CNAME.
    Cname,
    UnsupportedAlgorithm,
    Nxdomain,
    Nodata,
    Found,
    Optout,
}

/// What [`dnssec_verify_rrset_search`] found.
pub struct DnssecVerifySearch {
    pub result: DnssecResult,
    /// The signature that was valid.
    pub rrsig: Option<Rc<DnsResourceRecord>>,
    /// The return value in C: how many signatures were checked.
    pub n_validations: u32,
}

/// Whether the key is the one the signature was made with.
pub fn dnssec_rrsig_match_dnskey(
    rrsig: &DnsResourceRecord,
    dnskey: &DnsResourceRecord,
    revoked_ok: bool,
) -> Result<bool> {
    let sig = rrsig.rrsig().ok_or(Errno::EINVAL)?;
    let Some(key) = dnskey.dnskey() else {
        return Ok(false);
    };
    Ok(dnskey.key.class == rrsig.key.class
        && key.flags & DNSKEY_FLAG_ZONE_KEY != 0
        && (revoked_ok || key.flags & DNSKEY_FLAG_REVOKE == 0)
        && key.protocol == 3
        && key.algorithm == sig.algorithm
        && dnssec_keytag(dnskey, false) == sig.key_tag
        && dns_name_equal(dnskey.key.name(), &sig.signer)?)
}

/// Whether the signature protects the records of the key.
pub fn dnssec_key_match_rrsig(key: &DnsResourceKey, rrsig: &DnsResourceRecord) -> Result<bool> {
    let Some(sig) = rrsig.rrsig() else {
        return Ok(false);
    };
    Ok(rrsig.key.class == key.class
        && sig.type_covered == key.type_
        && dns_name_equal(rrsig.key.name(), key.name())?)
}

fn dnssec_rsa_verify(
    hash_algorithm: Digest,
    hash: &[u8],
    rrsig: &Rrsig,
    dnskey: &Dnskey,
) -> Result<bool> {
    // The size of the exponent, in one byte or in two after a zero.
    let (exponent_size, rest) = match &dnskey.key[..] {
        [0, a, b, rest @ ..] => match usize::from(u16::from_be_bytes([*a, *b])) {
            ..256 => return Err(Errno::EINVAL),
            n => (n, rest),
        },
        [] | [0, ..] => return Err(Errno::EINVAL),
        [n, rest @ ..] => (usize::from(*n), rest),
    };
    let (exponent, modulus) = rest
        .split_at_checked(exponent_size)
        .filter(|(_, modulus)| !modulus.is_empty())
        .ok_or(Errno::EINVAL)?;
    dnssec_rsa_verify_raw(hash_algorithm, &rrsig.signature, hash, exponent, modulus)
}

fn dnssec_ecdsa_verify(
    hash_algorithm: Digest,
    hash: &[u8],
    rrsig: &Rrsig,
    dnskey: &Dnskey,
) -> Result<bool> {
    let (curve, key_size) = match rrsig.algorithm {
        DNSSEC_ALGORITHM_ECDSAP256SHA256 => (c"prime256v1", 32),
        DNSSEC_ALGORITHM_ECDSAP384SHA384 => (c"secp384r1", 48),
        _ => return Err(Errno::EOPNOTSUPP),
    };
    if dnskey.key.len() != key_size * 2 || rrsig.signature.len() != key_size * 2 {
        return Err(Errno::EINVAL);
    }
    let (r, s) = rrsig.signature.split_at(key_size);
    // The first byte says that the key is not compressed.
    let q = [&[0x04][..], &dnskey.key].concat();
    dnssec_ecdsa_verify_raw(hash_algorithm, curve, r, s, hash, &q)
}

fn dnssec_eddsa_verify(data: &[u8], rrsig: &Rrsig, dnskey: &Dnskey) -> Result<bool> {
    const KEY_SIZE: usize = 32;
    if dnskey.key.len() != KEY_SIZE || rrsig.signature.len() != KEY_SIZE * 2 {
        return Err(Errno::EINVAL);
    }
    dnssec_eddsa_verify_raw(&rrsig.signature, data, &dnskey.key)
}

/// Checks whether the signature makes sense at all, `EINVAL` if not, and finds out how many labels to skip for its signer and source.
fn dnssec_rrsig_prepare(rrsig: &DnsResourceRecord) -> Result {
    if rrsig.n_skip_labels_source.get().is_some() {
        return Ok(());
    }
    let sig = rrsig.rrsig().ok_or(Errno::EINVAL)?;
    if sig.inception > sig.expiration {
        return Err(Errno::EINVAL);
    }

    let name = rrsig.key.name();
    let labels = usize::from(sig.labels);
    let n_key_labels = dns_name_count_labels(name)?;
    let n_signer_labels = dns_name_count_labels(&sig.signer)?;
    if labels > n_key_labels || n_signer_labels > labels {
        return Err(Errno::EINVAL);
    }

    // The signer has to be a suffix of the name.
    let suffix = dns_name_skip(name, n_key_labels - n_signer_labels)?.ok_or(Errno::EINVAL)?;
    if !dns_name_equal(suffix, &sig.signer)? {
        return Err(Errno::EINVAL);
    }

    // There are 127 labels at most.
    let skip = |n| Some((n_key_labels - n) as u8);
    rrsig.n_skip_labels_source.set(skip(labels));
    rrsig.n_skip_labels_signer.set(skip(n_signer_labels));
    Ok(())
}

fn dnssec_rrsig_expired(rrsig: &Rrsig, realtime: Usec) -> bool {
    let realtime = match realtime {
        USEC_INFINITY => now(libc::CLOCK_REALTIME),
        t => t,
    };
    let expiration = Usec::from(rrsig.expiration) * USEC_PER_SEC;
    let inception = Usec::from(rrsig.inception) * USEC_PER_SEC;
    if inception > expiration {
        return true;
    }
    // Clocks may be wrong by a tenth of the time it is valid, as unbound sees it.
    let skew = ((expiration - inception) / 10).min(SKEW_MAX);
    realtime < inception.saturating_sub(skew) || realtime > expiration.saturating_add(skew)
}

/// The digest that is signed. We have all algorithms that RFC 6944 demands or recommends, and none that it calls optional or
/// forbids.
fn algorithm_to_implementation_id(algorithm: u8) -> Option<Digest> {
    match algorithm {
        DNSSEC_ALGORITHM_RSASHA1 | DNSSEC_ALGORITHM_RSASHA1_NSEC3_SHA1 => Some(Digest::Sha1),
        DNSSEC_ALGORITHM_RSASHA256 | DNSSEC_ALGORITHM_ECDSAP256SHA256 => Some(Digest::Sha256),
        DNSSEC_ALGORITHM_ECDSAP384SHA384 => Some(Digest::Sha384),
        DNSSEC_ALGORITHM_RSASHA512 => Some(Digest::Sha512),
        _ => None,
    }
}

/// Takes over what the signature says about the records.
fn dnssec_fix_rrset_ttl(list: &[&Rc<DnsResourceRecord>], rrsig: &DnsResourceRecord, sig: &Rrsig) {
    let expiry = Usec::from(sig.expiration) * USEC_PER_SEC;
    for rr in list {
        // RFC 4035, section 5.3.3
        let ttl = rr.ttl.get().min(sig.original_ttl).min(rrsig.ttl.get());
        if ttl != rr.ttl.replace(ttl) {
            dns_resource_record_clear_wire_format(rr);
        }
        rr.expiry.set(expiry);
        rr.n_skip_labels_source
            .set(rrsig.n_skip_labels_source.get());
        rr.n_skip_labels_signer
            .set(rrsig.n_skip_labels_signer.get());
    }
    rrsig.expiry.set(expiry);
}

/// What was signed. `list` are the records in canonical order, with their wire format.
fn dnssec_rrset_serialize_sig(
    sig: &Rrsig,
    source: &str,
    list: &[(&Rc<DnsResourceRecord>, Rc<WireFormat>)],
    wildcard: bool,
) -> Result<Vec<u8>> {
    let mut d = Vec::new();
    d.extend(sig.type_covered.to_be_bytes());
    d.extend([sig.algorithm, sig.labels]);
    d.extend(sig.original_ttl.to_be_bytes());
    d.extend(sig.expiration.to_be_bytes());
    d.extend(sig.inception.to_be_bytes());
    d.extend(sig.key_tag.to_be_bytes());
    d.extend(name_to_wire_format(&sig.signer)?);

    let name = name_to_wire_format(source)?;
    for (rr, wire_format) in list {
        if wildcard {
            d.extend(b"\x01*");
        }
        d.extend(&name);
        d.extend(rr.key.type_.to_be_bytes());
        d.extend(rr.key.class.to_be_bytes());
        d.extend(sig.original_ttl.to_be_bytes());
        let rdata = wire_format.rdata();
        d.extend((rdata.len() as u16).to_be_bytes());
        d.extend(rdata);
    }
    Ok(d)
}

/// In canonical form.
fn name_to_wire_format(name: &str) -> Result<Vec<u8>> {
    dns_name_to_wire_format(name, DNS_WIRE_FORMAT_HOSTNAME_MAX, true)
}

/// `EOPNOTSUPP` for an algorithm that we do not support, or that this system does not allow.
fn dnssec_rrset_verify_sig(sig: &Rrsig, dnskey: &Dnskey, sig_data: &[u8]) -> Result<bool> {
    let r = match sig.algorithm {
        DNSSEC_ALGORITHM_ED25519 => dnssec_eddsa_verify(sig_data, sig, dnskey),
        algorithm => {
            let md = algorithm_to_implementation_id(algorithm).ok_or(Errno::EOPNOTSUPP)?;
            let hash = digest(md, &[sig_data])?;
            match algorithm {
                DNSSEC_ALGORITHM_ECDSAP256SHA256 | DNSSEC_ALGORITHM_ECDSAP384SHA384 => {
                    dnssec_ecdsa_verify(md, &hash, sig, dnskey)
                }
                _ => dnssec_rsa_verify(md, &hash, sig, dnskey),
            }
        }
    };
    r.map_err(dnssec_verify_errno)
}

/// Verifies the records of the answer that belong to the key. The signature has to match the DNSKEY already.
pub fn dnssec_verify_rrset(
    answer: &DnsAnswer,
    key: &DnsResourceKey,
    rrsig: &DnsResourceRecord,
    dnskey: &DnsResourceRecord,
    realtime: Usec,
) -> Result<DnssecResult> {
    dlopen_libcrypto()?;

    let sig = rrsig.rrsig().ok_or(Errno::EINVAL)?;
    let dnskey = dnskey.dnskey().ok_or(Errno::EINVAL)?;

    dnssec_rrsig_prepare(rrsig)?;
    if dnssec_rrsig_expired(sig, realtime) {
        return Ok(DnssecResult::SignatureExpired);
    }

    let name = key.name();
    // Some are only signed in the apex of a zone, while DS are everywhere but there.
    let in_apex = || dns_name_equal(&sig.signer, name);
    if (dns_type_apex_only(sig.type_covered) && !in_apex()?)
        || (sig.type_covered == DNS_TYPE_DS && in_apex()?)
    {
        return Ok(DnssecResult::Invalid);
    }

    let (n_stripped, mut source) = dns_name_suffix(name, sig.labels.into())?;
    let mut wildcard = n_stripped > 0;
    if wildcard && !dns_type_may_wildcard(sig.type_covered) {
        return Ok(DnssecResult::Invalid);
    }
    if n_stripped == 1 && dns_name_startswith(name, "*")? {
        // Not made from the wildcard, but the wildcard itself.
        source = name;
        wildcard = false;
    }

    let mut list = Vec::new();
    for item in answer {
        if !dns_resource_key_equal(key, &item.rr.key)? {
            continue;
        }
        list.push((
            &item.rr,
            dns_resource_record_to_wire_format(&item.rr, true)?,
        ));
        if list.len() > VERIFY_RRS_MAX {
            return Err(Errno::E2BIG);
        }
    }
    if list.is_empty() {
        return Err(Errno::ENODATA);
    }
    // The canonical order of RFC 4034, section 6.3.
    list.sort_by(|(_, a), (_, b)| a.rdata().cmp(b.rdata()));

    let sig_data = dnssec_rrset_serialize_sig(sig, source, &list, wildcard)?;
    match dnssec_rrset_verify_sig(sig, dnskey, &sig_data) {
        Err(Errno::EOPNOTSUPP) => Ok(DnssecResult::UnsupportedAlgorithm),
        Err(e) => Err(e),
        Ok(false) => Ok(DnssecResult::Invalid),
        Ok(true) => {
            let list: Vec<_> = list.into_iter().map(|(rr, _)| rr).collect();
            dnssec_fix_rrset_ttl(&list, rrsig, sig);
            Ok(if wildcard {
                DnssecResult::ValidatedWildcard
            } else {
                DnssecResult::Validated
            })
        }
    }
}

/// Verifies the records of the answer that belong to the key with the signatures in it and any of the keys. `realtime` is
/// `USEC_INFINITY` for now.
pub fn dnssec_verify_rrset_search(
    answer: &DnsAnswer,
    key: &DnsResourceKey,
    validated_dnskeys: &DnsAnswer,
    realtime: Usec,
) -> Result<DnssecVerifySearch> {
    if answer.is_empty() {
        return Err(Errno::ENODATA);
    }

    let mut realtime = realtime;
    let mut n_validations = 0;
    let (mut found_rrsig, mut found_invalid) = (false, false);
    let (mut found_expired_rrsig, mut found_unsupported_algorithm) = (false, false);

    for rrsig in answer.iter().map(|item| &item.rr) {
        if !dnssec_key_match_rrsig(key, rrsig)? {
            continue;
        }
        found_rrsig = true;

        for dnskey in validated_dnskeys {
            if !dnssec_rrsig_match_dnskey(rrsig, &dnskey.rr, false)? {
                continue;
            }
            if !dnskey.flags.contains(DnsAnswerFlags::AUTHENTICATED) {
                // We could not authenticate this key, but it may be valid all the same. The answer is insecure at best.
                found_unsupported_algorithm = true;
                continue;
            }

            // The same time for all of them.
            if realtime == USEC_INFINITY {
                realtime = now(libc::CLOCK_REALTIME);
            }
            if n_validations > DNSSEC_INVALID_MAX {
                return Ok(DnssecVerifySearch {
                    result: DnssecResult::TooManyValidations,
                    rrsig: None,
                    n_validations,
                });
            }

            let result = dnssec_verify_rrset(answer, key, rrsig, &dnskey.rr, realtime)?;
            n_validations += 1;
            // Tags are not unique, so another key or signature may do if this one does not.
            match result {
                DnssecResult::Validated | DnssecResult::ValidatedWildcard => {
                    return Ok(DnssecVerifySearch {
                        result,
                        rrsig: Some(rrsig.clone()),
                        n_validations,
                    });
                }
                DnssecResult::UnsupportedAlgorithm => found_unsupported_algorithm = true,
                DnssecResult::SignatureExpired => found_expired_rrsig = true,
                _ => found_invalid = true,
            }
        }
    }

    let result = if found_expired_rrsig {
        DnssecResult::SignatureExpired
    } else if found_unsupported_algorithm {
        DnssecResult::UnsupportedAlgorithm
    } else if found_invalid {
        DnssecResult::Invalid
    } else if found_rrsig {
        DnssecResult::MissingKey
    } else {
        DnssecResult::NoSignature
    };
    Ok(DnssecVerifySearch {
        result,
        rrsig: None,
        n_validations,
    })
}

/// Whether there is a signature for the records of the key.
pub fn dnssec_has_rrsig(a: &DnsAnswer, key: &DnsResourceKey) -> Result<bool> {
    for item in a {
        if dnssec_key_match_rrsig(key, &item.rr)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn digest_to_hash_md(algorithm: u8) -> Option<Digest> {
    match algorithm {
        DNSSEC_DIGEST_SHA1 => Some(Digest::Sha1),
        DNSSEC_DIGEST_SHA256 => Some(Digest::Sha256),
        DNSSEC_DIGEST_SHA384 => Some(Digest::Sha384),
        _ => None,
    }
}

/// Whether the DS record is about this key, RFC 4035, section 5.2. `EKEYREJECTED` for a key that is no good, `EOPNOTSUPP` for a
/// digest that we do not support. With `mask_revoke` as if the key was not revoked.
pub fn dnssec_verify_dnskey_by_ds(
    dnskey: &DnsResourceRecord,
    ds: &DnsResourceRecord,
    mask_revoke: bool,
) -> Result<bool> {
    dlopen_libcrypto()?;

    let key = dnskey.dnskey().ok_or(Errno::EINVAL)?;
    let d = ds.ds().ok_or(Errno::EINVAL)?;
    if key.flags & DNSKEY_FLAG_ZONE_KEY == 0
        || (!mask_revoke && key.flags & DNSKEY_FLAG_REVOKE != 0)
        || key.protocol != 3
    {
        return Err(Errno::EKEYREJECTED);
    }
    if key.algorithm != d.algorithm || dnssec_keytag(dnskey, mask_revoke) != d.key_tag {
        return Ok(false);
    }

    let name = name_to_wire_format(dnskey.key.name())?;
    let md = digest_to_hash_md(d.digest_type).ok_or(Errno::EOPNOTSUPP)?;
    if d.digest.len() != md.size() {
        return Ok(false);
    }
    let flags = if mask_revoke {
        key.flags & !DNSKEY_FLAG_REVOKE
    } else {
        key.flags
    };
    let hash = digest(
        md,
        &[
            &name,
            &flags.to_be_bytes(),
            &[key.protocol, key.algorithm],
            &key.key,
        ],
    )?;
    Ok(hash == d.digest)
}

/// Whether one of the DS records is about this key. `EOPNOTSUPP` if there is none, but one with a digest that we do not support.
pub fn dnssec_verify_dnskey_by_ds_search(
    dnskey: &DnsResourceRecord,
    validated_ds: &DnsAnswer,
) -> Result<bool> {
    if dnskey.key.type_ != DNS_TYPE_DNSKEY {
        return Ok(false);
    }
    let mut found_unsupported_algorithm = false;
    for item in validated_ds {
        let ds = &item.rr;
        if !item.flags.contains(DnsAnswerFlags::AUTHENTICATED)
            || ds.key.type_ != DNS_TYPE_DS
            || ds.key.class != dnskey.key.class
            || !dns_name_equal(dnskey.key.name(), ds.key.name())?
        {
            continue;
        }
        match dnssec_verify_dnskey_by_ds(dnskey, ds, false) {
            Ok(true) => return Ok(true),
            Ok(false) | Err(Errno::EKEYREJECTED) => {}
            Err(Errno::EOPNOTSUPP) => found_unsupported_algorithm = true,
            Err(e) => return Err(e),
        }
    }
    if found_unsupported_algorithm {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(false)
}

fn nsec3_hash_to_hash_md(algorithm: u8) -> Option<Digest> {
    match algorithm {
        NSEC3_ALGORITHM_SHA1 => Some(Digest::Sha1),
        _ => None,
    }
}

/// The hash of a name with the parameters of the record. `EOPNOTSUPP` if we do not support them.
pub fn dnssec_nsec3_hash(nsec3: &DnsResourceRecord, name: &str) -> Result<Vec<u8>> {
    dlopen_libcrypto()?;

    let d = nsec3.nsec3().ok_or(Errno::EINVAL)?;
    if d.iterations > NSEC3_ITERATIONS_MAX {
        log_debug!("Ignoring NSEC3 RR {nsec3} with excessive number of iterations.");
        return Err(Errno::EOPNOTSUPP);
    }
    let algorithm = nsec3_hash_to_hash_md(d.algorithm).ok_or(Errno::EOPNOTSUPP)?;
    if d.next_hashed_name.len() != algorithm.size() {
        return Err(Errno::EINVAL);
    }

    let mut result = digest(algorithm, &[&name_to_wire_format(name)?, &d.salt])?;
    for _ in 0..d.iterations {
        result = digest(algorithm, &[&result, &d.salt])?;
    }
    Ok(result)
}

/// Whether we can use the record, and if there is another one, whether both are of the same zone. Returns its data if so.
fn nsec3_is_good<'a>(
    rr: &'a DnsResourceRecord,
    nsec3: Option<&DnsResourceRecord>,
) -> Result<Option<&'a Nsec3>> {
    let Some(d) = rr.nsec3() else {
        return Ok(None);
    };
    // RFC 5155, section 8.2 says that we have to ignore others than 0 and 1.
    if d.flags > 1
        || nsec3_hash_to_hash_md(d.algorithm).is_none()
        || d.iterations > NSEC3_ITERATIONS_MAX
        // Made from a wildcard. For one that is not signed correctly we do not know, but do not trust it anyway.
        || !matches!(rr.n_skip_labels_source.get(), Some(0) | None)
        // Elsewhere than one label below the zone.
        || !matches!(rr.n_skip_labels_signer.get(), Some(1) | None)
    {
        return Ok(None);
    }

    let Some(nsec3) = nsec3.filter(|n| !std::ptr::eq(*n, rr)) else {
        return Ok(Some(d));
    };
    let Some(other) = nsec3.nsec3() else {
        return Ok(None);
    };
    if rr.key.class != nsec3.key.class
        || (d.algorithm, d.iterations, &d.salt) != (other.algorithm, other.iterations, &other.salt)
    {
        return Ok(None);
    }
    let (mut a, mut b) = (rr.key.name(), nsec3.key.name());
    let same = dns_name_parent(&mut a)? && dns_name_parent(&mut b)? && dns_name_equal(a, b)?;
    Ok(same.then_some(d))
}

fn nsec3_hashed_domain_format(hashed: &[u8], zone: &str) -> String {
    format!("{}.{zone}", base32hexmem(hashed, false))
}

/// With the size of the hash.
fn nsec3_hashed_domain_make(
    nsec3: &DnsResourceRecord,
    domain: &str,
    zone: &str,
) -> Result<(String, usize)> {
    let hashed = dnssec_nsec3_hash(nsec3, domain)?;
    Ok((nsec3_hashed_domain_format(&hashed, zone), hashed.len()))
}

/// Whether the types have the first, or else the second one.
fn nsec_result(types: &Bitmap, type_: u16) -> DnssecNsecResult {
    if types.is_set(type_.into()) {
        DnssecNsecResult::Found
    } else if types.is_set(DNS_TYPE_CNAME.into()) {
        DnssecNsecResult::Cname
    } else {
        DnssecNsecResult::Nodata
    }
}

/// Of a delegation, as seen from the parent zone.
fn is_delegation(types: &Bitmap) -> bool {
    types.is_set(DNS_TYPE_NS.into()) && !types.is_set(DNS_TYPE_SOA.into())
}

/// What [`dnssec_nsec_test`] returns if it cannot tell.
const fn unknown(result: DnssecNsecResult) -> (DnssecNsecResult, bool, u32) {
    (result, false, u32::MAX)
}

/// The NSEC3 record of the closest encloser of `name` with its flags, the name of the encloser, and the next closer name, `None` if
/// the encloser is the name itself. Or what there is to say without one.
#[allow(clippy::type_complexity)]
fn closest_encloser<'a>(
    answer: &'a DnsAnswer,
    name: &'a str,
    zone_rr: &DnsResourceRecord,
    zone: &str,
) -> Result<ControlFlow<DnssecNsecResult, (&'a DnsAnswerItem, &'a Nsec3, &'a str, Option<&'a str>)>>
{
    let (mut p, mut pp) = (name, None);
    loop {
        let (hashed_domain, hashed_size) = match nsec3_hashed_domain_make(zone_rr, p, zone) {
            Err(Errno::EOPNOTSUPP) => {
                return Ok(ControlFlow::Break(DnssecNsecResult::UnsupportedAlgorithm));
            }
            r => r?,
        };
        for item in answer {
            let Some(d) = nsec3_is_good(&item.rr, Some(zone_rr))? else {
                continue;
            };
            if d.next_hashed_name.len() == hashed_size
                && dns_name_equal(item.rr.key.name(), &hashed_domain)?
            {
                return Ok(ControlFlow::Continue((item, d, p, pp)));
            }
        }
        pp = Some(p);
        if !dns_name_parent(&mut p)? {
            return Ok(ControlFlow::Break(DnssecNsecResult::NoRr));
        }
    }
}

/// RFC 5155, section 8: looks for a record that is about the name itself, and if there is none for the closest encloser. Then for a
/// proof that there is no closer one, and either that there is no wildcard below the encloser, or for the record of the wildcard.
///
/// This shows that what was asked for exists, or NXDOMAIN or NODATA, or nothing at all because a record with the opt-out bit is
/// involved. If records are missing it is `NoRr`.
fn dnssec_test_nsec3(
    answer: &DnsAnswer,
    key: &DnsResourceKey,
) -> Result<(DnssecNsecResult, bool, u32)> {
    const AUTHENTICATED: DnsAnswerFlags = DnsAnswerFlags::AUTHENTICATED;

    // Any record of the zone does, all of a reply have to have the same parameters.
    let mut zone = key.name();
    let zone_rr = 'zone: loop {
        for item in answer {
            if nsec3_is_good(&item.rr, None)?.is_some()
                && dns_name_equal_skip(item.rr.key.name(), 1, zone)?
            {
                break 'zone &item.rr;
            }
        }
        if !dns_name_parent(&mut zone)? {
            return Ok(unknown(DnssecNsecResult::NoRr));
        }
    };

    let (enclosure, d, p, pp) = match closest_encloser(answer, key.name(), zone_rr, zone)? {
        ControlFlow::Break(result) => return Ok(unknown(result)),
        ControlFlow::Continue(found) => found,
    };
    let mut a = enclosure.flags.contains(AUTHENTICATED);
    let ttl = enclosure.rr.ttl.get();

    let Some(pp) = pp else {
        // For a DS record it has to be from the parent zone, for others from the child.
        if key.type_ == DNS_TYPE_DS {
            if d.types.is_set(DNS_TYPE_SOA.into()) {
                return Err(Errno::EBADMSG);
            }
        } else if is_delegation(&d.types) {
            return Err(Errno::EBADMSG);
        }
        return Ok((nsec_result(&d.types, key.type_), a, ttl));
    };

    // It must not be a DNAME, RFC 5155, section 8.3, and has to be from the zone itself, not from the one above.
    if d.types.is_set(DNS_TYPE_DNAME.into()) || is_delegation(&d.types) {
        return Err(Errno::EBADMSG);
    }

    let hashed_size = d.next_hashed_name.len();
    let hashed = |domain: &str| match nsec3_hashed_domain_make(&enclosure.rr, domain, zone)? {
        (name, size) if size == hashed_size => Ok(name),
        _ => Err(Errno::EBADMSG),
    };
    let wildcard_domain = hashed(&format!("*.{p}"))?;
    let next_closer_domain = hashed(pp)?;

    let (mut no_closer, mut no_wildcard, mut optout) = (false, false, false);
    let mut wildcard_types = None;
    for item in answer {
        let Some(d) = nsec3_is_good(&item.rr, Some(zone_rr))? else {
            continue;
        };
        let name = item.rr.key.name();
        let next_hashed_domain = nsec3_hashed_domain_format(&d.next_hashed_name, zone);
        let authenticated = item.flags.contains(AUTHENTICATED);

        if dns_name_between(name, &next_closer_domain, &next_hashed_domain) {
            optout |= d.flags & 1 != 0;
            a &= authenticated;
            no_closer = true;
        }
        if dns_name_equal(name, &wildcard_domain)? {
            a &= authenticated;
            wildcard_types = Some(&d.types);
        }
        if dns_name_between(name, &wildcard_domain, &next_hashed_domain) {
            // The opt-out bit makes sense only for the delegation of a wildcard, which is very unlikely, but possible by RFC 4592,
            // section 4.2.
            optout |= d.flags & 1 != 0;
            a &= authenticated;
            no_wildcard = true;
        }
    }

    if wildcard_types.is_some() && no_wildcard {
        return Err(Errno::EBADMSG);
    }
    if !no_closer {
        return Ok(unknown(DnssecNsecResult::NoRr));
    }
    let result = match wildcard_types {
        // There may be a closer match than the wildcard. And names below an insecure delegation are insecure rather than not
        // there, while the RFC wants that for DS records only. The wildcard does not matter then.
        _ if optout => DnssecNsecResult::Optout,
        Some(types) => nsec_result(types, key.type_),
        None if no_wildcard => DnssecNsecResult::Nxdomain,
        None => return Ok(unknown(DnssecNsecResult::NoRr)),
    };
    Ok((result, a, ttl))
}

/// Whether the record is the one of a wildcard that `name` matches.
fn dnssec_nsec_wildcard_equal(rr: &DnsResourceRecord, name: &str) -> Result<bool> {
    if rr.n_skip_labels_source.get() != Some(1) {
        return Ok(false);
    }
    let mut n = rr.key.name();
    let label = dns_label_unescape(&mut n, DnsLabelFlags::empty())?;
    Ok(label == b"*" && dns_name_endswith(name, n)?)
}

/// Whether the record shows that `name` is an empty non-terminal: a name without records that others are below of.
///
/// - `bar` to `waldo.foo.bar` shows that `foo.bar` is one.
/// - `waldo.foo.bar` to `yyy.zzz.xoo.bar` shows it for `xoo.bar` and `zzz.xoo.bar`.
/// - `yyy.zzz.xoo.bar` to `bar` shows nothing.
fn dnssec_nsec_in_path(rr: &DnsResourceRecord, d: &Nsec, name: &str) -> Result<bool> {
    let mut nn = &d.next_domain_name[..];
    Ok(dns_name_parent(&mut nn)?
        && dns_name_endswith(nn, name)?
        && dns_name_endswith(
            name,
            dns_name_common_suffix(rr.key.name(), &d.next_domain_name)?,
        )?)
}

fn dnssec_nsec_from_parent_zone(rr: &DnsResourceRecord, d: &Nsec, name: &str) -> Result<bool> {
    let mut name = name;
    Ok(dns_name_parent(&mut name)?
        && dns_name_equal(name, rr.key.name())?
        && (d.types.is_set(DNS_TYPE_DNAME.into()) || is_delegation(&d.types)))
}

/// Whether the record shows that there is nothing with this name.
fn dnssec_nsec_covers(rr: &DnsResourceRecord, d: &Nsec, name: &str) -> Result<bool> {
    let signer = dns_resource_record_signer(rr)?;
    Ok(dns_name_endswith(name, signer)?
        && dns_name_between(rr.key.name(), name, &d.next_domain_name))
}

/// The wildcard of the closest encloser of the name.
fn dnssec_nsec_generate_wildcard(rr: &DnsResourceRecord, d: &Nsec, name: &str) -> Result<String> {
    let common_suffix1 = dns_name_common_suffix(name, rr.key.name())?;
    let common_suffix2 = dns_name_common_suffix(name, &d.next_domain_name)?;
    let suffix = if dns_name_count_labels(common_suffix1)? > dns_name_count_labels(common_suffix2)?
    {
        common_suffix1
    } else {
        common_suffix2
    };
    dns_name_concat(Some("*"), Some(suffix), DnsLabelFlags::empty())
}

/// What the NSEC and NSEC3 records say about the key, whether that is authenticated, and its TTL. If they say nothing, it is not
/// authenticated and the TTL is `u32::MAX`.
pub fn dnssec_nsec_test(
    answer: &DnsAnswer,
    key: &DnsResourceKey,
) -> Result<(DnssecNsecResult, bool, u32)> {
    /// The first record that is authenticated, or else the last one.
    #[derive(Default)]
    struct Proof<'a>(Option<(&'a Rc<DnsResourceRecord>, &'a Nsec, bool)>);

    impl<'a> Proof<'a> {
        fn add(&mut self, item: &'a DnsAnswerItem, d: &'a Nsec) {
            if !matches!(self.0, Some((_, _, true))) {
                self.0 = Some((
                    &item.rr,
                    d,
                    item.flags.contains(DnsAnswerFlags::AUTHENTICATED),
                ));
            }
        }
    }

    let name = key.name();
    let mut have_nsec3 = false;
    let mut covering = Proof::default();

    for item in answer.iter().filter(|i| i.rr.key.class == key.class) {
        let rr = &item.rr;
        have_nsec3 |= rr.key.type_ == DNS_TYPE_NSEC3;
        let Some(d) = rr.nsec() else {
            continue;
        };
        // Not one that was made from a wildcard, and not one without a signature.
        match dns_resource_record_is_synthetic(rr) {
            Ok(true) | Err(Errno::ENODATA) => continue,
            r => r?,
        };

        let found = |result| {
            let authenticated = item.flags.contains(DnsAnswerFlags::AUTHENTICATED);
            Ok((result, authenticated, rr.ttl.get()))
        };
        if dns_name_equal(rr.key.name(), name)? || dnssec_nsec_wildcard_equal(rr, name)? {
            // For a DS record it has to be from the parent zone, for others from the child.
            let from_wrong_zone = if key.type_ == DNS_TYPE_DS {
                d.types.is_set(DNS_TYPE_SOA.into())
            } else {
                is_delegation(&d.types)
            };
            if from_wrong_zone {
                continue;
            }
            return found(nsec_result(&d.types, key.type_));
        }
        if dnssec_nsec_in_path(rr, d, name)? {
            return found(DnssecNsecResult::Nodata);
        }
        if !dnssec_nsec_from_parent_zone(rr, d, name)? && dnssec_nsec_covers(rr, d, name)? {
            covering.add(item, d);
        }
    }

    if let Some((covering_rr, d, covering_authenticated)) = covering.0 {
        // There must not be a wildcard either.
        let wc = dnssec_nsec_generate_wildcard(covering_rr, d, name)?;
        let mut wildcard = Proof::default();
        for item in answer.iter().filter(|i| i.rr.key.class == key.class) {
            if let Some(d) = item.rr.nsec()
                && dnssec_nsec_covers(&item.rr, d, &wc)?
            {
                wildcard.add(item, d);
            }
        }
        if let Some((wildcard_rr, _, wildcard_authenticated)) = wildcard.0 {
            return Ok((
                DnssecNsecResult::Nxdomain,
                covering_authenticated && wildcard_authenticated,
                covering_rr.ttl.get().min(wildcard_rr.ttl.get()),
            ));
        }
    }

    if have_nsec3 {
        return dnssec_test_nsec3(answer, key);
    }
    Ok(unknown(DnssecNsecResult::NoRr))
}

/// Whether a record of this type, NSEC or NSEC3, shows that there is no `name` in `zone`, which has to be a suffix of it, and whether
/// that is authenticated.
fn dnssec_nsec_test_enclosed(
    answer: &DnsAnswer,
    type_: u16,
    name: &str,
    zone: &str,
) -> Result<(bool, bool)> {
    for item in answer.iter().filter(|i| i.rr.key.type_ == type_) {
        let rr = &item.rr;
        if !dns_resource_record_is_signer(rr, zone)? {
            continue;
        }
        let found = if let Some(d) = rr.nsec() {
            dns_name_between(rr.key.name(), name, &d.next_domain_name)
        } else if let Some(d) = nsec3_is_good(rr, None)? {
            let (hashed_domain, size) = nsec3_hashed_domain_make(rr, name, zone)?;
            let next_hashed_domain = nsec3_hashed_domain_format(&d.next_hashed_name, zone);
            size == d.next_hashed_name.len()
                && dns_name_between(rr.key.name(), &hashed_domain, &next_hashed_domain)
        } else {
            false
        };
        if found {
            return Ok((true, item.flags.contains(DnsAnswerFlags::AUTHENTICATED)));
        }
    }
    Ok((false, false))
}

/// To show that `a.b.c.d.e.f` is rightly made from `*.d.e.f` it is enough that `c.d.e.f` does not exist. Unlike NSEC records those of
/// NSEC3 have to exist for empty non-terminals.
fn dnssec_test_positive_wildcard_nsec3(
    answer: &DnsAnswer,
    name: &str,
    source: &str,
    zone: &str,
) -> Result<(bool, bool)> {
    let mut name = name;
    let next_closer = loop {
        let next_closer = name;
        if !dns_name_parent(&mut name)? {
            return Ok((false, false));
        }
        if dns_name_equal(name, source)? {
            break next_closer;
        }
    };
    dnssec_nsec_test_enclosed(answer, DNS_TYPE_NSEC3, next_closer, zone)
}

/// To show that `a.b.c.d.e.f` is rightly made from `*.d.e.f` there must be none of `a.b.c.d.e.f`, `*.b.c.d.e.f`, `b.c.d.e.f`,
/// `*.c.d.e.f` and `c.d.e.f`. See RFC 5155, section 8.8 and RFC 4035, section 5.3.4.
fn dnssec_test_positive_wildcard_nsec(
    answer: &DnsAnswer,
    name: &str,
    source: &str,
    zone: &str,
) -> Result<(bool, bool)> {
    let mut name = name;
    let mut authenticated = true;
    let mut test = |name: &str| {
        let (found, a) = dnssec_nsec_test_enclosed(answer, DNS_TYPE_NSEC, name, zone)?;
        authenticated &= a;
        Ok::<_, Errno>(found)
    };
    loop {
        if !test(name)? || !dns_name_parent(&mut name)? {
            return Ok((false, false));
        }
        if dns_name_equal(name, source)? {
            return Ok((true, authenticated));
        }
        if !dns_name_endswith(name, source)? {
            return Err(Errno::EBADMSG);
        }
        if !test(&format!("*.{name}"))? {
            return Ok((false, false));
        }
    }
}

/// Whether the answer shows that a record of `name` is rightly made from the wildcard below `source`, since there is nothing that
/// fits better, and whether that is authenticated.
pub fn dnssec_test_positive_wildcard(
    a: &DnsAnswer,
    name: &str,
    source: &str,
    zone: &str,
) -> Result<(bool, bool)> {
    if dns_answer_contains_zone_nsec3(a, zone)? {
        dnssec_test_positive_wildcard_nsec3(a, name, source, zone)
    } else {
        dnssec_test_positive_wildcard_nsec(a, name, source, zone)
    }
}

#[cfg(test)]
#[path = "tests/dns_dnssec.rs"]
pub mod tests;
