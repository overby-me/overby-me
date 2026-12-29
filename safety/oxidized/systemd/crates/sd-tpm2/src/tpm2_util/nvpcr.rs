//! NvPCRs: NV indexes that work like PCRs, since a TPM has only 24 of those. They are defined in \*.nvpcr files.
//!
//! The write policy of the index is a signed PCR policy (valid in the initrd only) OR PolicyNvWritten(true). So the
//! first write, which makes it usable, can only be done early at boot, and all later ones by anybody. That way
//! nobody can delete, define and initialize an index once more to forge what was measured into it.

use std::fs::File;
use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::constants::conf_paths;
use sd_basic::fileio::{
    WriteStringFileFlags, read_one_line_file, search_and_fopen, write_string_file_at,
};
use sd_basic::fs_util::{access_nofollow, access_nofollow_at, open_mkdir, touch};
use sd_basic::hexdecoct::{hexmem, unhexmem};
use sd_basic::initrd_util::in_initrd;
use sd_basic::path_util::path_extract_filename;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno};
use sd_device::Device;
use sd_varlink::json::{self, DispatchFlags, Value, VariantType};

use super::log::{
    MeasuredRegister, measured_digest, tpm2_userspace_log, tpm2_userspace_log_clean,
    tpm2_userspace_log_dirty, tpm2_userspace_log_open,
};
use super::nv::nv_define_space;
use super::policy::{find_signature, tpm2_make_policy_ref, tpm2_policy_authorize};
use super::*;
use crate::log_debug_synthetic;
use crate::tss::*;

pub const TPM2_NVPCR_PRIORITY_DEFAULT: u64 = 1000;

/// The policy reference of the signature that allows the first write, and the PCRs it covers.
const INIT_POLICY_REF: &str = "initrd";
const INIT_PCR_MASK: u32 = 1 << TPM2_PCR_KERNEL_BOOT;

/// Has a file for each NvPCR that was initialized since boot, with the digest of its init policy: extending needs it
/// for the PolicyOR.
const AUTH_DIRECTORY: &str = "/run/systemd/nvpcr";

/// How often the first write is tried again if a PCR changes under our feet.
const INIT_RETRIES: u32 = 30;

const TPMA_NV_EXTEND: TPMA_NV = TPM2_NT_EXTEND << 4;

struct NvPCRData {
    name: Option<String>,
    algorithm: TPM2_ALG_ID,
    nv_index: TPM2_HANDLE,
    priority: u64,
    orderly: bool,
}

fn nvpcr_data_load(name: &str) -> Result<NvPCRData> {
    static DISPATCH_TABLE: &[json::DispatchField<NvPCRData>] = sd_varlink::dispatch_table! { NvPCRData;
        "name",      VariantType::String,  json::dispatch_string,        name,      json::MANDATORY;
        "algorithm", _,                    json_dispatch_tpm2_algorithm, algorithm, 0;
        "nvIndex",   _,                    json::dispatch_uint32,        nv_index,  json::MANDATORY;
        "priority",  _,                    json::dispatch_uint64,        priority,  0;
        "orderly",   VariantType::Boolean, json::dispatch_bool,          orderly,   0;
    };

    if !tpm2_nvpcr_name_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    let fname = format!("{name}.nvpcr");
    let (mut f, path) = search_and_fopen(&fname, None, &conf_paths("nvpcr"))
        .map_err(|e| log_debug_errno!(e, "Failed to open NvPCR definition '{fname}'"))?;
    let v = json::parse_file(&mut f, Some(&path), json::ParseFlags::empty())
        .map_err(|e| log_debug_errno!(e.errno, "Failed to load '{path}'"))?;
    let mut p = NvPCRData {
        name: None,
        algorithm: TPM2_ALG_SHA256,
        nv_index: 0,
        priority: TPM2_NVPCR_PRIORITY_DEFAULT,
        orderly: true,
    };
    json::dispatch(&v, DISPATCH_TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut p)?;
    if p.name.as_deref() != Some(name) {
        return Err(log_debug_synthetic!(
            Errno::ESTALE,
            "NvPCR name doesn't match filename, refusing."
        ));
    }
    Ok(p)
}

