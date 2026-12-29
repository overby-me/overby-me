//! The key that signs reports. There are three types of them, as JSON in the persistent directory:
//! - ordinary: a child of a persistent object, such as the EK, that is loaded when it is needed. We make one of these if
//!   there is no key.
//! - persistent: an object that is always in the TPM
//! - primary: one that is derived from a template and the seed of a hierarchy

use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{AT_FDCWD, OFlag};
use sd_basic::errno::errno_of;
use sd_basic::fileio::{WriteDataFileFlags, read_full_file_at, write_data_file_atomic_at};
use sd_basic::fs_util::{XOpenFlags, xopenat_lock_full};
use sd_basic::lock_util::LockType;
use sd_basic::tmpfile_util::{LinkTmpfileFlags, link_tmpfile_at, open_tmpfile_linkable_at};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, string_table};
use sd_shared::log_error_synthetic;
use sd_tpm2::tpm2_util::*;
use sd_tpm2::tss::*;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, FormatFlags, ParseFlags, Value, VariantType,
};

const PERSISTENT_DIR: &str = "/var/lib/systemd/report.sign.tpm2";
const RUNTIME_DIR: &str = "/run/systemd/report.sign.tpm2";

const KEY_FILE: &str = "default.key";

/// Whatever the one that verifies reports gave us to vouch for the key. We only pass it on, hence it is not called a
/// certificate.
const VOUCHER_FILE: &str = "default.voucher";

/// The key as the TPM saved it, so that it does not have to be loaded or derived again each time.
const KEY_CONTEXT_FILE: &str = "default.context";

string_table! {
    enum SigningKeyType {
        Ordinary = "ordinary",
        Persistent = "persistent",
        Primary = "primary",
    }
}

#[derive(Default)]
struct SigningKeyData {
    key_type: Option<SigningKeyType>,
    parent_handle: Vec<u8>,
    public: Vec<u8>,
    private: Vec<u8>,
    handle: Vec<u8>,
    hierarchy: TPM2_HANDLE,
    template: Vec<u8>,
}

fn dispatch_signing_key_type(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    key_type: &mut Option<SigningKeyType>,
) -> Result {
    json::dispatch_enum(name, v, flags, key_type, SigningKeyType::from_string)
}

/// `ENOENT` without a message if there is none.
fn load_signing_key_data(dir_fd: BorrowedFd<'_>) -> Result<SigningKeyData> {
    static DISPATCH_TABLE: &[DispatchField<SigningKeyData>] = sd_varlink::dispatch_table! { SigningKeyData;
        "type",         VariantType::String, dispatch_signing_key_type, key_type,      json::MANDATORY;
        "parentHandle", VariantType::String, json::dispatch_unbase64,   parent_handle, 0;
        "public",       VariantType::String, json::dispatch_unbase64,   public,        0;
        "private",      VariantType::String, json::dispatch_unbase64,   private,       0;
        "handle",       VariantType::String, json::dispatch_unbase64,   handle,        0;
        "hierarchy",    _,                   json::dispatch_uint32,     hierarchy,     0;
        "template",     VariantType::String, json::dispatch_unbase64,   template,      0;
    };
    let text = read_full_file_at(dir_fd, KEY_FILE).map_err(|e| match e {
        Errno::ENOENT => e,
        _ => log_error_errno!(e, "Failed to open TPM signing key data"),
    })?;
    let v = json::parse_file(&mut &text[..], None, ParseFlags::empty())
        .map_err(|e| log_error_errno!(e.errno, "Failed to load TPM signing key data"))?;
    let mut data = SigningKeyData::default();
    json::dispatch(
        &v,
        DISPATCH_TABLE,
        DispatchFlags::ALLOW_EXTENSIONS,
        &mut data,
    )?;
    Ok(data)
}

fn write_key_file(dir_fd: BorrowedFd<'_>, v: &Value) -> Result<()> {
    let (fd, temp) = open_tmpfile_linkable_at(dir_fd, KEY_FILE, OFlag::O_WRONLY | OFlag::O_CLOEXEC)
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to open signing key data file '{PERSISTENT_DIR}/{KEY_FILE}' for writing"
            )
        })?;
    let mut f = std::fs::File::from(fd);
    let r = json::dump(Some(v), FormatFlags::NEWLINE, &mut f)
        .and_then(|()| f.flush().map_err(|e| errno_of(&e)))
        .map_err(|e| log_error_errno!(e, "Failed to write signing key data"))
        .and_then(|()| {
            link_tmpfile_at(
                f.as_fd(),
                dir_fd,
                temp.as_deref(),
                KEY_FILE,
                LinkTmpfileFlags::SYNC,
            )
            .map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to move signing key data file '{PERSISTENT_DIR}/{KEY_FILE}' into place"
                )
            })
        });
    if r.is_err()
        && let Some(temp) = &temp
    {
        let _ = nix::unistd::unlinkat(
            dir_fd,
            temp.as_str(),
            nix::unistd::UnlinkatFlags::NoRemoveDir,
        );
    }
    r
}

