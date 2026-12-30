//! Sessions, and the policies that bind an object to them.

use sd_basic::hexdecoct::hexmem;
use sd_basic::log::{LOG_DEBUG, log_get_max_level};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full_errno_field, log_warning};
use sd_varlink::json::Value;
use sd_varlink::json::{DispatchFlags, dispatch_unbase64, dispatch_unhex};

use super::*;
use crate::log_debug_synthetic;
use crate::tss::esys::Tr;
use crate::tss::hash::{hash, hmac};
use crate::tss::mu::Marshal;
use crate::tss::*;

pub fn tpm2_auth_value_from_pin(hash: TPM2_ALG_ID, pin: &str) -> Result<Tpm2bAuth> {
    let mut auth = Tpm2bAuth::new();
    tpm2_digest_buffer(hash, &mut auth, pin.as_bytes(), false)?;
    let len = auth.iter().rposition(|b| *b != 0).map_or(0, |n| n + 1);
    if len < auth.len() {
        log_debug!(
            "authValue ends in 0, trimming as required by the TPM2 specification Part 1 section 'HMAC Computation' authValue Note 2."
        );
        auth.truncate(len);
    }
    Ok(auth)
}

pub fn tpm2_set_auth_binary(_c: &Tpm2Context, handle: &Tpm2Handle, auth: &[u8]) -> Result<()> {
    handle.tr().set_auth(auth);
    Ok(())
}

pub fn tpm2_set_auth(c: &Tpm2Context, handle: &Tpm2Handle, pin: Option<&str>) -> Result<()> {
    let Some(pin) = pin else { return Ok(()) };
    let auth = Erased::from(tpm2_auth_value_from_pin(TPM2_ALG_SHA256, pin)?);
    tpm2_set_auth_binary(c, handle, &auth)
}

pub fn tpm2_is_encryption_session(_c: &Tpm2Context, session: &Tpm2Handle) -> bool {
    const BOTH: TPMA_SESSION = TPMA_SESSION_DECRYPT | TPMA_SESSION_ENCRYPT;
    session
        .tr()
        .session_attributes()
        .is_some_and(|flags| flags & BOTH == BOTH)
}

pub(super) fn tpm2_is_audit_session(_c: &Tpm2Context, session: &Tpm2Handle) -> bool {
    session
        .tr()
        .session_attributes()
        .is_some_and(|flags| flags & TPMA_SESSION_AUDIT != 0)
}

fn start_hmac_session(
    c: &Tpm2Context,
    tpm_key: Option<&Tpm2Handle>,
    bind: Option<&Tpm2Handle>,
    symmetric: TpmtSymDef,
    attributes: TPMA_SESSION,
) -> Result<Tpm2Handle> {
    let (tpm_key, bind) = (tpm_key.map(Tpm2Handle::tr), bind.map(Tpm2Handle::tr));
    let session = c
        .esys()
        .start_auth_session(
            tpm_key,
            bind,
            [None; 3],
            TPM2_SE_HMAC,
            symmetric,
            TPM2_ALG_SHA256,
        )
        .map(|tr| Tpm2Handle::new(c, tr, true))
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to open session in TPM: {rc}"
            )
        })?;
    session
        .tr()
        .set_session_attributes(attributes, 0xff)
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to configure TPM session: {rc}"
            )
        })?;
    Ok(session)
}

/// A salted session: the salt is encrypted with `primary`, so that only the TPM can derive the session key. It
/// protects the parameters of the commands it is used for with AES in CFB mode.
pub fn tpm2_make_encryption_session(
    c: &Tpm2Context,
    primary: Option<&Tpm2Handle>,
    bind_key: Option<&Tpm2Handle>,
) -> Result<Tpm2Handle> {
    log_debug!("Starting HMAC encryption session.");
    let attributes = TPMA_SESSION_DECRYPT | TPMA_SESSION_ENCRYPT | TPMA_SESSION_CONTINUESESSION;
    start_hmac_session(c, primary, bind_key, TpmtSymDef::AES_128_CFB, attributes)
}