/// Everything that is defined, whether it is initialized or not.
pub fn tpm2_nvpcr_all_names() -> Result<Vec<String>> {
    let paths = conf_files_list_strv(
        Some(".nvpcr"),
        None,
        ConfFilesFlags::WARN,
        &conf_paths("nvpcr"),
    )?;
    let mut names = Vec::new();
    for p in &paths {
        let fname = path_extract_filename(p)?;
        let Some(name) = fname.strip_suffix(".nvpcr") else {
            return Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Unexpected nvpcr config file name '{fname}'"
            ));
        };
        if tpm2_nvpcr_name_is_valid(name) {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// The NV index and the priority.
pub fn tpm2_nvpcr_get_index(name: &str) -> Result<(u32, u64)> {
    let p = nvpcr_data_load(name)?;
    Ok((p.nv_index, p.priority))
}

/// The public key of signed PCR policies and its fingerprint.
fn nvpcr_load_pcr_public_key() -> Result<(TpmtPublic, Vec<u8>)> {
    let pubkey = tpm2_load_pcr_public_key(None)
        .map_err(|e| log_debug_errno!(e, "Failed to load PCR public key for NvPCR"))?;
    let public = tpm2_tpm2b_public_from_pem(&pubkey)
        .map_err(|e| log_debug_errno!(e, "Failed to convert PCR public key to TPM2B_PUBLIC"))?;
    let fingerprint = tpm2_tpm2b_public_to_fingerprint(&public)
        .map_err(|e| log_debug_errno!(e, "Failed to calculate fingerprint of PCR public key"))?;
    Ok((public, fingerprint))
}

/// `ENETDOWN` if the NvPCR is not initialized.
fn nvpcr_read_init_policy(name: &str) -> Result<Tpm2bDigest> {
    let fname = format!("{AUTH_DIRECTORY}/{name}.auth");
    let h = read_one_line_file(&fname).map_err(|e| match e {
        Errno::ENOENT => {
            log_debug_synthetic!(
                Errno::ENETDOWN,
                "NvPCR '{name}' not initialized yet, refusing."
            )
        }
        _ => log_debug_errno!(e, "Failed to read NvPCR init policy '{fname}'"),
    })?;
    let digest = unhexmem(h.trim())
        .map_err(|e| log_debug_errno!(e, "Failed to decode NvPCR init policy from '{fname}'"))?;
    if digest.len() != TPM2_SHA256_DIGEST_SIZE {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "NvPCR init policy in '{fname}' has unexpected size."
        ));
    }
    Ok(digest)
}

/// The branches of the write policy, whose order is part of its digest.
fn nvpcr_policy_branches(init_policy: &Tpm2bDigest) -> Result<[Tpm2bDigest; 2]> {
    let mut written = vec![0; TPM2_SHA256_DIGEST_SIZE];
    tpm2_calculate_policy_nv_written(true, &mut written)?;
    Ok([init_policy.clone(), written])
}

fn nvpcr_calculate_write_policy(init_policy: &Tpm2bDigest) -> Result<Tpm2bDigest> {
    let mut write_policy = vec![0; TPM2_SHA256_DIGEST_SIZE];
    tpm2_calculate_policy_or(&nvpcr_policy_branches(init_policy)?, &mut write_policy)?;
    Ok(write_policy)
}

/// PolicyAuthorize with `public` and the policy reference.
fn nvpcr_calculate_signed_init_policy(public: &TpmtPublic) -> Result<Tpm2bDigest> {
    let policy_ref = tpm2_make_policy_ref(Some(INIT_POLICY_REF));
    let mut init_policy = vec![0; TPM2_SHA256_DIGEST_SIZE];
    tpm2_calculate_policy_authorize(public, Some(&policy_ref), &mut init_policy)?;
    Ok(init_policy)
}

/// What the first write takes.
struct NvPCRInitPolicy {
    digest: Tpm2bDigest,
    pcr_selection: TpmlPcrSelection,
    public: TpmtPublic,
    fingerprint: Vec<u8>,
    signature_json: Value,
}

