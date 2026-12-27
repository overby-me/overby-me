//! Objects: creating, loading and finding them, and their marshalled forms.

use std::os::fd::BorrowedFd;
use std::path::Path;

use sd_basic::fs_util::touch;
use sd_basic::random_util::{random_pool_size, random_write_entropy};
use sd_basic::time::{USEC_PER_MSEC, format_timespan, now};
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_shared::log_error_synthetic;

use super::context::*;
use super::{tpm2_log_debug_digest, tpm2_log_debug_name};
use crate::log_debug_synthetic;
use crate::tss::esys::Tr;
use crate::tss::mu::{Marshal, Reader, marshal_2b, put_2b, unmarshal_2b};
use crate::tss::*;

/// An object in the TPM with everything there is to know about it.
pub struct Tpm2Object {
    pub public: TpmtPublic,
    pub name: Tpm2bName,
    pub qname: Tpm2bName,
    pub handle: Tpm2Handle,
}

fn uptime() -> sd_basic::time::Usec {
    now(libc::CLOCK_MONOTONIC)
}

/// The public area, the name and the qualified name.
pub fn tpm2_read_public(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    handle: &Tpm2Handle,
) -> Result<(TpmtPublic, Tpm2bName, Tpm2bName)> {
    c.esys()
        .read_public(handle.tr(), [session.map(Tpm2Handle::tr), None, None])
        .map_err(|rc| {
            log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to read public info: {rc}")
        })
}

fn tpm2_read_nv_public(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    handle: &Tpm2Handle,
) -> Result<(TpmsNvPublic, Tpm2bName)> {
    c.esys()
        .nv_read_public(handle.tr(), [session.map(Tpm2Handle::tr), None, None])
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to read NV public info: {rc}"
            )
        })
}

/// Finds what is in the TPM under a persistent, transient or NV handle, `None` if there is nothing.
pub fn tpm2_index_to_handle(
    c: &Tpm2Context,
    index: TPM2_HANDLE,
    session: Option<&Tpm2Handle>,
) -> Result<Option<Tpm2Handle>> {
    let handle_type = (index >> 24) as TPM2_HT;
    let range = match handle_type {
        TPM2_HT_PERSISTENT | TPM2_HT_NV_INDEX | TPM2_HT_TRANSIENT => None,
        TPM2_HT_PCR => Some("PCR"),
        TPM2_HT_HMAC_SESSION | TPM2_HT_POLICY_SESSION => Some("session"),
        TPM2_HT_PERMANENT => Some("permanent"),
        _ => Some("unknown"),
    };
    if let Some(range) = range {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Invalid handle 0x{index:08x} (in {range} range)."
        ));
    }

    // The kernel's resource manager maps transient handles, but not in the list of handles that exist:
    // https://bugzilla.kernel.org/show_bug.cgi?id=218009
    if handle_type != TPM2_HT_TRANSIENT && !tpm2_get_capability_handle(c, index)? {
        log_debug!("TPM handle 0x{index:08x} not populated.");
        return Ok(None);
    }
    let tr = c
        .esys()
        .tr_from_tpm_public(index, [session.map(Tpm2Handle::tr), None, None])
        .map_err(|rc| {
            log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to read public info: {rc}")
        })?;
    Ok(Some(Tpm2Handle::new(c, tr, false)))
}

pub fn tpm2_object_index_to_handle(
    c: &Tpm2Context,
    index: TPM2_HANDLE,
    session: Option<&Tpm2Handle>,
) -> Result<Option<Tpm2Object>> {
    let Some(handle) = tpm2_index_to_handle(c, index, session)? else {
        return Ok(None);
    };
    let (public, name, qname) = tpm2_read_public(c, session, &handle)?;
    Ok(Some(Tpm2Object {
        public,
        name,
        qname,
        handle,
    }))
}

pub fn tpm2_nv_index_to_handle(
    c: &Tpm2Context,
    index: TPM2_HANDLE,
    session: Option<&Tpm2Handle>,
) -> Result<Option<(TpmsNvPublic, Tpm2bName, Tpm2Handle)>> {
    let Some(handle) = tpm2_index_to_handle(c, index, session)? else {
        return Ok(None);
    };
    let (public, name) = tpm2_read_nv_public(c, session, &handle)?;
    Ok(Some((public, name, handle)))
}

