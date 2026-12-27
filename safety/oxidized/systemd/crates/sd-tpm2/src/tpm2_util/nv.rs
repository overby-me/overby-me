//! NV indexes with a policy or with data, and sealing without any policy of our own.

use sd_basic::hexdecoct::hexmem;
use sd_basic::memory_util::Erased;
use sd_basic::random_util::random_u64_range;
use sd_basic::{Errno, Result, log_debug};

use super::*;
use crate::log_debug_synthetic;
use crate::tss::esys::Tr;
use crate::tss::mu::Marshal;
use crate::tss::*;

/// How often another random NV index is tried if one is taken.
const NV_INDEX_ATTEMPTS: u32 = 25;

/// A TPMT_HA with a SHA256 digest, which is what TPM2_PolicyAuthorizeNV() reads.
const POLICY_DATA_SIZE: u16 = 2 + TPM2_SHA256_DIGEST_SIZE as u16;

fn generate_random_nv_index() -> TPM2_HANDLE {
    let range = u64::from(TPM2_NV_INDEX_UNASSIGNED_LAST - TPM2_NV_INDEX_UNASSIGNED_FIRST + 1);
    TPM2_NV_INDEX_UNASSIGNED_FIRST + random_u64_range(range) as TPM2_HANDLE
}

/// TPM2_NV_DefineSpace() in the owner hierarchy. The handle is not flushed, since the index is persistent.
pub(super) fn nv_define_space(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    public: &TpmsNvPublic,
) -> std::result::Result<Tpm2Handle, Tss2Rc> {
    let password = Tr::password();
    let sessions = [Some(session_or_password(session, &password)), None, None];
    let tr = c
        .esys()
        .nv_define_space(&Tr::permanent(TPM2_RH_OWNER), sessions, &[], public)?;
    Ok(Tpm2Handle::new(c, tr, false))
}

/// `public` for the index asked for, or without one (0) for a random one that is free.
fn define_requested_or_random(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    requested_nv_index: TPM2_HANDLE,
    mut public: TpmsNvPublic,
) -> Result<(TpmsNvPublic, Tpm2Handle)> {
    let mut tries_left = NV_INDEX_ATTEMPTS;
    loop {
        tries_left -= 1;
        public.nv_index = if requested_nv_index != 0 {
            requested_nv_index
        } else {
            generate_random_nv_index()
        };
        let rc = match nv_define_space(c, session, &public) {
            Ok(handle) => {
                log_debug!("NV Index 0x{:x} successfully allocated.", public.nv_index);
                return Ok((public, handle));
            }
            Err(rc) => rc,
        };
        if rc.0 != TPM2_RC_NV_DEFINED {
            return Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to allocate NV index: {rc}"
            ));
        }
        if requested_nv_index != 0 {
            return Err(log_debug_synthetic!(
                Errno::EEXIST,
                "Requested NV index 0x{requested_nv_index:x} already taken."
            ));
        }
        if tries_left == 0 {
            return Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Too many attempts trying to allocate NV index: {rc}"
            ));
        }
        log_debug!(
            "NV index 0x{:x} already taken, trying another one ({tries_left} tries left)",
            public.nv_index
        );
    }
}

/// Allocates an NV index for a policy digest that PolicyAuthorizeNV refers to: this is where pcrlock keeps the policy
/// for the predicted PCR values. The public area returned is the one before the first write.
pub fn tpm2_define_policy_nv_index(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    requested_nv_index: TPM2_HANDLE,
    write_policy: Option<&[u8]>,
) -> Result<(TPM2_HANDLE, Tpm2Handle, TpmsNvPublic)> {
    let public = TpmsNvPublic {
        nv_index: 0,
        name_alg: TPM2_ALG_SHA256,
        attributes: TPM2_NT_ORDINARY | TPMA_NV_WRITEALL | TPMA_NV_POLICYWRITE | TPMA_NV_OWNERREAD,
        auth_policy: write_policy.unwrap_or_default().to_vec(),
        data_size: POLICY_DATA_SIZE,
    };
    let (public, handle) = define_requested_or_random(c, session, requested_nv_index, public)?;
    Ok((public.nv_index, handle, public))
}

pub fn tpm2_write_policy_nv_index(
    c: &Tpm2Context,
    policy_session: &Tpm2Handle,
    nv_index: TPM2_HANDLE,
    nv_handle: &Tpm2Handle,
    policy_digest: &[u8],
) -> Result<()> {
    if policy_digest.len() != TPM2_SHA256_DIGEST_SIZE {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Policy to store in NV index has wrong size."
        ));
    }
    let ha = TpmtHa {
        hash_alg: TPM2_ALG_SHA256,
        digest: policy_digest.to_vec(),
    };
    c.esys()
        .nv_write(
            nv_handle.tr(),
            nv_handle.tr(),
            [Some(policy_session.tr()), None, None],
            &ha.to_bytes(),
            0,
        )
        .map_err(|rc| {
            log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to write NV index: {rc}")
        })?;
    log_debug!(
        "Written policy digest {} to NV index 0x{nv_index:x}",
        hexmem(policy_digest)
    );
    Ok(())
}

/// The most that TPM2_NV_Read() and TPM2_NV_Write() take in one go.
fn max_chunk_size(c: &Tpm2Context) -> usize {
    usize::from(c.max_nv_buffer_size()).min(TPM2_MAX_NV_BUFFER_SIZE)
}