/// A session that satisfies the write policy by the signed PCR policy.
fn nvpcr_open_init_session(c: &Tpm2Context, init: &NvPCRInitPolicy) -> Result<Tpm2Handle> {
    let session = tpm2_make_policy_session(c, None, None)?;
    tpm2_policy_authorize(
        c,
        &session,
        &init.pcr_selection,
        &init.public,
        Some(INIT_POLICY_REF),
        &init.fingerprint,
        Some(&init.signature_json),
    )?;
    tpm2_policy_or(c, &session, &nvpcr_policy_branches(&init.digest)?)?;
    Ok(session)
}

/// A session that satisfies the write policy because the index was written before.
fn nvpcr_open_extend_session(c: &Tpm2Context, init_policy: &Tpm2bDigest) -> Result<Tpm2Handle> {
    let session = tpm2_make_policy_session(c, None, None)?;
    tpm2_policy_nv_written(c, &session, true)?;
    tpm2_policy_or(c, &session, &nvpcr_policy_branches(init_policy)?)?;
    Ok(session)
}

/// Takes the index as it is if it is the one we want, and replaces it if it is an NvPCR for another key or an old one.
/// `ENOENT`: there is none. `ENOBUFS`: the TPM is full.
fn reuse_or_redefine_nvpcr_nv_index(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    exhausted: bool,
    public: &TpmsNvPublic,
) -> Result<(bool, Tpm2Handle)> {
    const OLD_EXPECTED_ATTRS: TPMA_NV = TPMA_NV_CLEAR_STCLEAR
        | TPMA_NV_OWNERWRITE
        | TPMA_NV_AUTHWRITE
        | TPMA_NV_OWNERREAD
        | TPMA_NV_AUTHREAD
        | TPMA_NV_EXTEND;

    let nv_index = public.nv_index;
    log_debug!(
        "Checking if there is an existing NV index 0x{nv_index:x} that can be reused as the requested NvPCR."
    );
    let Some((real, name, handle)) = tpm2_nv_index_to_handle(c, nv_index, session)
        .map_err(|e| log_debug_errno!(e, "Failed to acquire handle to NV index 0x{nv_index:x}"))?
    else {
        return Err(log_debug_synthetic!(
            Errno::ENOENT,
            "NV index 0x{nv_index:x} does not exist yet."
        ));
    };

    // The name covers all attributes. At the first use after boot TPMA_NV_WRITTEN is not set.
    let expected = tpm2_calculate_nv_index_name(public).inspect_err(|e| {
        log_debug_errno_field!(e, "Failed to compute expected NvPCR index name");
    })?;
    if expected == name {
        log_debug!(
            "NV index 0x{nv_index:x} for NvPCR already exists and not yet initialized, reusing."
        );
        return Ok((false, handle));
    }

    // Do not delete what is there if that does not help. Only the size of the data matters, the reference
    // implementation stores everything else with a fixed size.
    if exhausted
        && (public.attributes ^ real.attributes) & TPMA_NV_ORDERLY == 0
        && public.data_size > real.data_size
    {
        return Err(log_debug_synthetic!(
            Errno::ENOBUFS,
            "NV space is exhausted and undefining the existing NV index 0x{nv_index:x} won't free sufficient space to allocate the NvPCR."
        ));
    }

    let differs = |attributes: TPMA_NV| {
        (real.attributes ^ attributes) & !(TPMA_NV_WRITTEN | TPMA_NV_ORDERLY) != 0
    };
    if differs(public.attributes) && differs(OLD_EXPECTED_ATTRS) {
        return Err(log_debug_synthetic!(
            Errno::EEXIST,
            "Existing nvindex 0x{nv_index:x} does not have the attributes expected for a NvPCR."
        ));
    }

    log_debug!("Public info for nvindex 0x{nv_index:x} looks like an existing NvPCR, replacing.");
    tpm2_undefine_nv_index(c, session, nv_index, &handle).map_err(|e| {
        log_debug_errno_field!(e, "Failed to undefine existing nvindex 0x{nv_index:x}.")
    })?;
    let handle = nv_define_space(c, session, public).map_err(|rc| match rc.0 {
        TPM2_RC_NV_SPACE => {
            log_debug_synthetic!(
                Errno::ENOBUFS,
                "NV index space on TPM exhausted, cannot allocate NvPCR."
            )
        }
        _ => log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to allocate NvPCR index: {rc}"
        ),
    })?;
    Ok((true, handle))
}