pub fn tpm2_index_from_handle(_c: &Tpm2Context, handle: &Tpm2Handle) -> Result<TPM2_HANDLE> {
    Ok(handle.tr().handle())
}

pub fn tpm2_get_name(_c: &Tpm2Context, handle: &Tpm2Handle) -> Result<Tpm2bName> {
    let name = handle.tr().name();
    tpm2_log_debug_name(&name, "Object name");
    Ok(name)
}

pub fn tpm2_marshal_saved_handle_context(context: &TpmsContext) -> Vec<u8> {
    context.to_bytes()
}

/// Reads a structure that has to fill the data.
fn unmarshal_all<T>(
    data: &[u8],
    what: &str,
    what_data: &str,
    read: impl FnOnce(&mut Reader<'_>) -> crate::tss::mu::Result<T>,
) -> Result<T> {
    let mut r = Reader::new(data);
    let v = read(&mut r).map_err(|rc| {
        log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to unmarshal {what}: {rc}")
    })?;
    if !r.is_empty() {
        return Err(log_error_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Garbage at end of {what_data} data."
        ));
    }
    Ok(v)
}

pub fn tpm2_unmarshal_saved_handle_context(data: &[u8]) -> Result<TpmsContext> {
    unmarshal_all(
        data,
        "saved context structure",
        "saved context structure",
        |r| r.get(),
    )
}

pub fn tpm2_load_saved_handle_context(
    c: &Tpm2Context,
    context: &TpmsContext,
) -> Result<(Tpm2bName, Tpm2Handle)> {
    let tr = c.esys().context_load(context).map_err(|rc| {
        log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to load handle context: {rc}"
        )
    })?;
    let handle = Tpm2Handle::new(c, tr, true);
    Ok((tpm2_get_name(c, &handle)?, handle))
}

pub fn tpm2_save_handle_context(c: &Tpm2Context, handle: &Tpm2Handle) -> Result<TpmsContext> {
    c.esys().context_save(handle.tr()).map_err(|rc| {
        log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to save handle context: {rc}"
        )
    })
}

/// Copies a transient object to a persistent handle, the first free one if that is 0. False if there is an object
/// already.
pub(super) fn tpm2_persist_handle(
    c: &Tpm2Context,
    transient_handle: &Tpm2Handle,
    session: Option<&Tpm2Handle>,
    persistent_handle_index: TPM2_HANDLE,
) -> Result<bool> {
    let requested = if persistent_handle_index == 0 {
        TPM2_PERSISTENT_FIRST..=TPM2_PERSISTENT_LAST
    } else if persistent_handle_index & TPM2_HR_RANGE_MASK == TPM2_HR_PERSISTENT {
        persistent_handle_index..=persistent_handle_index
    } else {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Handle not in persistent range: 0x{persistent_handle_index:x}"
        ));
    };
    let password = Tr::password();
    let sessions = [Some(session_or_password(session, &password)), None, None];
    for index in requested {
        match c.esys().evict_control(
            &Tr::permanent(TPM2_RH_OWNER),
            transient_handle.tr(),
            sessions,
            index,
        ) {
            Ok(_) => return Ok(true),
            Err(rc) if rc.0 & !TPM2_RC_N_MASK == TPM2_RC_BAD_AUTH => {
                return Err(log_debug_synthetic!(
                    Errno::EDEADLK,
                    "Authorization failure while attempting to persist handle."
                ));
            }
            Err(Tss2Rc(TPM2_RC_NV_DEFINED)) => {}
            Err(rc) => {
                return Err(log_debug_synthetic!(
                    Errno::ENOTRECOVERABLE,
                    "Failed to persist handle: {rc}"
                ));
            }
        }
    }
    Ok(false)
}

const TPM2_CREDIT_RANDOM_FLAG_PATH: &str = "/run/systemd/tpm-rng-credited";