pub fn tpm2_make_exclusive_audit_session(c: &Tpm2Context) -> Result<Tpm2Handle> {
    log_debug!("Starting HMAC exclusive audit session.");
    let attributes =
        TPMA_SESSION_AUDIT | TPMA_SESSION_AUDITEXCLUSIVE | TPMA_SESSION_CONTINUESESSION;
    start_hmac_session(c, None, None, TpmtSymDef::NULL, attributes)
}

pub fn tpm2_make_policy_session(
    c: &Tpm2Context,
    primary: Option<&Tpm2Handle>,
    encryption_session: Option<&Tpm2Handle>,
) -> Result<Tpm2Handle> {
    if encryption_session.is_some_and(|s| !tpm2_is_encryption_session(c, s)) {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Invalid encryption session"
        ));
    }

    log_debug!("Starting policy session.");
    c.esys()
        .start_auth_session(
            primary.map(Tpm2Handle::tr),
            None,
            [encryption_session.map(Tpm2Handle::tr), None, None],
            TPM2_SE_POLICY,
            TpmtSymDef::AES_128_CFB,
            TPM2_ALG_SHA256,
        )
        .map(|tr| Tpm2Handle::new(c, tr, true))
        .map_err(|rc| {
            if rc.0 & !TPM2_RC_N_MASK == TPM2_RC_AUTH_FAIL {
                return log_debug_synthetic!(Errno::EILSEQ, "Authorization failure from TPM: {rc}");
            }
            if rc.0 == TPM2_RC_LOCKOUT {
                return log_debug_synthetic!(
                    Errno::ENOLCK,
                    "TPM2 device is in dictionary attack lockout mode."
                );
            }
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to open session in TPM: {rc}"
            )
        })
}

fn decode(
    v: &Value,
    f: fn(&str, &Value, DispatchFlags, &mut Vec<u8>) -> Result,
) -> Result<Vec<u8>> {
    if !v.is_string() {
        return Err(Errno::EINVAL);
    }
    let mut data = Vec::new();
    f("", v, DispatchFlags::DEBUG, &mut data)?;
    Ok(data)
}

/// Looks for the signature of `policy` (of any if there is none) by the key with the fingerprint `fp`, in Base64.
pub(super) fn find_signature<'a>(
    v: &'a Value,
    pcr_selection: &TpmlPcrSelection,
    fp: &[u8],
    policy_ref: Option<&str>,
    policy: Option<&[u8]>,
) -> Result<&'a Value> {
    let Some(v) = v.as_object() else {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Signature is not a JSON object."
        ));
    };

    let pcr_bank = pcr_selection.first().ok_or(Errno::EINVAL)?.hash;
    let pcr_mask = tpm2_tpml_pcr_selection_to_mask(pcr_selection, pcr_bank);
    let Some(k) = tpm2_hash_alg_to_string(pcr_bank) else {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Don't know PCR bank {pcr_bank}"
        ));
    };

    let Some(b) = v.get(k) else {
        return Err(log_debug_synthetic!(
            Errno::ENOSTR,
            "Signature lacks data for PCR bank '{k}'."
        ));
    };
    let Some(b) = b.as_array() else {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Bank data is not a JSON array."
        ));
    };

    for i in b {
        let Some(i) = i.as_object() else {
            return Err(log_debug_synthetic!(
                Errno::EINVAL,
                "Bank data element is not a JSON object"
            ));
        };

        let Some(maskj) = i.get("pcrs") else { continue };
        let parsed_mask = tpm2_parse_pcr_json_array(maskj)
            .map_err(|e| log_full_errno_field!(LOG_DEBUG, e, "Failed to parse JSON PCR mask"))?;
        if parsed_mask != pcr_mask {
            continue;
        }

        let Some(fpj) = i.get("pkfp") else { continue };
        let fpj_data = decode(fpj, dispatch_unhex)
            .map_err(|e| log_debug_errno!(e, "Failed to decode fingerprint in JSON data"))?;
        if fp != fpj_data {
            continue;
        }

        let refj = i
            .get("ref")
            .map(|r| {
                r.as_str().ok_or_else(|| {
                    log_debug_synthetic!(Errno::EINVAL, "Policy reference is not a string.")
                })
            })
            .transpose()?;
        if policy_ref != refj {
            continue;
        }

        let Some(polj) = i.get("pol") else { continue };
        if let Some(policy) = policy {
            let polj_data = decode(polj, dispatch_unhex)
                .map_err(|e| log_debug_errno!(e, "Failed to decode policy hash JSON data"))?;
            if policy != polj_data {
                continue;
            }
        }

        let Some(sigj) = i.get("sig") else { continue };
        return Ok(sigj);
    }

    Err(log_debug_synthetic!(
        Errno::ENOSTR,
        "Couldn't find signature for this PCR bank, PCR index and public key."
    ))
}

