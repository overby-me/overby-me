//! Attestations by a TPM, and their JSON.
//!
//! The JSON follows the data types of the TCG's specification "TSS 2.0 JSON Data Types and Policy Language" as
//! tss2-fapi reads it, for keys with the schemes RSASSA, RSAPSS and ECDSA only. tss2-fapi writes 64-bit integers as
//! arrays and attributes as objects, but reads plain integers for both. Its booleans are the strings YES and NO.

use sd_basic::hexdecoct::base64mem_full;
use sd_basic::{Errno, Result, log_debug, log_debug_errno_field};
use sd_shared::crypto_util::openssl_pubkey_to_pem;
use sd_varlink::json::{self, Builder, Value};

use super::policy::tpm2_is_audit_session;
use super::*;
use crate::log_debug_synthetic;
use crate::tss::esys::Tr;
use crate::tss::mu::{Reader, Unmarshal};
use crate::tss::*;

fn tpm2_unmarshal_attestation(data: &[u8]) -> Result<TpmsAttest> {
    let mut r = Reader::new(data);
    let attest = TpmsAttest::unmarshal(&mut r).map_err(|rc| {
        log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to unmarshal attestation structure: {rc}"
        )
    })?;
    if !r.is_empty() {
        return Err(sd_shared::log_error_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Garbage at end of attestation structure data."
        ));
    }
    Ok(attest)
}

fn unknown_signature_algorithm(alg: TPM2_ALG_ID) -> Errno {
    log_debug_synthetic!(Errno::EINVAL, "Unknown signature algorithm id 0x{alg:x}")
}

fn der(tag: u8, contents: &[u8], out: &mut Vec<u8>) {
    out.push(tag);
    match contents.len() {
        n if n < 0x80 => out.push(n as u8),
        n => {
            let len: Vec<u8> = n
                .to_be_bytes()
                .into_iter()
                .skip_while(|b| *b == 0)
                .collect();
            out.push(0x80 | len.len() as u8);
            out.extend(len);
        }
    }
    out.extend_from_slice(contents);
}

/// An unsigned integer as the shortest INTEGER, whose first bit is its sign.
fn der_integer(value: &[u8], out: &mut Vec<u8>) {
    let start = value.iter().position(|b| *b != 0).unwrap_or(value.len());
    let mut v = value[start..].to_vec();
    if v.first().is_none_or(|b| b & 0x80 != 0) {
        v.insert(0, 0);
    }
    der(0x02, &v, out);
}

/// `None` for the signature of the null algorithm. Only RSASSA, RSAPSS and ECDSA are supported.
pub fn tpm2_tpmt_signature_to_pem(signature: &TpmtSignature) -> Result<Option<String>> {
    let (label, sig) = match signature {
        TpmtSignature::Rsa { sig, .. } => ("RSA SIGNATURE", sig.clone()),
        TpmtSignature::Ecc {
            sig_alg: TPM2_ALG_ECDSA,
            signature_r,
            signature_s,
            ..
        } => {
            let (mut integers, mut sig) = (Vec::new(), Vec::new());
            der_integer(signature_r, &mut integers);
            der_integer(signature_s, &mut integers);
            der(0x30, &integers, &mut sig);
            ("ECDSA SIGNATURE", sig)
        }
        TpmtSignature::Null => return Ok(None),
        _ => return Err(unknown_signature_algorithm(signature.sig_alg())),
    };
    let base64 = base64mem_full(&sig, Some(64));
    Ok(Some(format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        base64.trim_end()
    )))
}

/// As SubjectPublicKeyInfo.
pub fn tpm2_tpmt_public_to_pem(public: &TpmtPublic) -> Result<String> {
    openssl_pubkey_to_pem(&tpm2_tpm2b_public_to_openssl_pkey(public)?)
}

/// `tpm2_hash_alg_to_string()` in the spelling of the TSS.
fn hash_alg_to_string_tss2(alg: TPM2_ALG_ID) -> Option<&'static str> {
    match alg {
        TPM2_ALG_SHA1 => Some("SHA1"),
        TPM2_ALG_SHA256 => Some("SHA256"),
        TPM2_ALG_SHA384 => Some("SHA384"),
        TPM2_ALG_SHA512 => Some("SHA512"),
        _ => {
            log_debug!("Unknown hash algorithm id 0x{alg:x}");
            None
        }
    }
}

fn sig_alg_to_string(alg: TPM2_ALG_ID) -> Option<&'static str> {
    match alg {
        TPM2_ALG_RSASSA => Some("RSASSA"),
        TPM2_ALG_RSAPSS => Some("RSAPSS"),
        TPM2_ALG_ECDSA => Some("ECDSA"),
        TPM2_ALG_NULL => Some("NULL"),
        _ => {
            log_debug!("Unknown signature algorithm id 0x{alg:x}");
            None
        }
    }
}