fn define_nvpcr_nv_index(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    p: &NvPCRData,
    init_policy: &Tpm2bDigest,
) -> Result<Tpm2Handle> {
    let nv_index = p.nv_index;
    log_debug!("Allocating NvPCR index 0x{nv_index:x}.");

    let digest_size = tpm2_hash_alg_to_size(p.algorithm)?;
    // Orderly indexes are in RAM, the others are not, so each of the two can be exhausted without the other. As this
    // will not get better until the next boot, it is remembered.
    let exhausted_flag = if p.orderly {
        "/run/systemd/tpm2-nv-space-exhausted-orderly"
    } else {
        "/run/systemd/tpm2-nv-space-exhausted-non-orderly"
    };
    let remember_exhausted = || {
        if let Err(e) = touch(exhausted_flag) {
            log_debug_errno!(e, "Failed to create {exhausted_flag} flag file, ignoring");
        }
    };
    let log_done = |(new, handle): (bool, Tpm2Handle)| {
        let how = if new { "reallocated" } else { "reused" };
        log_debug!("NV index 0x{nv_index:x} successfully {how} for NvPCR.");
        handle
    };

    let public = TpmsNvPublic {
        nv_index,
        name_alg: p.algorithm,
        attributes: TPMA_NV_CLEAR_STCLEAR
            | if p.orderly { TPMA_NV_ORDERLY } else { 0 }
            | TPMA_NV_POLICYWRITE
            | TPMA_NV_OWNERREAD
            | TPMA_NV_AUTHREAD
            | TPMA_NV_EXTEND,
        auth_policy: nvpcr_calculate_write_policy(init_policy)?,
        data_size: digest_size as u16,
    };

    match nix::unistd::access(exhausted_flag, nix::unistd::AccessFlags::F_OK) {
        Ok(()) => {
            log_debug!(
                "TPM NV index space previously found exhausted ({exhausted_flag} exists), refusing to allocate {} NvPCR, but checking if it already exists.",
                if p.orderly { "orderly" } else { "non-orderly" }
            );
            return reuse_or_redefine_nvpcr_nv_index(c, session, true, &public)
                .map(log_done)
                .map_err(|e| {
                    let e = if e == Errno::ENOENT {
                        Errno::ENOBUFS
                    } else {
                        e
                    };
                    log_debug_synthetic!(
                        e,
                        "No existing NvPCR index 0x{nv_index:x} and NV space is exhausted."
                    )
                });
        }
        Err(Errno::ENOENT) => {}
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to check whether {exhausted_flag} exists, assuming it does not"
            );
        }
    }

    // It usually exists, since NV indexes survive a reboot.
    match reuse_or_redefine_nvpcr_nv_index(c, session, false, &public) {
        Ok(r) => return Ok(log_done(r)),
        Err(Errno::ENOBUFS) => {
            remember_exhausted();
            return Err(log_debug_synthetic!(
                Errno::ENOBUFS,
                "NV index space on TPM exhausted, cannot re-allocate NvPCR."
            ));
        }
        Err(Errno::ENOENT) => {}
        Err(e) => return Err(e),
    }

    match nv_define_space(c, session, &public) {
        Ok(handle) => {
            log_debug!("NV index 0x{nv_index:x} successfully allocated for NvPCR.");
            Ok(handle)
        }
        Err(Tss2Rc(TPM2_RC_NV_SPACE)) => {
            remember_exhausted();
            Err(log_debug_synthetic!(
                Errno::ENOBUFS,
                "NV index space on TPM exhausted, cannot allocate NvPCR."
            ))
        }
        // The lock that would prevent this is taken on a best-effort basis only.
        Err(Tss2Rc(TPM2_RC_NV_DEFINED)) => {
            log_debug!("NV index 0x{nv_index:x} was defined concurrently, checking it again.");
            reuse_or_redefine_nvpcr_nv_index(c, session, false, &public).map(|(_, handle)| handle)
        }
        Err(rc) => Err(log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to allocate NV index: {rc}"
        )),
    }
}

