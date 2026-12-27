//! Templates of primary keys, the storage root key (SRK) and the endorsement key (EK).
//!
//! The templates are those of the "TCG TPM v2.0 Provisioning Guidance" and the "TCG EK Credential Profile for TPM
//! Family 2.0".

use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_shared::crypto_util::{X509, dlopen_libcrypto, evp_pkey_eq, x509_from_der, x509_get_pubkey};

use super::context::*;
use super::keys::*;
use super::{
    TPM2_EK_HANDLE, TPM2_SRK_HANDLE, tpm2_make_policy_session, tpm2_policy_secret,
    tpm2_read_nv_index, tpm2_tpm2b_public_to_openssl_pkey,
};
use crate::log_debug_synthetic;
use crate::tss::mu::Reader;
use crate::tss::*;

const STORAGE_ATTRIBUTES: TPMA_OBJECT = TPMA_OBJECT_RESTRICTED
    | TPMA_OBJECT_DECRYPT
    | TPMA_OBJECT_FIXEDTPM
    | TPMA_OBJECT_FIXEDPARENT
    | TPMA_OBJECT_SENSITIVEDATAORIGIN;

fn rsa(symmetric: TpmtSymDef, scheme: TpmtScheme, key_bits: u16) -> TpmuPublicParms {
    TpmuPublicParms::Rsa {
        symmetric,
        scheme,
        key_bits,
        exponent: 0,
    }
}

fn ecc(symmetric: TpmtSymDef, scheme: TpmtScheme, curve_id: TPM2_ECC_CURVE) -> TpmuPublicParms {
    TpmuPublicParms::Ecc {
        symmetric,
        scheme,
        curve_id,
        kdf: TpmtScheme::NULL,
    }
}

fn template(
    name_alg: TPM2_ALG_ID,
    object_attributes: TPMA_OBJECT,
    parameters: TpmuPublicParms,
) -> TpmtPublic {
    let unique = match parameters {
        TpmuPublicParms::Rsa { .. } => TpmuPublicId::Rsa(Vec::new()),
        _ => TpmuPublicId::Ecc(TpmsEccPoint::default()),
    };
    TpmtPublic {
        name_alg,
        object_attributes,
        auth_policy: Vec::new(),
        parameters,
        unique,
    }
}

/// RSA 2048 or ECC NIST P256, what all storage keys here start from.
fn storage_parameters(alg: TPM2_ALG_ID) -> Option<TpmuPublicParms> {
    match alg {
        TPM2_ALG_ECC => Some(ecc(
            TpmtSymDef::AES_128_CFB,
            TpmtScheme::NULL,
            TPM2_ECC_NIST_P256,
        )),
        TPM2_ALG_RSA => Some(rsa(TpmtSymDef::AES_128_CFB, TpmtScheme::NULL, 2048)),
        _ => None,
    }
}

/// The template of the transient key that data was sealed with before we used the SRK. It must never change: only the
/// same template gives the same key.
pub fn tpm2_get_legacy_template(alg: TPM2_ALG_ID) -> Result<TpmtPublic> {
    let parameters = storage_parameters(alg).ok_or_else(|| {
        log_debug_synthetic!(Errno::EOPNOTSUPP, "Unsupported legacy SRK alg: 0x{alg:x}")
    })?;
    Ok(template(
        TPM2_ALG_SHA256,
        STORAGE_ATTRIBUTES | TPMA_OBJECT_USERWITHAUTH,
        parameters,
    ))
}

fn supports_curve_of(c: &Tpm2Context, public: &TpmtPublic) -> bool {
    match public.parameters {
        TpmuPublicParms::Ecc { curve_id, .. } => tpm2_supports_ecc_curve(c, curve_id),
        _ => true,
    }
}