fn yes_no(b: u8) -> &'static str {
    if b == 1 { "YES" } else { "NO" }
}

pub fn tpm2_tpmt_signature_to_json(signature: &TpmtSignature) -> Result<Value> {
    let inner = match signature {
        TpmtSignature::Rsa { hash, sig, .. } => Some(
            Builder::new()
                .string("hash", hash_alg_to_string_tss2(*hash))
                .hex("sig", sig),
        ),
        TpmtSignature::Ecc {
            sig_alg: TPM2_ALG_ECDSA,
            hash,
            signature_r,
            signature_s,
        } => Some(
            Builder::new()
                .string("hash", hash_alg_to_string_tss2(*hash))
                .hex("signatureR", signature_r)
                .hex("signatureS", signature_s),
        ),
        TpmtSignature::Null => None,
        _ => return Err(unknown_signature_algorithm(signature.sig_alg())),
    };
    Ok(Builder::new()
        .string("sigAlg", sig_alg_to_string(signature.sig_alg()))
        .non_null("signature", inner.map(Builder::build))
        .build())
}

fn clock_info_to_json(clock_info: &TpmsClockInfo) -> Value {
    Builder::new()
        .unsigned("clock", clock_info.clock)
        .unsigned("resetCount", clock_info.reset_count)
        .unsigned("restartCount", clock_info.restart_count)
        .string("safe", yes_no(clock_info.safe))
        .build()
}

/// Without sizeOfSelect, as the specification wants it. An empty list is null.
fn pcr_selection_to_json(pcrs: &TpmlPcrSelection) -> Value {
    fn non_empty(v: Vec<Value>) -> Value {
        if v.is_empty() { Value::NULL } else { v.into() }
    }
    let one = |s: &TpmsPcrSelection| {
        let pcr_select = pcrs_in_mask(tpm2_tpms_pcr_selection_to_mask(s))
            .map(Value::from)
            .collect();
        Builder::new()
            .string("hash", hash_alg_to_string_tss2(s.hash))
            .pair("pcrSelect", non_empty(pcr_select))
            .build()
    };
    non_empty(pcrs.iter().map(one).collect())
}

fn attest_to_json(attest: &TpmsAttest) -> Result<Value> {
    if attest.magic != TPM2_GENERATED_VALUE {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Invalid magic value {}",
            attest.magic
        ));
    }
    let (name, attested) = match &attest.attested {
        TpmuAttest::Nv {
            index_name,
            offset,
            nv_contents,
        } => (
            "ATTEST_NV",
            Builder::new()
                .hex("indexName", index_name)
                .unsigned("offset", *offset)
                .hex("nvContents", nv_contents),
        ),
        TpmuAttest::SessionAudit {
            exclusive_session,
            session_digest,
        } => (
            "ATTEST_SESSION_AUDIT",
            Builder::new()
                .string("exclusiveSession", yes_no(*exclusive_session))
                .hex("sessionDigest", session_digest),
        ),
        TpmuAttest::Quote {
            pcr_select,
            pcr_digest,
        } => (
            "ATTEST_QUOTE",
            Builder::new()
                .pair("pcrSelect", pcr_selection_to_json(pcr_select))
                .hex("pcrDigest", pcr_digest),
        ),
        _ => {
            return Err(log_debug_synthetic!(
                Errno::EINVAL,
                "Unknown attestation type id 0x{:x}",
                attest.attested.tag()
            ));
        }
    };
    Ok(Builder::new()
        .string("magic", "VALUE")
        .string("type", name)
        .hex("qualifiedSigner", &attest.qualified_signer)
        .hex("extraData", &attest.extra_data)
        .pair("clockInfo", clock_info_to_json(&attest.clock_info))
        .unsigned("firmwareVersion", attest.firmware_version)
        .pair("attested", attested)
        .build())
}

/// The details of a scheme, `None` for the null scheme.
fn scheme_details_to_json(scheme: &TpmtScheme, what: &str) -> Result<Option<Value>> {
    match scheme.scheme {
        TPM2_ALG_RSASSA | TPM2_ALG_RSAPSS | TPM2_ALG_ECDSA => Ok(Some(
            Builder::new()
                .string("hashAlg", hash_alg_to_string_tss2(scheme.hash_alg))
                .build(),
        )),
        TPM2_ALG_NULL => Ok(None),
        alg => Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Unknown {what} id 0x{alg:x}"
        )),
    }
}

/// The QuoteInfo of the TCG's FAPI, for quotes and for attestations of NV indexes and session audits alike.
pub fn tpm2_attest_info_to_json(scheme: &TpmtScheme, attest: &TpmsAttest) -> Result<Value> {
    let details = scheme_details_to_json(scheme, "signature algorithm")?;
    let sig_scheme = Builder::new()
        .string("scheme", sig_alg_to_string(scheme.scheme))
        .non_null("details", details);
    Ok(Builder::new()
        .pair("sig_scheme", sig_scheme)
        .pair("attest", attest_to_json(attest)?)
        .build())
}