/// `ESTALE`: a PCR changed since the session was set up.
fn extend_nvpcr_nv_index(
    c: &Tpm2Context,
    nv_index: TPM2_HANDLE,
    nv_handle: &Tpm2Handle,
    policy_session: &Tpm2Handle,
    digest: &[u8],
) -> Result<()> {
    c.esys()
        .nv_extend(
            nv_handle.tr(),
            nv_handle.tr(),
            [Some(policy_session.tr()), None, None],
            digest,
        )
        .map_err(|rc| match rc.0 {
            TPM2_RC_PCR_CHANGED => {
                log_debug_synthetic!(Errno::ESTALE, "PCR changed while extending NV index.")
            }
            _ => log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to extend NV index: {rc}"),
        })?;
    log_debug!("Written hash {} to NV index 0x{nv_index:x}", hexmem(digest));
    Ok(())
}

fn nvpcr_extend_bytes(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    name: &str,
    data: &[u8],
    secret: &[u8],
    event_type: Option<Tpm2UserspaceEventType>,
    description: Option<&str>,
) -> Result<()> {
    let p = nvpcr_data_load(name)?;
    let nv_index = p.nv_index;

    // Before the measurement, so that nobody else gets in between it and its record.
    let log = tpm2_userspace_log_open();

    let init_policy = nvpcr_read_init_policy(name)?;
    let digest = measured_digest(p.algorithm, data, secret).ok_or_else(|| {
        log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Unsupported algorithm for NvPCR, refusing."
        )
    })?;

    let Some(nv_handle) = tpm2_index_to_handle(c, nv_index, session)
        .inspect_err(|_| log_debug!("Failed to acquire handle to NV index 0x{nv_index:x}."))?
    else {
        return Err(log_debug_synthetic!(
            Errno::ENODEV,
            "NvPCR '{name}' is anchored but its NV index 0x{nv_index:x} is no longer present on the TPM, refusing extend."
        ));
    };
    log_debug!("Successfully acquired handle to existing NV index 0x{nv_index:x}.");

    let policy_session = nvpcr_open_extend_session(c, &init_policy)?;
    let reset_marker = tpm2_userspace_log_dirty(log.as_ref());
    extend_nvpcr_nv_index(c, nv_index, &nv_handle, &policy_session, &digest)?;

    let values = [TpmtHa {
        hash_alg: p.algorithm,
        digest,
    }];
    let register = MeasuredRegister::NvPcr { nv_index, name };
    let _ = tpm2_userspace_log(
        log.as_ref(),
        &register,
        &values,
        event_type,
        description,
        reset_marker,
    );
    Ok(())
}

/// Measures into an NvPCR, which in the initrd is initialized if need be. `ENETDOWN` if it is not, and cannot be.
pub fn tpm2_nvpcr_extend_bytes(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    name: &str,
    data: &[u8],
    secret: &[u8],
    event_type: Option<Tpm2UserspaceEventType>,
    description: Option<&str>,
) -> Result<()> {
    let extend = || nvpcr_extend_bytes(c, session, name, data, secret, event_type, description);
    match extend() {
        Err(Errno::ENETDOWN) => {}
        r => return r,
    }
    if !in_initrd() {
        return Err(log_debug_errno_field!(
            Errno::ENETDOWN,
            "NvPCR is not initialized and lazy initialization is only available in the initrd, refusing."
        ));
    }
    tpm2_nvpcr_initialize(c, session, name).map_err(|e| match e {
        Errno::ENOKEY => Errno::ENETDOWN,
        _ => log_debug_errno!(e, "Failed to initialize NvPCR '{name}'"),
    })?;
    extend()
}

/// The hardware database knows TPMs where this does not work.
fn context_can_nvindex(c: &Tpm2Context) -> Result<bool> {
    let (driver, param) = c.tcti();
    if driver != "device" {
        log_debug!("Not checking udev database, because not using 'device' TCTI.");
        return Ok(true);
    }
    let d = Device::new_from_devname(param)
        .map_err(|e| log_debug_errno!(e, "Failed to acquire udev entry for device '{param}'"))?;
    match d.property_bool("TPM2_BROKEN_NVPCR") {
        Err(Errno::ENOENT) => {
            log_debug_errno_field!(
                Errno::ENOENT,
                "No TPM2_BROKEN_NVPCR property for '{param}', assuming NvPCRs work."
            );
            Ok(true)
        }
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to query TPM2_BROKEN_NVPCR for '{param}'"
        )),
        Ok(true) => {
            log_debug!(
                "TPM2_BROKEN_NVPCR property for '{param}' explicitly set, NvPCRs do not work."
            );
            Ok(false)
        }
        Ok(false) => {
            log_debug!(
                "TPM2_BROKEN_NVPCR property for '{param}' explicitly set to false, hence NvPCRs work."
            );
            Ok(true)
        }
    }
}