pub fn tpm2_get_best_attestation_key_template(c: &Tpm2Context) -> Result<TpmtPublic> {
    let attributes = TPMA_OBJECT_FIXEDTPM
        | TPMA_OBJECT_FIXEDPARENT
        | TPMA_OBJECT_SENSITIVEDATAORIGIN
        | TPMA_OBJECT_USERWITHAUTH
        | TPMA_OBJECT_RESTRICTED
        | TPMA_OBJECT_SIGN_ENCRYPT;
    let ecdsa = |hash, curve| {
        (
            hash,
            ecc(
                TpmtSymDef::NULL,
                TpmtScheme::new(TPM2_ALG_ECDSA, hash),
                curve,
            ),
        )
    };
    let rsa_sign = |scheme, hash, bits| {
        (
            hash,
            rsa(TpmtSymDef::NULL, TpmtScheme::new(scheme, hash), bits),
        )
    };
    let candidates = [
        ecdsa(TPM2_ALG_SHA384, TPM2_ECC_NIST_P384),
        ecdsa(TPM2_ALG_SHA256, TPM2_ECC_NIST_P256),
        rsa_sign(TPM2_ALG_RSAPSS, TPM2_ALG_SHA384, 3072),
        rsa_sign(TPM2_ALG_RSASSA, TPM2_ALG_SHA384, 3072),
        rsa_sign(TPM2_ALG_RSAPSS, TPM2_ALG_SHA256, 2048),
        rsa_sign(TPM2_ALG_RSASSA, TPM2_ALG_SHA256, 2048),
    ];
    candidates
        .into_iter()
        .map(|(hash, parameters)| template(hash, attributes, parameters))
        .find(|t| {
            tpm2_supports_alg(c, t.type_())
                && tpm2_supports_tpmt_public(c, t)
                && supports_curve_of(c, t)
        })
        .ok_or_else(|| {
            log_debug_synthetic!(Errno::EOPNOTSUPP, "No supported attestation key template")
        })
}

/// The template of the SRK for RSA (L-1) or ECC (L-2), with the changes of the Provisioning Guidance.
pub fn tpm2_get_srk_template(alg: TPM2_ALG_ID) -> Result<TpmtPublic> {
    let parameters = storage_parameters(alg)
        .ok_or_else(|| log_debug_synthetic!(Errno::EOPNOTSUPP, "No SRK for algorithm 0x{alg:x}"))?;
    let attributes = STORAGE_ATTRIBUTES | TPMA_OBJECT_USERWITHAUTH | TPMA_OBJECT_NODA;
    Ok(template(TPM2_ALG_SHA256, attributes, parameters))
}

/// ECC is preferred.
pub fn tpm2_get_best_srk_template(c: &Tpm2Context) -> Result<TpmtPublic> {
    let template = tpm2_get_srk_template(TPM2_ALG_ECC)?;
    if !tpm2_supports_alg(c, TPM2_ALG_ECC) {
        log_debug!("TPM does not support ECC.");
    } else if !supports_curve_of(c, &template) {
        log_debug!("TPM does not support ECC-NIST-P256 curve.");
    } else if !tpm2_supports_tpmt_public(c, &template) {
        log_debug!("TPM does not support SRK ECC template L-2.");
    } else {
        return Ok(template);
    }

    let template = tpm2_get_srk_template(TPM2_ALG_RSA)?;
    if !tpm2_supports_alg(c, TPM2_ALG_RSA) {
        log_debug!("TPM does not support RSA.");
    } else if !tpm2_supports_tpmt_public(c, &template) {
        log_debug!("TPM does not support SRK RSA template L-1.");
    } else {
        return Ok(template);
    }
    Err(log_debug_synthetic!(
        Errno::EOPNOTSUPP,
        "TPM does not support either SRK template L-1 (RSA) or L-2 (ECC)."
    ))
}

pub fn tpm2_get_srk(c: &Tpm2Context, session: Option<&Tpm2Handle>) -> Result<Option<Tpm2Object>> {
    tpm2_object_index_to_handle(c, TPM2_SRK_HANDLE, session)
}