fn calculate_name(name_alg: TPM2_ALG_ID, public: &impl Marshal, what: &str) -> Result<Tpm2bName> {
    if name_alg != TPM2_ALG_SHA256 {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Unsupported nameAlg: 0x{name_alg:x}"
        ));
    }
    let name = crate::tss::esys::calculate_name(name_alg, public).ok_or(Errno::EOPNOTSUPP)?;
    tpm2_log_debug_name(&name, what);
    Ok(name)
}

/// The name depends on all fields of the public area, not only on the key: changing any of them changes the name.
pub fn tpm2_calculate_pubkey_name(public: &TpmtPublic) -> Result<Tpm2bName> {
    calculate_name(public.name_alg, public, "Calculated public key name")
}

pub fn tpm2_calculate_nv_index_name(public: &TpmsNvPublic) -> Result<Tpm2bName> {
    calculate_name(public.name_alg, public, "Calculated NV index name")
}

/// Extends `digest` as a policy command with these parameters extends the one of a session.
#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
fn extend_policy(
    digest: &mut Tpm2bDigest,
    command: TPM2_CC,
    data: &[&[u8]],
    name: &str,
) -> Result<()> {
    assert_eq!(
        digest.len(),
        TPM2_SHA256_DIGEST_SIZE,
        "policies of ours are SHA256"
    );
    let command = command.to_be_bytes();
    let mut all: Vec<&[u8]> = vec![&command];
    all.extend(data);
    tpm2_digest_many(TPM2_ALG_SHA256, digest, &all, true)?;
    if !name.is_empty() {
        tpm2_log_debug_digest(digest, &format!("{name} calculated digest"));
    }
    Ok(())
}

pub fn tpm2_calculate_policy_auth_value(digest: &mut Tpm2bDigest) -> Result<()> {
    extend_policy(digest, TPM2_CC_PolicyAuthValue, &[], "PolicyAuthValue")
}

pub fn tpm2_policy_auth_value(c: &Tpm2Context, session: &Tpm2Handle) -> Result<Tpm2bDigest> {
    log_debug!("Submitting AuthValue policy.");
    c.esys()
        .policy_auth_value(session.tr(), [None; 3])
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to add authValue policy to TPM: {rc}"
            )
        })?;
    tpm2_get_policy_digest(c, session)
}

pub fn tpm2_calculate_policy_nv_written(written_set: bool, digest: &mut Tpm2bDigest) -> Result<()> {
    extend_policy(
        digest,
        TPM2_CC_PolicyNvWritten,
        &[&[u8::from(written_set)]],
        "PolicyNvWritten",
    )
}

pub fn tpm2_policy_nv_written(
    c: &Tpm2Context,
    session: &Tpm2Handle,
    written_set: bool,
) -> Result<Tpm2bDigest> {
    log_debug!("Submitting NvWritten policy.");
    c.esys()
        .policy_nv_written(session.tr(), [None; 3], written_set)
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to add NvWritten policy to TPM: {rc}"
            )
        })?;
    tpm2_get_policy_digest(c, session)
}

/// We make no use of the policyRef, but it is hashed all the same.
pub fn tpm2_calculate_policy_signed(digest: &mut Tpm2bDigest, name: &[u8]) -> Result<()> {
    extend_policy(digest, TPM2_CC_PolicySigned, &[name], "")?;
    tpm2_digest_rehash(TPM2_ALG_SHA256, digest)?;
    tpm2_log_debug_digest(digest, "PolicySigned calculated digest");
    Ok(())
}