/// `ENOKEY` if the kernel image came without a public key, a signature, or one for our purpose.
fn nvpcr_init_policy_load(name: &str) -> Result<NvPCRInitPolicy> {
    let (public, fingerprint) = nvpcr_load_pcr_public_key().map_err(|e| match e {
        Errno::ENOENT => log_debug_synthetic!(
            Errno::ENOKEY,
            "No PCR public key available, cannot initialize NvPCR '{name}'."
        ),
        _ => e,
    })?;
    let signature_json = tpm2_load_pcr_signature(None).map_err(|e| match e {
        Errno::ENOENT => log_debug_synthetic!(
            Errno::ENOKEY,
            "No signed PCR policy available, cannot initialize NvPCR '{name}'."
        ),
        _ => log_debug_errno!(e, "Failed to load PCR signature for NvPCR initialization"),
    })?;

    // A signature for other PCR values than the current ones is a real error, to be found when it is used.
    let pcr_selection = tpm2_tpml_pcr_selection_from_mask(INIT_PCR_MASK, TPM2_ALG_SHA256);
    match find_signature(
        &signature_json,
        &pcr_selection,
        &fingerprint,
        Some(INIT_POLICY_REF),
        None,
    ) {
        Err(Errno::ENOSTR) => {
            return Err(log_debug_synthetic!(
                Errno::ENOKEY,
                "No signed PCR policy with reference '{INIT_POLICY_REF}' available, cannot initialize NvPCR '{name}'."
            ));
        }
        r => drop(r?),
    }

    let digest = nvpcr_calculate_signed_init_policy(&public)?;
    Ok(NvPCRInitPolicy {
        digest,
        pcr_selection,
        public,
        fingerprint,
        signature_json,
    })
}