fn public_alg_to_string(alg: TPM2_ALG_ID) -> Option<&'static str> {
    match alg {
        TPM2_ALG_RSA => Some("RSA"),
        TPM2_ALG_ECC => Some("ECC"),
        _ => None,
    }
}

fn ecc_curve_to_string(curve: TPM2_ECC_CURVE) -> Option<&'static str> {
    match curve {
        TPM2_ECC_NIST_P192 => Some("NIST_P192"),
        TPM2_ECC_NIST_P224 => Some("NIST_P224"),
        TPM2_ECC_NIST_P256 => Some("NIST_P256"),
        TPM2_ECC_NIST_P384 => Some("NIST_P384"),
        TPM2_ECC_NIST_P521 => Some("NIST_P521"),
        TPM2_ECC_BN_P256 => Some("BN_P256"),
        TPM2_ECC_BN_P638 => Some("BN_P638"),
        TPM2_ECC_SM2_P256 => Some("SM2_P256"),
        _ => {
            log_debug!("Unknown ECC curve ID 0x{curve:x}");
            None
        }
    }
}

/// For restricted signing keys, which have neither a symmetric algorithm nor a key derivation function.
pub fn tpm2_tpmt_public_to_json(public: &TpmtPublic) -> Result<Value> {
    let unsupported = || {
        log_debug_synthetic!(
            Errno::EINVAL,
            "Unsupported object type 0x{:x}",
            public.type_()
        )
    };
    let (TpmuPublicParms::Rsa {
        symmetric, scheme, ..
    }
    | TpmuPublicParms::Ecc {
        symmetric, scheme, ..
    }) = &public.parameters
    else {
        return Err(unsupported());
    };
    if symmetric.algorithm != TPM2_ALG_NULL {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Unsupported object symmetric algorithm 0x{:x}",
            symmetric.algorithm
        ));
    }
    let details = scheme_details_to_json(scheme, "asymmetric scheme")?;
    let parameters = Builder::new()
        .pair("symmetric", Builder::new().string("algorithm", "NULL"))
        .pair(
            "scheme",
            Builder::new()
                .string("scheme", sig_alg_to_string(scheme.scheme))
                .pair("details", details),
        );
    let parameters = match &public.parameters {
        TpmuPublicParms::Rsa {
            key_bits, exponent, ..
        } => parameters
            .unsigned("keyBits", *key_bits)
            .unsigned("exponent", *exponent),
        TpmuPublicParms::Ecc { curve_id, kdf, .. } => {
            if kdf.scheme != TPM2_ALG_NULL {
                return Err(log_debug_synthetic!(
                    Errno::EINVAL,
                    "Unsupported ECC object KDF algorithm 0x{:x}",
                    kdf.scheme
                ));
            }
            parameters
                .string("curveID", ecc_curve_to_string(*curve_id))
                .pair("kdf", Builder::new().string("scheme", "NULL"))
        }
        _ => return Err(unsupported()),
    };
    let unique = match &public.unique {
        TpmuPublicId::Rsa(n) => json::hex(n),
        TpmuPublicId::Ecc(p) => Builder::new().hex("x", &p.x).hex("y", &p.y).build(),
        _ => return Err(Errno::EINVAL),
    };
    Ok(Builder::new()
        .string("type", public_alg_to_string(public.type_()))
        .string("nameAlg", hash_alg_to_string_tss2(public.name_alg))
        .unsigned("objectAttributes", public.object_attributes)
        .hex("authPolicy", &public.auth_policy)
        .pair("parameters", parameters)
        .pair("unique", unique)
        .build())
}

pub fn tpm2_tpms_nv_public_to_json(nv_public: &TpmsNvPublic) -> Result<Value> {
    Ok(Builder::new()
        .unsigned("nvIndex", nv_public.nv_index)
        .string("nameAlg", hash_alg_to_string_tss2(nv_public.name_alg))
        .unsigned("attributes", nv_public.attributes)
        .hex("authPolicy", &nv_public.auth_policy)
        .unsigned("dataSize", nv_public.data_size)
        .build())
}

/// The key to sign with, or the null hierarchy, with which nothing gets signed.
fn sign_handle(sign_key: Option<&Tpm2Handle>) -> Tr {
    sign_key.map_or_else(|| Tr::permanent(TPM2_RH_NULL), |k| k.tr().clone())
}

fn check_audit_session(c: &Tpm2Context, audit_session: Option<&Tpm2Handle>) -> Result<()> {
    if audit_session.is_some_and(|s| !tpm2_is_audit_session(c, s)) {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Supplied session handle is not an audit session."
        ));
    }
    Ok(())
}