/// PolicySigned with an HMAC key, which the TPM knows as `hmac_key_handle`.
pub fn tpm2_policy_signed_hmac_sha256(
    c: &Tpm2Context,
    session: &Tpm2Handle,
    hmac_key_handle: &Tpm2Handle,
    hmac_key: &[u8],
) -> Result<Tpm2bDigest> {
    log_debug!("Submitting PolicySigned policy for HMAC-SHA256.");
    let Some(nonce) = session.tr().session_nonce_tpm() else {
        let rc = Tss2Rc::ESYS_BAD_TR;
        return Err(log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to determine NoneTPM of auth session: {rc}"
        ));
    };

    // What to sign (TPM 2.0 part 3, 23.3.1): the nonce, the expiration, and cpHashA and policyRef, which are empty.
    let expiration = 0i32;
    let digest_to_sign = hash(TPM2_ALG_SHA256, &[&nonce, &expiration.to_be_bytes()]);
    let hmac_signature = digest_to_sign.and_then(|d| hmac(TPM2_ALG_SHA256, hmac_key, &[&d]));
    let digest = hmac_signature.ok_or(Errno::ENOTRECOVERABLE)?;
    let sig = TpmtSignature::Hmac(TpmtHa {
        hash_alg: TPM2_ALG_SHA256,
        digest,
    });

    c.esys()
        .policy_signed(
            hmac_key_handle.tr(),
            session.tr(),
            [None; 3],
            &nonce,
            &[],
            &[],
            expiration,
            &sig,
        )
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to add PolicySigned policy to TPM: {rc}"
            )
        })?;
    tpm2_get_policy_digest(c, session)
}

pub fn tpm2_policy_secret(
    c: &Tpm2Context,
    auth_session: Option<&Tpm2Handle>,
    session: &Tpm2Handle,
    handle: &Tpm2Handle,
    policy_ref: Option<&[u8]>,
) -> Result<Tpm2bDigest> {
    log_debug!("Submitting PolicySecret policy.");
    let password = Tr::password();
    let sessions = [
        Some(session_or_password(auth_session, &password)),
        None,
        None,
    ];
    c.esys()
        .policy_secret(
            handle.tr(),
            session.tr(),
            sessions,
            &[],
            &[],
            policy_ref.unwrap_or_default(),
            0,
        )
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to add PolicySecret policy to TPM: {rc}"
            )
        })?;
    tpm2_get_policy_digest(c, session)
}

pub fn tpm2_calculate_policy_authorize_nv(
    public: &TpmsNvPublic,
    digest: &mut Tpm2bDigest,
) -> Result<()> {
    // By the time the policy is used the index has been written, which is part of its name.
    let written = TpmsNvPublic {
        attributes: public.attributes | TPMA_NV_WRITTEN,
        ..public.clone()
    };
    let name = tpm2_calculate_nv_index_name(&written)?;
    extend_policy(
        digest,
        TPM2_CC_PolicyAuthorizeNV,
        &[&name],
        "PolicyAuthorizeNV",
    )
}

pub fn tpm2_policy_authorize_nv(
    c: &Tpm2Context,
    session: &Tpm2Handle,
    nv_handle: &Tpm2Handle,
) -> Result<Tpm2bDigest> {
    log_debug!("Submitting AuthorizeNV policy.");
    let (owner, password) = (Tr::permanent(TPM2_RH_OWNER), Tr::password());
    c.esys()
        .policy_authorize_nv(&owner, nv_handle.tr(), session.tr(), [Some(&password), None, None])
        .map_err(|rc| {
            let format = rc.0 & !(TPM2_RC_N_MASK | TPM2_RC_P);
            if format == TPM2_RC_VALUE {
                return log_debug_synthetic!(
                    Errno::EREMCHG,
                    "Submitted policy does not match policy stored in PolicyAuthorizeNV."
                );
            }
            if format == TPM2_RC_HANDLE || rc.0 == TPM2_RC_NV_UNINITIALIZED {
                return log_debug_synthetic!(
                    Errno::EADDRNOTAVAIL,
                    "NV index referenced by token is missing, unwritten, or unusable, it could be for another system."
                );
            }
            log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to add AuthorizeNV policy to TPM: {rc}")
        })?;
    tpm2_get_policy_digest(c, session)
}

fn log_debug_branches(branches: &[Tpm2bDigest], what: &str) {
    if log_get_max_level() < LOG_DEBUG {
        return;
    }
    for (i, b) in branches.iter().enumerate() {
        log_debug!("{what} Branch #{i}: {}", hexmem(b));
    }
}