/// The first write, of zeroes. The log stays marked as incomplete until the caller is done.
fn nvpcr_initializing_write(
    c: &Tpm2Context,
    p: &NvPCRData,
    init: &NvPCRInitPolicy,
    nv_handle: &Tpm2Handle,
    log: Option<&File>,
) -> Result<bool> {
    let zero = vec![0; tpm2_hash_alg_to_size(p.algorithm)?];
    let mut retries = INIT_RETRIES;
    loop {
        // We hold the lock on the log, but the kernel measures into PCRs as well (IMA).
        let policy_session = match nvpcr_open_init_session(c, init) {
            Err(Errno::EUCLEAN) if retries > 0 => {
                retries -= 1;
                continue;
            }
            r => r?,
        };
        let reset_marker = tpm2_userspace_log_dirty(log);
        match extend_nvpcr_nv_index(c, p.nv_index, nv_handle, &policy_session, &zero) {
            Ok(()) => return Ok(reset_marker),
            Err(Errno::ESTALE) => {
                let _ = tpm2_userspace_log_clean(log, reset_marker);
                if retries == 0 {
                    return Err(Errno::ESTALE);
                }
                retries -= 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Allocates the NV index of an NvPCR and makes it usable, false if that was done before. Only possible in the
/// initrd, `ENOKEY` elsewhere or if there is no signature that allows it.
pub fn tpm2_nvpcr_initialize(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    name: &str,
) -> Result<bool> {
    if !context_can_nvindex(c)? {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "TPM2 device does not support NvPCRs, not initializing."
        ));
    }
    let p = nvpcr_data_load(name)?;

    // Before we look for the file, so that nobody else does the same.
    let log = tpm2_userspace_log_open();

    let dfd = open_mkdir(AUTH_DIRECTORY, OFlag::O_CLOEXEC, 0o755)
        .map_err(|e| log_debug_errno!(e, "Failed to open directory '{AUTH_DIRECTORY}'"))?;
    let auth_fname = format!("{name}.auth");
    match access_nofollow_at(dfd.as_fd(), &auth_fname, libc::F_OK) {
        Ok(()) => {
            log_debug!("NvPCR '{name}' is already initialized.");
            return Ok(false);
        }
        Err(Errno::ENOENT) => {}
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to check if {AUTH_DIRECTORY}/{auth_fname} exists"
            ));
        }
    }
    if !in_initrd() {
        return Err(log_debug_synthetic!(
            Errno::ENOKEY,
            "NvPCR '{name}' is not initialized yet and initialization is only available in the initrd, refusing."
        ));
    }

    // The algorithm has to be the one of the signed policy, which is SHA256: neither systemd-measure nor the format of
    // the signatures nor our functions for policies know another.
    if p.algorithm != TPM2_ALG_SHA256 {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Only SHA256 is currently supported for NvPCR, refusing."
        ));
    }

    let init = nvpcr_init_policy_load(name)?;
    let nv_handle = define_nvpcr_nv_index(c, session, &p, &init.digest)?;
    log_debug!(
        "Successfully acquired handle to NV index 0x{:x}.",
        p.nv_index
    );

    let reset_marker = nvpcr_initializing_write(c, &p, &init, &nv_handle, log.as_ref())?;
    log_debug!("Successfully performed initializing write to NvPCR '{name}'.");

    let flags = WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC;
    write_string_file_at(dfd.as_fd(), &auth_fname, &hexmem(&init.digest), flags)
        .map_err(|e| log_debug_errno!(e, "Failed to write auth file"))?;
    let _ = tpm2_userspace_log_clean(log.as_ref(), reset_marker);
    // The measurement below locks it again.
    drop(log);

    // Only now, since the first write is part of the name.
    let nv_name = tpm2_get_name(c, &nv_handle)?;

    // Leaves a trace in a regular PCR. PCR 9 is the least bad one for that: it is hard to predict anyway, and with a
    // unified kernel image, the only case where we get here, what matters of it is in PCR 11, too.
    let banks = tpm2_get_good_pcr_banks_strv(c, 1 << TPM2_PCR_KERNEL_INITRD)
        .map_err(|e| log_error_errno!(e, "Could not verify PCR banks"))?;
    let word = format!("nvpcr-init:{name}:0x{:x}:{}", p.nv_index, hexmem(&nv_name));
    tpm2_pcr_extend_bytes(
        c,
        &banks,
        TPM2_PCR_KERNEL_INITRD,
        word.as_bytes(),
        &[],
        Some(Tpm2UserspaceEventType::NvpcrInit),
        Some(&word),
    )
    .map_err(|e| log_error_errno!(e, "Could not extend PCR {TPM2_PCR_KERNEL_INITRD}"))?;
    Ok(true)
}

/// The value, empty if the NvPCR is not initialized, the NV index and the priority.
pub fn tpm2_nvpcr_read(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    name: &str,
) -> Result<(Vec<u8>, u32, u64)> {
    if !tpm2_nvpcr_name_is_valid(name) {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Attempt to read from NvPCR with invalid name, refusing: {name}"
        ));
    }
    let p = nvpcr_data_load(name)?;
    let nv_index = p.nv_index;

    let auth_fname = format!("{AUTH_DIRECTORY}/{name}.auth");
    match access_nofollow(&auth_fname, libc::F_OK) {
        Err(Errno::ENOENT) => return Ok((Vec::new(), nv_index, p.priority)),
        r => r.map_err(|e| log_debug_errno!(e, "Failed to check if '{auth_fname}' exists"))?,
    }

    let nv_handle = tpm2_index_to_handle(c, nv_index, session).map_err(|e| {
        log_debug_errno_field!(e, "Failed to acquire handle to NV index 0x{nv_index:x}.")
    })?;
    log_debug!("Successfully acquired handle to NV index 0x{nv_index:x}.");
    let value = nv_handle
        .map(|h| tpm2_read_nv_index(c, None, nv_index, &h))
        .transpose()?
        .unwrap_or_default();
    Ok((value, nv_index, p.priority))
}