/// Makes an ordinary key below the EK.
fn generate_key(c: &Tpm2Context, dir_fd: BorrowedFd<'_>) -> Result<()> {
    let template = tpm2_get_best_attestation_key_template(c)
        .map_err(|e| log_error_errno!(e, "Failed to get attestation key template"))?;
    let (_, ek) = tpm2_get_or_create_ek(c, None)
        .map_err(|e| log_error_errno!(e, "Failed to get handle to persistent EK"))?;
    let session = tpm2_open_ek_user_policy_session(c, None, &ek.handle, None)
        .map_err(|e| log_error_errno!(e, "Failed to open policy session for EK"))?;
    let (public, private) = tpm2_create(c, &ek.handle, session.as_ref(), &template, None)
        .map_err(|e| log_error_errno!(e, "Failed to create new ordinary signing key"))?;
    let parent_handle = tpm2_serialize(c, &ek.handle)
        .map_err(|e| log_error_errno!(e, "Failed to serialize EK handle"))?;
    let v = Builder::new()
        .string("type", SigningKeyType::Ordinary.as_str())
        .base64("parentHandle", &parent_handle)
        .base64("public", &tpm2_marshal_public(&public))
        .base64("private", &tpm2_marshal_private(&private))
        .build();
    write_key_file(dir_fd, &v)
}

fn recreate_primary_key(c: &Tpm2Context, data: &SigningKeyData) -> Result<Tpm2Handle> {
    if !matches!(data.hierarchy, TPM2_RH_OWNER | TPM2_RH_ENDORSEMENT) {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "Unsupported hierarchy for primary key"
        ));
    }
    let template = tpm2_unmarshal_public(&data.template)
        .map_err(|e| log_error_errno!(e, "Failed to unmarshal primary key template"))?;
    let (_, handle) = tpm2_create_primary(c, None, data.hierarchy, &template, None)
        .map_err(|e| log_error_errno!(e, "Failed to recreate primary signing key"))?;
    log_debug!("Acquired primary signing key handle.");
    Ok(handle)
}

fn acquire_persistent_key(c: &Tpm2Context, data: &SigningKeyData) -> Result<Tpm2Handle> {
    let handle = tpm2_deserialize(c, &data.handle)
        .and_then(|h| h.ok_or(Errno::EINVAL))
        .map_err(|e| log_error_errno!(e, "Failed to deserialize persistent signing key handle"))?;
    // There may be another object under that handle by now.
    let handle_name = tpm2_get_name(c, &handle)
        .map_err(|e| log_error_errno!(e, "Failed to get name of persistent signing key handle"))?;
    let (_, real_name, _) = tpm2_read_public(c, None, &handle).map_err(|e| {
        log_error_errno!(e, "Failed to read name of persistent signing key from TPM")
    })?;
    if handle_name != real_name {
        return Err(log_error_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Persistent signing key handle does not match object in TPM"
        ));
    }
    log_debug!("Acquired persistent signing key handle.");
    Ok(handle)
}

fn load_ordinary_key(c: &Tpm2Context, data: &SigningKeyData) -> Result<Tpm2Handle> {
    let parent = tpm2_deserialize(c, &data.parent_handle).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to deserialize ordinary signing key parent handle"
        )
    })?;
    let public = tpm2_unmarshal_public(&data.public)
        .map_err(|e| log_error_errno!(e, "Failed to unmarshal ordinary signing key public area"))?;
    let private = tpm2_unmarshal_private(&data.private).map_err(|e| {
        log_error_errno!(e, "Failed to unmarshal ordinary signing key private area")
    })?;
    let parent = parent.ok_or_else(|| {
        log_error_synthetic!(
            Errno::EINVAL,
            "Ordinary signing key lacks a parent, refusing."
        )
    })?;
    // The EK also salts the session. If it is not the one we know from the file, the TPM gets another session key, and
    // refuses.
    let session = tpm2_open_ek_user_policy_session(c, None, &parent, Some(&parent))
        .map_err(|e| log_error_errno!(e, "Failed to open policy session for EK"))?;
    let handle = tpm2_load(c, &parent, session.as_ref(), &public, &private)
        .map_err(|e| log_error_errno!(e, "Failed to load ordinary attestation key into the TPM"))?;
    log_debug!("Acquired ordinary signing key handle.");
    Ok(handle)
}