pub fn tpm2_policy_or(
    c: &Tpm2Context,
    session: &Tpm2Handle,
    branches: &[Tpm2bDigest],
) -> Result<Tpm2bDigest> {
    if branches.len() > TPML_DIGEST_MAX {
        return Err(Errno::EOPNOTSUPP);
    }
    log_debug!("Submitting OR policy.");
    log_debug_branches(branches, "Submitting OR");
    c.esys()
        .policy_or(session.tr(), [None; 3], branches)
        .map_err(|rc| {
            if rc.0 & !(TPM2_RC_N_MASK | TPM2_RC_P) == TPM2_RC_VALUE {
                return log_debug_synthetic!(
                    Errno::ENOANO,
                    "None of the PolicyOR branches matched the current policy state."
                );
            }
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to add OR policy to TPM: {rc}"
            )
        })?;
    tpm2_get_policy_digest(c, session)
}

pub fn tpm2_calculate_policy_or(branches: &[Tpm2bDigest], digest: &mut Tpm2bDigest) -> Result<()> {
    if branches.is_empty() {
        return Err(Errno::EINVAL);
    }
    if branches.len() == 1 {
        log_warning!("PolicyOR with a single branch submitted, this is weird.");
    }
    if branches.len() > TPML_DIGEST_MAX {
        return Err(Errno::E2BIG);
    }
    log_debug_branches(branches, "OR");

    // PolicyOR replaces what was there before.
    digest.fill(0);
    let data: Vec<&[u8]> = branches.iter().map(Vec::as_slice).collect();
    extend_policy(digest, TPM2_CC_PolicyOR, &data, "PolicyOR")
}

pub fn tpm2_calculate_policy_pcr(values: &[Tpm2PCRValue], digest: &mut Tpm2bDigest) -> Result<()> {
    let (pcr_selection, values) = tpm2_tpml_pcr_selection_from_pcr_values(values)
        .map_err(|e| log_debug_errno!(e, "Could not convert PCR values to TPML_PCR_SELECTION"))?;
    let mut hash = Tpm2bDigest::new();
    tpm2_digest_many_digests(TPM2_ALG_SHA256, &mut hash, &values, false)?;
    extend_policy(
        digest,
        TPM2_CC_PolicyPCR,
        &[&pcr_selection.to_bytes(), &hash],
        "PolicyPCR",
    )
}

pub fn tpm2_policy_pcr(
    c: &Tpm2Context,
    session: &Tpm2Handle,
    selection: &TpmlPcrSelection,
) -> Result<Tpm2bDigest> {
    log_debug!("Submitting PCR hash policy.");
    c.esys()
        .policy_pcr(session.tr(), [None; 3], &[], selection)
        .map_err(|rc| {
            let e = if rc.0 == TPM2_RC_PCR_CHANGED {
                Errno::EUCLEAN
            } else {
                Errno::ENOTRECOVERABLE
            };
            log_debug_synthetic!(e, "Failed to add PCR policy to TPM: {rc}")
        })?;
    tpm2_get_policy_digest(c, session)
}

pub fn tpm2_calculate_policy_authorize(
    public: &TpmtPublic,
    policy_ref: Option<&[u8]>,
    digest: &mut Tpm2bDigest,
) -> Result<()> {
    let name = tpm2_calculate_pubkey_name(public)?;
    // PolicyAuthorize replaces what was there before.
    digest.fill(0);
    extend_policy(digest, TPM2_CC_PolicyAuthorize, &[&name], "")?;
    tpm2_digest_buffer(
        TPM2_ALG_SHA256,
        digest,
        policy_ref.unwrap_or_default(),
        true,
    )?;
    tpm2_log_debug_digest(digest, "PolicyAuthorize calculated digest");
    Ok(())
}

/// The reference has the size of a nonce at most, so it is the digest of the string. Always SHA256, like the digest
/// that gets signed: whoever signs does not know the TPM. Empty without a string, as before there were references.
pub(super) fn tpm2_make_policy_ref(policy_ref: Option<&str>) -> Tpm2bNonce {
    match policy_ref {
        Some(s) if !s.is_empty() => hash(TPM2_ALG_SHA256, &[s.as_bytes()]).unwrap_or_default(),
        _ => Tpm2bNonce::new(),
    }
}