/// Allocates an ordinary NV index of the size of `data` and writes it there, to be read with `tpm2_read_nv_index()`.
pub fn tpm2_define_data_nv_index(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    requested_nv_index: TPM2_HANDLE,
    data: &[u8],
) -> Result<(TPM2_HANDLE, Tpm2Handle)> {
    let Some(data_size) = u16::try_from(data.len()).ok().filter(|n| *n > 0) else {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Invalid NV index data size {}.",
            data.len()
        ));
    };
    let public = TpmsNvPublic {
        nv_index: 0,
        name_alg: TPM2_ALG_SHA256,
        attributes: TPM2_NT_ORDINARY | TPMA_NV_AUTHWRITE | TPMA_NV_AUTHREAD | TPMA_NV_NO_DA,
        auth_policy: Vec::new(),
        data_size,
    };
    let (public, handle) = define_requested_or_random(c, session, requested_nv_index, public)?;
    let nv_index = public.nv_index;

    let password = Tr::password();
    let sessions = [Some(session_or_password(session, &password)), None, None];
    let mut offset = 0;
    for chunk in data.chunks(max_chunk_size(c)) {
        if let Err(rc) = c
            .esys()
            .nv_write(handle.tr(), handle.tr(), sessions, chunk, offset)
        {
            let _ = tpm2_undefine_nv_index(c, session, nv_index, &handle);
            return Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to write NV index 0x{nv_index:x}: {rc}"
            ));
        }
        offset += chunk.len() as u16;
    }
    Ok((nv_index, handle))
}

pub fn tpm2_undefine_nv_index(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    nv_index: TPM2_HANDLE,
    nv_handle: &Tpm2Handle,
) -> Result<()> {
    let password = Tr::password();
    let sessions = [Some(session_or_password(session, &password)), None, None];
    c.esys()
        .nv_undefine_space(&Tr::permanent(TPM2_RH_OWNER), nv_handle.tr(), sessions)
        .map_err(|rc| {
            log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to undefine NV index: {rc}")
        })?;
    log_debug!("Successfully undefined NV index 0x{nv_index:x}.");
    Ok(())
}

pub fn tpm2_read_nv_index(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    nv_index: TPM2_HANDLE,
    nv_handle: &Tpm2Handle,
) -> Result<Vec<u8>> {
    let (public, _) = c
        .esys()
        .nv_read_public(nv_handle.tr(), [None; 3])
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to read NV public info: {rc}"
            )
        })?;
    let data_size = usize::from(public.data_size);
    log_debug!("Read public info for nvindex 0x{nv_index:x}, value size is {data_size}");

    let password = Tr::password();
    let sessions = [Some(session_or_password(session, &password)), None, None];
    let mut value = Vec::with_capacity(data_size);
    while value.len() < data_size {
        let chunk_size = (data_size - value.len()).min(max_chunk_size(c));
        let chunk = c
            .esys()
            .nv_read(
                nv_handle.tr(),
                nv_handle.tr(),
                sessions,
                chunk_size as u16,
                value.len() as u16,
            )
            .map_err(|rc| {
                log_debug_synthetic!(
                    Errno::ENOTRECOVERABLE,
                    "Failed read contents of nvindex 0x{nv_index:x}: {rc}"
                )
            })?;
        if chunk.len() != chunk_size {
            return Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "TPM returned an unexpected amount of data ({}) reading nvindex 0x{nv_index:x}.",
                chunk.len()
            ));
        }
        value.extend(chunk);
    }
    Ok(value)
}

/// `tpm2_seal()` without its policies and its combination of the public and the private part, which are returned.
pub fn tpm2_seal_data(
    c: &Tpm2Context,
    data: &[u8],
    primary: &Tpm2Handle,
    encryption_session: Option<&Tpm2Handle>,
    policy: Option<&[u8]>,
) -> Result<(Vec<u8>, Vec<u8>)> {
    if data.len() >= TPM2B_SENSITIVE_DATA_MAX {
        return Err(Errno::E2BIG);
    }
    let hmac_template = TpmtPublic {
        name_alg: TPM2_ALG_SHA256,
        object_attributes: TPMA_OBJECT_FIXEDTPM | TPMA_OBJECT_FIXEDPARENT,
        auth_policy: policy.map_or_else(|| vec![0; TPM2_SHA256_DIGEST_SIZE], <[u8]>::to_vec),
        parameters: TpmuPublicParms::KeyedHash {
            scheme: TpmtScheme::NULL,
        },
        unique: TpmuPublicId::KeyedHash(vec![0; data.len()]),
    };
    let mut hmac_sensitive = TpmsSensitiveCreate {
        user_auth: Vec::new(),
        data: data.to_vec(),
    };
    let r = tpm2_create(
        c,
        primary,
        encryption_session,
        &hmac_template,
        Some(&hmac_sensitive),
    );
    drop(Erased::from(std::mem::take(&mut hmac_sensitive.data)));
    let (public, private) = r?;
    Ok((tpm2_marshal_public(&public), tpm2_marshal_private(&private)))
}

pub fn tpm2_unseal_data(
    c: &Tpm2Context,
    public: &[u8],
    private: &[u8],
    primary: &Tpm2Handle,
    policy_session: Option<&Tpm2Handle>,
    encryption_session: Option<&Tpm2Handle>,
) -> Result<Erased> {
    let public = tpm2_unmarshal_public(public)?;
    let private = tpm2_unmarshal_private(private)?;
    let what = tpm2_load(c, primary, None, &public, &private)?;
    let sessions = [
        policy_session.map(Tpm2Handle::tr),
        encryption_session.map(Tpm2Handle::tr),
        None,
    ];
    c.esys()
        .unseal(what.tr(), sessions)
        .map_err(|rc| match rc.0 {
            TPM2_RC_PCR_CHANGED => {
                log_debug_synthetic!(Errno::ESTALE, "PCR changed while unsealing.")
            }
            _ => log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to unseal data: {rc}"),
        })
}