/// Adds random numbers of the TPM to the pool of the kernel, so that a key made from that pool is as good as either
/// source. We do not trust the TPM enough to credit them as entropy.
pub(super) fn tpm2_credit_random(c: &Tpm2Context) -> Result<()> {
    if Path::new(TPM2_CREDIT_RANDOM_FLAG_PATH).exists() {
        log_debug!("Not adding TPM2 entropy to the kernel random pool again.");
        return Ok(());
    }

    let t = uptime();
    let mut done = 0;
    let mut rps = random_pool_size();
    while rps > 0 {
        // Every TPM can do 32 bytes at once, the size of an AES-256 key.
        let buffer = c
            .esys()
            .get_random([None; 3], rps.min(32) as u16)
            .map_err(|rc| {
                log_debug_synthetic!(
                    Errno::ENOTRECOVERABLE,
                    "Failed to acquire entropy from TPM: {rc}"
                )
            })?;
        if buffer.is_empty() {
            return Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Zero-sized entropy returned from TPM."
            ));
        }
        random_write_entropy(None::<BorrowedFd<'_>>, &buffer, false)
            .map_err(|e| log_debug_errno!(e, "Failed to write entropy to kernel"))?;
        done += buffer.len();
        rps = rps.saturating_sub(buffer.len());
    }
    log_debug!(
        "Added {done} bytes of TPM2 entropy to the kernel random pool in {}.",
        format_timespan(uptime() - t, 0)
    );
    if let Err(e) = touch(TPM2_CREDIT_RANDOM_FLAG_PATH) {
        log_debug_errno!(
            e,
            "Failed to touch '{TPM2_CREDIT_RANDOM_FLAG_PATH}', ignoring"
        );
    }
    Ok(())
}

pub fn tpm2_get_policy_digest(c: &Tpm2Context, session: &Tpm2Handle) -> Result<Tpm2bDigest> {
    log_debug!("Acquiring policy digest.");
    let digest = c
        .esys()
        .policy_get_digest(session.tr(), [None; 3])
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to get policy digest from TPM: {rc}"
            )
        })?;
    tpm2_log_debug_digest(&digest, "Session policy digest");
    Ok(digest)
}

pub fn tpm2_create_primary(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    hierarchy: TPM2_HANDLE,
    template: &TpmtPublic,
    sensitive: Option<&TpmsSensitiveCreate>,
) -> Result<(TpmtPublic, Tpm2Handle)> {
    log_debug!("Creating primary key on TPM.");
    let ts = uptime();
    let password = Tr::password();
    let sessions = [Some(session_or_password(session, &password)), None, None];
    let none = TpmsSensitiveCreate::default();
    let (tr, public) = c
        .esys()
        .create_primary(
            &Tr::permanent(hierarchy),
            sessions,
            sensitive.unwrap_or(&none),
            template,
        )
        .map_err(|rc| {
            if rc.0 & !TPM2_RC_N_MASK == TPM2_RC_BAD_AUTH {
                return log_debug_synthetic!(
                    Errno::EDEADLK,
                    "Authorization failure while attempting to create primary key."
                );
            }
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to generate primary key in TPM: {rc}"
            )
        })?;
    log_debug!(
        "Successfully created primary key on TPM in {}.",
        format_timespan(uptime() - ts, USEC_PER_MSEC)
    );
    Ok((public, Tpm2Handle::new(c, tr, true)))
}

/// Whatever the template has as unique value is ignored.
pub fn tpm2_create(
    c: &Tpm2Context,
    parent: &Tpm2Handle,
    session: Option<&Tpm2Handle>,
    template: &TpmtPublic,
    sensitive: Option<&TpmsSensitiveCreate>,
) -> Result<(TpmtPublic, Tpm2bPrivate)> {
    log_debug!("Creating object on TPM.");
    let ts = uptime();
    let mut template = template.clone();
    template.unique = empty_unique(&template);
    let password = Tr::password();
    let sessions = [Some(session_or_password(session, &password)), None, None];
    let none = TpmsSensitiveCreate::default();
    let (private, public) = c
        .esys()
        .create(parent.tr(), sessions, sensitive.unwrap_or(&none), &template)
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to generate object in TPM: {rc}"
            )
        })?;
    log_debug!(
        "Successfully created object on TPM in {}.",
        format_timespan(uptime() - ts, USEC_PER_MSEC)
    );
    Ok((public, private))
}

pub(super) fn empty_unique(public: &TpmtPublic) -> TpmuPublicId {
    match public.parameters {
        TpmuPublicParms::KeyedHash { .. } => TpmuPublicId::KeyedHash(Vec::new()),
        TpmuPublicParms::SymCipher { .. } => TpmuPublicId::Sym(Vec::new()),
        TpmuPublicParms::Rsa { .. } => TpmuPublicId::Rsa(Vec::new()),
        TpmuPublicParms::Ecc { .. } => TpmuPublicId::Ecc(TpmsEccPoint::default()),
    }
}