/// What to sign for PolicyAuthorize (TPM 2.0 part 3, 23.16).
pub fn tpm2_make_policy_authorize_tbs_data(
    approved_digest: &[u8],
    policy_ref_data: Option<&str>,
) -> Result<Vec<u8>> {
    Ok([approved_digest, &tpm2_make_policy_ref(policy_ref_data)].concat())
}

pub(super) fn tpm2_policy_authorize(
    c: &Tpm2Context,
    session: &Tpm2Handle,
    pcr_selection: &TpmlPcrSelection,
    public: &TpmtPublic,
    policy_ref: Option<&str>,
    fp: &[u8],
    signature_json: Option<&Value>,
) -> Result<Tpm2bDigest> {
    log_debug!("Adding PCR signature policy.");
    let pubkey_handle = tpm2_load_external(c, None, public, None)?;
    let pubkey_name = tpm2_get_name(c, &pubkey_handle)?;

    let mut approved_policy = Tpm2bDigest::new();
    // Without a signature we are enrolling, for which an empty ticket will do.
    let mut check_ticket = TpmtTicket {
        tag: TPM2_ST_VERIFIED,
        hierarchy: TPM2_RH_OWNER,
        digest: Vec::new(),
    };
    if let Some(signature_json) = signature_json {
        approved_policy = tpm2_policy_pcr(c, session, pcr_selection)?;
        let sig = find_signature(
            signature_json,
            pcr_selection,
            fp,
            policy_ref,
            Some(&approved_policy),
        )?;
        let sig = decode(sig, dispatch_unbase64)?;

        // VerifySignature takes the digest of what was signed.
        let tbs_data = tpm2_make_policy_authorize_tbs_data(&approved_policy, policy_ref)?;
        let signature_hash = hash(TPM2_ALG_SHA256, &[&tbs_data]).ok_or(Errno::EOPNOTSUPP)?;
        if sig.len() > TPM2B_PUBLIC_KEY_RSA_MAX {
            return Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Signature larger than buffer."
            ));
        }
        let policy_signature = TpmtSignature::Rsa {
            sig_alg: TPM2_ALG_RSASSA,
            hash: TPM2_ALG_SHA256,
            sig,
        };
        check_ticket = c
            .esys()
            .verify_signature(
                pubkey_handle.tr(),
                [None; 3],
                &signature_hash,
                &policy_signature,
            )
            .map_err(|rc| {
                log_debug_synthetic!(
                    Errno::ENOTRECOVERABLE,
                    "Failed to validate signature in TPM: {rc}"
                )
            })?;
    }

    let policy_ref = tpm2_make_policy_ref(policy_ref);
    c.esys()
        .policy_authorize(
            session.tr(),
            [None; 3],
            &approved_policy,
            &policy_ref,
            &pubkey_name,
            &check_ticket,
        )
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to push Authorize policy into TPM: {rc}"
            )
        })?;
    tpm2_get_policy_digest(c, session)
}

/// Extends `digest` with the policy hash of a sealed object.
pub fn tpm2_calculate_sealing_policy(
    values: &[Tpm2PCRValue],
    public: Option<&TpmtPublic>,
    pubkey_policy_ref: Option<&str>,
    use_pin: bool,
    pcrlock_policy: Option<&Tpm2PCRLockPolicy>,
    digest: &mut Tpm2bDigest,
) -> Result<()> {
    // PolicyAuthorize and PolicyAuthorizeNV do not go together. Callers have to seal one half of the secret with each.
    if public.is_some() && pcrlock_policy.is_some() {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Policies that combined signed PCR and pcrlock are not supported."
        ));
    }
    if let Some(public) = public {
        let policy_ref = tpm2_make_policy_ref(pubkey_policy_ref);
        tpm2_calculate_policy_authorize(public, Some(&policy_ref), digest)?;
    }
    if let Some(p) = pcrlock_policy {
        let nv_public = tpm2_unmarshal_nv_public(&p.nv_public)?;
        tpm2_calculate_policy_authorize_nv(&nv_public, digest)?;
    }
    if !values.is_empty() {
        tpm2_calculate_policy_pcr(values, digest)?;
    }
    if use_pin {
        tpm2_calculate_policy_auth_value(digest)?;
    }
    Ok(())
}