/// `EBUSY`: the audit session is exclusive, but there were other commands.
fn attestation_failed(rc: Tss2Rc, what: &str) -> Errno {
    match rc.0 {
        TPM2_RC_EXCLUSIVE => {
            log_debug_synthetic!(
                Errno::EBUSY,
                "Failed to obtain {what}: audit session required exclusivity"
            )
        }
        _ => log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to obtain {what}: {rc}"),
    }
}

/// `sign_session` authorizes the use of the key.
pub fn tpm2_quote(
    c: &Tpm2Context,
    sign_session: Option<&Tpm2Handle>,
    audit_session: Option<&Tpm2Handle>,
    sign_key: Option<&Tpm2Handle>,
    qualifying_data: Option<&[u8]>,
    pcr_select: &TpmlPcrSelection,
) -> Result<(TpmsAttest, TpmtSignature)> {
    tpm2_log_debug_tpml_pcr_selection(pcr_select, "Fetching TPM PCR quote for selection");
    check_audit_session(c, audit_session)?;
    let password = Tr::password();
    let sessions = [
        Some(session_or_password(sign_session, &password)),
        audit_session.map(Tpm2Handle::tr),
        None,
    ];
    let (quoted, signature) = c
        .esys()
        .quote(
            &sign_handle(sign_key),
            sessions,
            qualifying_data.unwrap_or_default(),
            &TpmtScheme::NULL,
            pcr_select,
        )
        .map_err(|rc| attestation_failed(rc, "TPM quote"))?;
    Ok((tpm2_unmarshal_attestation(&quoted)?, signature))
}

/// Attests the contents of an NV index. `auth_session` authorizes reading it.
#[expect(
    clippy::too_many_arguments,
    reason = "the same parameters as upstream's function"
)]
pub fn tpm2_nv_certify(
    c: &Tpm2Context,
    sign_session: Option<&Tpm2Handle>,
    auth_session: Option<&Tpm2Handle>,
    audit_session: Option<&Tpm2Handle>,
    sign_key: Option<&Tpm2Handle>,
    nv_public: &TpmsNvPublic,
    nv_handle: &Tpm2Handle,
    qualifying_data: Option<&[u8]>,
) -> Result<(TpmsAttest, TpmtSignature)> {
    log_debug!(
        "Fetching TPM attestation for NV index 0x{:x}.",
        nv_public.nv_index
    );
    check_audit_session(c, audit_session)?;
    let nv_index = tpm2_index_from_handle(c, nv_handle).inspect_err(|e| {
        log_debug_errno_field!(e, "Failed to get index from TPM handle");
    })?;
    if nv_index != nv_public.nv_index {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Inconsistent TPMS_NV_PUBLIC and Tpm2Handle arguments supplied"
        ));
    }
    let password = Tr::password();
    let sessions = [
        Some(session_or_password(sign_session, &password)),
        Some(session_or_password(auth_session, &password)),
        audit_session.map(Tpm2Handle::tr),
    ];
    let (certify_info, signature) = c
        .esys()
        .nv_certify(
            &sign_handle(sign_key),
            nv_handle.tr(),
            nv_handle.tr(),
            sessions,
            qualifying_data.unwrap_or_default(),
            &TpmtScheme::NULL,
            nv_public.data_size,
            0,
        )
        .map_err(|rc| attestation_failed(rc, "TPM attestation for NV index"))?;
    Ok((tpm2_unmarshal_attestation(&certify_info)?, signature))
}

/// Attests all commands of an audit session. `eh_session` authorizes the use of the endorsement hierarchy.
pub fn tpm2_get_session_audit_digest(
    c: &Tpm2Context,
    eh_session: Option<&Tpm2Handle>,
    sign_session: Option<&Tpm2Handle>,
    audit_session: &Tpm2Handle,
    sign_key: Option<&Tpm2Handle>,
    qualifying_data: Option<&[u8]>,
) -> Result<(TpmsAttest, TpmtSignature)> {
    log_debug!("Fetching TPM attestation for audit session.");
    let password = Tr::password();
    let sessions = [
        Some(session_or_password(eh_session, &password)),
        Some(session_or_password(sign_session, &password)),
        None,
    ];
    let (audit_info, signature) = c
        .esys()
        .get_session_audit_digest(
            &Tr::permanent(TPM2_RH_ENDORSEMENT),
            &sign_handle(sign_key),
            audit_session.tr(),
            sessions,
            qualifying_data.unwrap_or_default(),
            &TpmtScheme::NULL,
        )
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to obtain TPM attestation for audit session: {rc}"
            )
        })?;
    Ok((tpm2_unmarshal_attestation(&audit_info)?, signature))
}

#[cfg(test)]
#[path = "../tests/attest.rs"]
mod tests;