/// TPM2_RC_IS_FOREIGN_KEY(): the key was wrapped for another parent, or came from another template.
fn is_foreign_key(rc: Tss2Rc) -> bool {
    matches!(
        rc.0 & !(TPM2_RC_N_MASK | 0x040),
        TPM2_RC_INTEGRITY | TPM2_RC_SIZE
    )
}

pub fn tpm2_load(
    c: &Tpm2Context,
    parent: &Tpm2Handle,
    session: Option<&Tpm2Handle>,
    public: &TpmtPublic,
    private: &[u8],
) -> Result<Tpm2Handle> {
    log_debug!("Loading object into TPM.");
    let password = Tr::password();
    let sessions = [Some(session_or_password(session, &password)), None, None];
    let tr = c
        .esys()
        .load(parent.tr(), sessions, private, public)
        .map_err(|rc| match rc {
            Tss2Rc(TPM2_RC_LOCKOUT) => {
                log_debug_synthetic!(
                    Errno::ENOLCK,
                    "TPM2 device is in dictionary attack lockout mode."
                )
            }
            rc if is_foreign_key(rc) => {
                log_debug_synthetic!(
                    Errno::EREMOTE,
                    "Key invalid or does not belong to current TPM."
                )
            }
            rc => log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to load key into TPM: {rc}"),
        })?;
    Ok(Tpm2Handle::new(c, tr, true))
}

/// Loads a key that is not in a hierarchy. A TPM allows the private part only in the null hierarchy.
pub fn tpm2_load_external(
    c: &Tpm2Context,
    session: Option<&Tpm2Handle>,
    public: &TpmtPublic,
    private: Option<&TpmtSensitive>,
) -> Result<Tpm2Handle> {
    log_debug!("Loading external key into TPM.");
    let hierarchy = if private.is_some() {
        TPM2_RH_NULL
    } else {
        TPM2_RH_OWNER
    };
    let tr = c
        .esys()
        .load_external(
            [session.map(Tpm2Handle::tr), None, None],
            private,
            public,
            hierarchy,
        )
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to load public key into TPM: {rc}"
            )
        })?;
    Ok(Tpm2Handle::new(c, tr, true))
}

#[expect(
    clippy::too_many_arguments,
    reason = "the same parameters as upstream's function"
)]
pub fn tpm2_import(
    c: &Tpm2Context,
    parent: &Tpm2Handle,
    session: Option<&Tpm2Handle>,
    public: &TpmtPublic,
    private: &[u8],
    seed: &[u8],
    encryption_key: &[u8],
    symmetric: &TpmtSymDef,
) -> Result<Tpm2bPrivate> {
    log_debug!("Importing key into TPM.");
    let password = Tr::password();
    let sessions = [Some(session_or_password(session, &password)), None, None];
    c.esys()
        .import(
            parent.tr(),
            sessions,
            encryption_key,
            public,
            private,
            seed,
            symmetric,
        )
        .map_err(|rc| {
            if is_foreign_key(rc) {
                return log_debug_synthetic!(
                    Errno::EREMOTE,
                    "Key invalid or does not belong to current TPM."
                );
            }
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to import key into TPM: {rc}"
            )
        })
}

pub fn tpm2_marshal_private(private: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    put_2b(&mut v, private);
    v
}

pub fn tpm2_unmarshal_private(data: &[u8]) -> Result<Tpm2bPrivate> {
    unmarshal_all(data, "private key", "private key marshal", |r| {
        r.tpm2b(TPM2B_PRIVATE_MAX)
    })
}

pub fn tpm2_marshal_public(public: &TpmtPublic) -> Vec<u8> {
    marshal_2b(public)
}

pub fn tpm2_unmarshal_public(data: &[u8]) -> Result<TpmtPublic> {
    unmarshal_all(data, "public key", "public key marshal", unmarshal_2b)
}

pub fn tpm2_marshal_nv_public(nv_public: &TpmsNvPublic) -> Vec<u8> {
    marshal_2b(nv_public)
}

pub fn tpm2_unmarshal_nv_public(data: &[u8]) -> Result<TpmsNvPublic> {
    unmarshal_all(
        data,
        "NV public structure",
        "NV public structure marshal",
        unmarshal_2b,
    )
}

#[cfg(test)]
#[path = "../tests/keys.rs"]
mod tests;