/// The policies that a session has to satisfy. `pubkey` is the key, its fingerprint and the mask of the signed PCRs.
#[derive(Clone, Copy, Default)]
pub(super) struct SealingPolicy<'a> {
    pub hash_pcr_mask: u32,
    pub pcr_bank: u16,
    pub public: Option<&'a TpmtPublic>,
    pub pubkey_policy_ref: Option<&'a str>,
    pub fp: &'a [u8],
    pub pubkey_pcr_mask: u32,
    pub signature_json: Option<&'a Value>,
    pub use_pin: bool,
    pub pcrlock_policy: Option<&'a Tpm2PCRLockPolicy>,
}

pub(super) fn tpm2_build_sealing_policy(
    c: &Tpm2Context,
    session: &Tpm2Handle,
    p: &SealingPolicy<'_>,
) -> Result<Tpm2bDigest> {
    log_debug!("Building sealing policy.");
    let mask = p.hash_pcr_mask | p.pubkey_pcr_mask;
    if mask != 0 && !tpm2_pcr_mask_good(c, p.pcr_bank, mask)? {
        log_debug!("Selected TPM2 PCRs are not initialized on this system.");
    }

    if p.pubkey_pcr_mask != 0 {
        if p.pcrlock_policy.is_some() {
            return Err(log_debug_synthetic!(
                Errno::EOPNOTSUPP,
                "Policies with both signed PCR and pcrlock are currently not supported."
            ));
        }
        let public = p.public.ok_or(Errno::EINVAL)?;
        let selection = tpm2_tpml_pcr_selection_from_mask(p.pubkey_pcr_mask, p.pcr_bank);
        tpm2_policy_authorize(
            c,
            session,
            &selection,
            public,
            p.pubkey_policy_ref,
            p.fp,
            p.signature_json,
        )?;
    }
    if let Some(pcrlock) = p.pcrlock_policy {
        tpm2_policy_super_pcr(c, session, &pcrlock.prediction, pcrlock.algorithm)?;
        let nv_handle = tpm2_deserialize(c, &pcrlock.nv_handle)?.ok_or(Errno::EINVAL)?;
        tpm2_policy_authorize_nv(c, session, &nv_handle)?;
    }
    if p.hash_pcr_mask != 0 {
        let selection = tpm2_tpml_pcr_selection_from_mask(p.hash_pcr_mask, p.pcr_bank);
        tpm2_policy_pcr(c, session, &selection)?;
    }
    if p.use_pin {
        tpm2_policy_auth_value(c, session)?;
    }
    tpm2_get_policy_digest(c, session)
}

/// The PIN as an HMAC key in the TPM, for PolicySigned.
pub fn tpm2_hmac_key_from_pin(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    pin: &[u8],
) -> Result<Tpm2Handle> {
    log_debug!("Converting PIN into TPM2 HMAC-SHA256 object.");

    // All zeroes, so that the name of the object is always the same.
    let seed_value = vec![0; TPM2_SHA256_DIGEST_SIZE];
    let unique = hash(TPM2_ALG_SHA256, &[&seed_value, pin]).ok_or(Errno::EOPNOTSUPP)?;
    let public = TpmtPublic {
        name_alg: TPM2_ALG_SHA256,
        object_attributes: TPMA_OBJECT_SIGN_ENCRYPT,
        auth_policy: Vec::new(),
        parameters: TpmuPublicParms::KeyedHash {
            scheme: TpmtScheme::new(TPM2_ALG_HMAC, TPM2_ALG_SHA256),
        },
        unique: TpmuPublicId::KeyedHash(unique),
    };
    let private = TpmtSensitive {
        sensitive_type: TPM2_ALG_KEYEDHASH,
        auth_value: Erased::default(),
        seed_value: seed_value.into(),
        sensitive: pin.to_vec().into(),
    };
    tpm2_load_external(c, session, &public, Some(&private))
        .map_err(|e| sd_basic::log_error_errno!(e, "Failed to load PIN into TPM2"))
}

#[cfg(test)]
#[path = "../tests/policy.rs"]
mod tests;