/// The flag tells whether the SRK was created just now.
pub fn tpm2_get_or_create_srk(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
) -> Result<(bool, Tpm2Object)> {
    if let Some(srk) = tpm2_get_srk(c, session)? {
        return Ok((false, srk));
    }
    let template = tpm2_get_best_srk_template(c)
        .map_err(|e| log_debug_errno!(e, "Could not get best SRK template"))?;
    let (_, transient_handle) = tpm2_create_primary(c, session, TPM2_RH_OWNER, &template, None)?;
    // If somebody else is faster, the result is the same key.
    tpm2_persist_handle(c, &transient_handle, session, TPM2_SRK_HANDLE)?;
    match tpm2_get_srk(c, session)? {
        Some(srk) => Ok((true, srk)),
        None => Err(log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "SRK we just persisted couldn't be found."
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tpm2EKTemplateProfile {
    /// L-1
    Rsa2048Legacy,
    /// L-2
    EccNistP256Legacy,
    /// H-1
    Rsa2048,
    /// H-2
    EccNistP256,
    /// H-3
    EccNistP384,
    /// H-6
    Rsa3072,
}

impl Tpm2EKTemplateProfile {
    /// Where the certificate of such a key is stored.
    fn cert_nv_index(self) -> TPM2_HANDLE {
        match self {
            Self::Rsa2048Legacy => 0x01C0_0002,
            Self::EccNistP256Legacy => 0x01C0_000A,
            Self::Rsa2048 => 0x01C0_0012,
            Self::EccNistP256 => 0x01C0_0014,
            Self::EccNistP384 => 0x01C0_0016,
            Self::Rsa3072 => 0x01C0_001C,
        }
    }

    /// Where a manufacturer stores a template of its own, and in the low range a nonce.
    fn custom_nv_indexes(self) -> (TPM2_HANDLE, Option<TPM2_HANDLE>) {
        let cert = self.cert_nv_index();
        if cert >= 0x01C0_0012 {
            (cert + 1, None)
        } else {
            (cert + 2, Some(cert + 1))
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Rsa2048Legacy => "RSA 2048 (L-1)",
            Self::EccNistP256Legacy => "ECC NIST P256 (L-2)",
            Self::Rsa2048 => "RSA 2048 (H-1)",
            Self::EccNistP256 => "ECC NIST P256 (H-2)",
            Self::EccNistP384 => "ECC NIST P384 (H-3)",
            Self::Rsa3072 => "RSA 3072 (H-6)",
        }
    }
}

/// Whether an NV index can have been written by the manufacturer (TPM profile for the PC client, section 4.6.3.1).
/// TPMA_NV_OWNERREAD is missing in some TPMs, so that is not checked.
fn has_expected_ek_cert_attributes(nv_pub: &TpmsNvPublic) -> bool {
    const CLEAR: TPMA_NV = TPMA_NV_AUTHWRITE
        | TPMA_NV_OWNERWRITE
        | TPMA_NV_GLOBALLOCK
        | TPMA_NV_CLEAR_STCLEAR
        | TPMA_NV_ORDERLY
        | TPMA_NV_READ_STCLEAR;
    const SET: TPMA_NV = TPMA_NV_PLATFORMCREATE | TPMA_NV_AUTHREAD | TPMA_NV_NO_DA;
    nv_pub.attributes & TPMA_NV_TPM2_NT_MASK == TPM2_NT_ORDINARY << 4
        && nv_pub.attributes & SET == SET
        && nv_pub.attributes & CLEAR == 0
}

/// `None` if there is no certificate, `EBADMSG` if it is not valid.
fn tpm2_read_ek_cert(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    profile: Tpm2EKTemplateProfile,
) -> Result<Option<X509>> {
    dlopen_libcrypto(LOG_DEBUG)?;
    let cert_index = profile.cert_nv_index();
    let Some((nv_public, _, handle)) = tpm2_nv_index_to_handle(c, cert_index, session)? else {
        return Ok(None);
    };
    if !has_expected_ek_cert_attributes(&nv_public) {
        return Ok(None);
    }
    let data = tpm2_read_nv_index(c, session, cert_index, &handle)?;
    x509_from_der(&data).map(Some).map_err(|_logged| {
        log_debug_synthetic!(
            Errno::EBADMSG,
            "Failed to parse EK certificate for template '{}' from NV index 0x{cert_index:08x}.",
            profile.name()
        )
    })
}

fn tpm2_get_custom_ek_template(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    profile: Tpm2EKTemplateProfile,
) -> Result<Option<TpmtPublic>> {
    let find = |index: TPM2_HANDLE| -> Result<Option<Tpm2Handle>> {
        let found = tpm2_nv_index_to_handle(c, index, session)?;
        Ok(found
            .filter(|(p, _, _)| has_expected_ek_cert_attributes(p))
            .map(|(_, _, h)| h))
    };
    let (template_index, nonce_index) = profile.custom_nv_indexes();
    let template_handle = find(template_index)?;
    // The specification does not allow a nonce without a template, but there are TPMs that have it.
    let nonce_handle = nonce_index.map(find).transpose()?.flatten();
    if template_handle.is_none() && nonce_handle.is_none() {
        return Ok(None);
    }

    let mut template = match &template_handle {
        Some(h) => {
            let data = tpm2_read_nv_index(c, session, template_index, h)?;
            let mut r = Reader::new(&data);
            let t: TpmtPublic = r.get().map_err(|rc| {
                log_debug_synthetic!(
                    Errno::EBADMSG,
                    "Failed to unmarshal EK template from NV index 0x{template_index:08x}: {rc}"
                )
            })?;
            if !r.is_empty() {
                return Err(log_debug_synthetic!(
                    Errno::EBADMSG,
                    "Garbage at end of custom template data."
                ));
            }
            t
        }
        None => tpm2_get_default_ek_template(profile),
    };

    if let (Some(h), Some(index)) = (&nonce_handle, nonce_index) {
        let mut nonce = tpm2_read_nv_index(c, session, index, h)?;
        let (alg, size) = match profile {
            Tpm2EKTemplateProfile::Rsa2048Legacy => ("RSA", 256),
            _ => ("ECC", 32),
        };
        if nonce.len() > size {
            return Err(log_debug_synthetic!(
                Errno::EBADMSG,
                "Invalid {alg} EK nonce length from NV index 0x{index:08x}"
            ));
        }
        nonce.resize(size, 0);
        template.unique = match profile {
            Tpm2EKTemplateProfile::Rsa2048Legacy => TpmuPublicId::Rsa(nonce),
            _ => TpmuPublicId::Ecc(TpmsEccPoint {
                x: nonce,
                y: vec![0; 32],
            }),
        };
    }
    Ok(Some(template))
}

/// PolicySecret(TPM_RH_ENDORSEMENT), section 5.3 of the EK Credential Profile
const TPM2_EK_AUTH_POLICY_A: [u8; 32] = [
    0x83, 0x71, 0x97, 0x67, 0x44, 0x84, 0xB3, 0xF8, 0x1A, 0x90, 0xCC, 0x8D, 0x46, 0xA5, 0xD7, 0x24,
    0xFD, 0x52, 0xD7, 0x6E, 0x06, 0x52, 0x0B, 0x64, 0xF2, 0xA1, 0xDA, 0x1B, 0x33, 0x14, 0x69, 0xAA,
];

/// PolicySecret(TPM_RH_ENDORSEMENT) or PolicyAuthorizeNV(0x01C07F01)
const TPM2_EK_AUTH_POLICY_B_SHA256: [u8; 32] = [
    0xCA, 0x3D, 0x0A, 0x99, 0xA2, 0xB9, 0x39, 0x06, 0xF7, 0xA3, 0x34, 0x24, 0x14, 0xEF, 0xCF, 0xB3,
    0xA3, 0x85, 0xD4, 0x4C, 0xD1, 0xFD, 0x45, 0x90, 0x89, 0xD1, 0x9B, 0x50, 0x71, 0xC0, 0xB7, 0xA0,
];

/// PolicySecret(TPM_RH_ENDORSEMENT) or PolicyAuthorizeNV(0x01C07F02)
const TPM2_EK_AUTH_POLICY_B_SHA384: [u8; 48] = [
    0xB2, 0x6E, 0x7D, 0x28, 0xD1, 0x1A, 0x50, 0xBC, 0x53, 0xD8, 0x82, 0xBC, 0xF5, 0xFD, 0x3A, 0x1A,
    0x07, 0x41, 0x48, 0xBB, 0x35, 0xD3, 0xB4, 0xE4, 0xCB, 0x1C, 0x0A, 0xD9, 0xBD, 0xE4, 0x19, 0xCA,
    0xCB, 0x47, 0xBA, 0x09, 0x69, 0x96, 0x46, 0x15, 0x0F, 0x9F, 0xC0, 0x00, 0xF3, 0xF8, 0x0E, 0x12,
];

/// Sections 5.3 and 5.4 of the EK Credential Profile
pub fn tpm2_get_default_ek_template(profile: Tpm2EKTemplateProfile) -> TpmtPublic {
    use Tpm2EKTemplateProfile::*;

    let low = STORAGE_ATTRIBUTES | TPMA_OBJECT_ADMINWITHPOLICY;
    let high = low | TPMA_OBJECT_USERWITHAUTH;
    let aes_256 = TpmtSymDef {
        key_bits: 256,
        ..TpmtSymDef::AES_128_CFB
    };
    let none = TpmtScheme::NULL;
    let (hash, attributes, policy, parameters): (_, _, &[u8], _) = match profile {
        Rsa2048Legacy => (
            TPM2_ALG_SHA256,
            low,
            &TPM2_EK_AUTH_POLICY_A,
            rsa(TpmtSymDef::AES_128_CFB, none, 2048),
        ),
        EccNistP256Legacy => {
            let parameters = ecc(TpmtSymDef::AES_128_CFB, none, TPM2_ECC_NIST_P256);
            (TPM2_ALG_SHA256, low, &TPM2_EK_AUTH_POLICY_A, parameters)
        }
        Rsa2048 => (
            TPM2_ALG_SHA256,
            high,
            &TPM2_EK_AUTH_POLICY_B_SHA256,
            rsa(TpmtSymDef::AES_128_CFB, none, 2048),
        ),
        EccNistP256 => {
            let parameters = ecc(TpmtSymDef::AES_128_CFB, none, TPM2_ECC_NIST_P256);
            (
                TPM2_ALG_SHA256,
                high,
                &TPM2_EK_AUTH_POLICY_B_SHA256,
                parameters,
            )
        }
        EccNistP384 => (
            TPM2_ALG_SHA384,
            high,
            &TPM2_EK_AUTH_POLICY_B_SHA384,
            ecc(aes_256, none, TPM2_ECC_NIST_P384),
        ),
        Rsa3072 => (
            TPM2_ALG_SHA384,
            high,
            &TPM2_EK_AUTH_POLICY_B_SHA384,
            rsa(aes_256, none, 3072),
        ),
    };
    let mut t = template(hash, attributes, parameters);
    t.auth_policy = policy.to_vec();
    match profile {
        Rsa2048Legacy => t.unique = TpmuPublicId::Rsa(vec![0; 256]),
        EccNistP256Legacy => {
            t.unique = TpmuPublicId::Ecc(TpmsEccPoint {
                x: vec![0; 32],
                y: vec![0; 32],
            })
        }
        _ => {}
    }
    t
}

/// The template that the manufacturer stored, or the default one.
pub fn tpm2_get_ek_template(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    profile: Tpm2EKTemplateProfile,
) -> Result<TpmtPublic> {
    let custom = tpm2_get_custom_ek_template(c, session, profile)?;
    Ok(custom.unwrap_or_else(|| tpm2_get_default_ek_template(profile)))
}

pub fn tpm2_get_ek(c: &Tpm2Context, session: Option<&Tpm2Handle>) -> Result<Option<Tpm2Object>> {
    tpm2_object_index_to_handle(c, TPM2_EK_HANDLE, session)
}

/// Makes the EK that the certificate in the TPM is for, `None` if there is no certificate or it does not fit.
fn try_create_ek(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    profile: Tpm2EKTemplateProfile,
) -> Result<Option<Tpm2Handle>> {
    let name = profile.name();
    let skip = |reason: &str| {
        log_debug!("Skipping EK creation with template '{name}': {reason}");
        Ok(None)
    };
    log_debug!("Trying to create EK with template '{name}'");
    let cert = match tpm2_read_ek_cert(c, session, profile) {
        Err(Errno::EBADMSG) | Ok(None) => return Ok(None),
        r => r?.ok_or(Errno::EBADMSG)?,
    };
    let Ok(cert_pkey) = x509_get_pubkey(&cert) else {
        return skip("cannot get EKcert public key");
    };
    let template = match tpm2_get_ek_template(c, session, profile) {
        Err(Errno::EBADMSG) => return Ok(None),
        r => r?,
    };
    if !tpm2_supports_alg(c, template.type_()) {
        return skip("unsupported object type");
    }
    if !tpm2_supports_tpmt_public(c, &template) {
        return skip("unsupported template");
    }
    if !supports_curve_of(c, &template) {
        return skip("unsupported curve");
    }

    let (_, transient_handle) =
        tpm2_create_primary(c, session, TPM2_RH_ENDORSEMENT, &template, None)?;
    let (public, _, _) = tpm2_read_public(c, session, &transient_handle)?;
    if !evp_pkey_eq(&tpm2_tpm2b_public_to_openssl_pkey(&public)?, &cert_pkey) {
        log_debug!("EK created with template '{name}' does not match EKcert public key");
        return Ok(None);
    }
    Ok(Some(transient_handle))
}

/// The flag tells whether the EK was created just now.
pub fn tpm2_get_or_create_ek(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
) -> Result<(bool, Tpm2Object)> {
    dlopen_libcrypto(LOG_DEBUG)?;
    if let Some(ek) = tpm2_get_ek(c, session)? {
        return Ok((false, ek));
    }
    for profile in [
        Tpm2EKTemplateProfile::EccNistP384,
        Tpm2EKTemplateProfile::EccNistP256,
        Tpm2EKTemplateProfile::Rsa3072,
        Tpm2EKTemplateProfile::Rsa2048,
        Tpm2EKTemplateProfile::EccNistP256Legacy,
        Tpm2EKTemplateProfile::Rsa2048Legacy,
    ] {
        let Some(transient_handle) = try_create_ek(c, session, profile)? else {
            continue;
        };
        tpm2_persist_handle(c, &transient_handle, session, TPM2_EK_HANDLE)?;
        return match tpm2_get_ek(c, session)? {
            Some(ek) => Ok((true, ek)),
            None => Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "EK we just persisted couldn't be found."
            )),
        };
    }
    Err(log_debug_synthetic!(
        Errno::EOPNOTSUPP,
        "No usable EK certificate found for any supported template."
    ))
}

/// Opens a policy session that can use an EK with the policy of the low range. `None` if the object does not need one,
/// since its authValue suffices: the EKs of the high range and the SRK. This assumes that the endorsement hierarchy has
/// no authValue.
pub fn tpm2_open_ek_user_policy_session(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    ek_handle: &Tpm2Handle,
    tpm_key: Option<&Tpm2Handle>,
) -> Result<Option<Tpm2Handle>> {
    let (public, _, _) = tpm2_read_public(c, None, ek_handle)?;
    if public.object_attributes & TPMA_OBJECT_USERWITHAUTH != 0 {
        return Ok(None);
    }
    if public.name_alg != TPM2_ALG_SHA256 {
        return Err(log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to open EK user policy session: unsupported name algorithm"
        ));
    }
    if public.auth_policy != TPM2_EK_AUTH_POLICY_A {
        return Err(log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to open EK user policy session: unrecognized policy digest"
        ));
    }
    let policy_session = tpm2_make_policy_session(c, tpm_key, None)?;
    tpm2_policy_secret(
        c,
        session,
        &policy_session,
        &Tpm2Handle::permanent(TPM2_RH_ENDORSEMENT),
        None,
    )?;
    Ok(Some(policy_session))
}