/// `None` if there is no saved context.
fn load_key_context(c: &Tpm2Context, dir_fd: BorrowedFd<'_>) -> Result<Option<Tpm2Handle>> {
    let buf = match read_full_file_at(dir_fd, KEY_CONTEXT_FILE) {
        Err(Errno::ENOENT) => return Ok(None),
        r => r.map_err(|e| log_error_errno!(e, "Failed to read saved signing key context"))?,
    };
    let context = tpm2_unmarshal_saved_handle_context(&buf)
        .map_err(|e| log_error_errno!(e, "Failed to unmarshal saved signing key context"))?;
    let (_, handle) = tpm2_load_saved_handle_context(c, &context)
        .map_err(|e| log_error_errno!(e, "Failed to load saved signing key context"))?;
    log_debug!("Acquired signing key handle from saved context.");
    Ok(Some(handle))
}

fn save_key_context(c: &Tpm2Context, dir_fd: BorrowedFd<'_>, handle: &Tpm2Handle) -> Result<()> {
    let context = tpm2_save_handle_context(c, handle)
        .map_err(|e| log_debug_errno!(e, "Failed to save signing key context"))?;
    let buf = tpm2_marshal_saved_handle_context(&context);
    write_data_file_atomic_at(dir_fd, KEY_CONTEXT_FILE, &buf, WriteDataFileFlags::empty())
        .map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to write saved signing key context to '{RUNTIME_DIR}/{KEY_CONTEXT_FILE}'"
            )
        })?;
    log_debug!("Saved signing key context to '{RUNTIME_DIR}/{KEY_CONTEXT_FILE}'.");
    Ok(())
}

/// Locked, since there is a process of us for each connection.
fn open_and_lock_directory(path: &str) -> Result<OwnedFd> {
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_CREAT;
    xopenat_lock_full(
        AT_FDCWD,
        path,
        flags,
        XOpenFlags::empty(),
        0o700,
        LockType::Bsd,
        libc::LOCK_EX,
    )
    .map_err(|e| log_error_errno!(e, "Failed to open and lock directory '{path}'"))
}

/// The key, and the voucher for it if there is one. Without either of them a key is made.
pub fn acquire_key_handle(c: &Tpm2Context) -> Result<(Tpm2Handle, Vec<u8>)> {
    let dir_fd = open_and_lock_directory(PERSISTENT_DIR)?;
    let runtime_dir_fd = open_and_lock_directory(RUNTIME_DIR)?;

    let voucher = match read_full_file_at(dir_fd.as_fd(), VOUCHER_FILE) {
        Ok(v) => Some(v),
        Err(Errno::ENOENT) => None,
        Err(e) => return Err(log_error_errno!(e, "Failed to read signing key voucher")),
    };
    let data = match load_signing_key_data(dir_fd.as_fd()) {
        Err(Errno::ENOENT) if voucher.is_none() => {
            generate_key(c, dir_fd.as_fd())
                .map_err(|e| log_error_errno!(e, "Failed to generate key"))?;
            load_signing_key_data(dir_fd.as_fd())?
        }
        r => r?,
    };

    let from_context_or =
        |make: fn(&Tpm2Context, &SigningKeyData) -> Result<Tpm2Handle>| -> Result<Tpm2Handle> {
            if let Some(handle) = load_key_context(c, runtime_dir_fd.as_fd())? {
                return Ok(handle);
            }
            let handle = make(c, &data)?;
            let _ = save_key_context(c, runtime_dir_fd.as_fd(), &handle);
            Ok(handle)
        };
    let handle = match data.key_type.ok_or(Errno::EINVAL)? {
        SigningKeyType::Ordinary => from_context_or(load_ordinary_key)?,
        SigningKeyType::Persistent => acquire_persistent_key(c, &data)?,
        SigningKeyType::Primary => from_context_or(recreate_primary_key)?,
    };
    Ok((handle, voucher.unwrap_or_default()))
}
