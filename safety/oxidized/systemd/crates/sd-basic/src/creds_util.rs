//! `src/shared/creds-util.c`: reading credentials, and encrypting them with the host key, a TPM2, both or none.
//! Whatever involves a TPM2 fails with `EOPNOTSUPP` in a program that has not installed a [`Tpm2Hook`].

use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;
use std::time::Duration;

use aes_gcm::aead::AeadInOut;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, Tag};
use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fstat};

use crate::blockdev_util::fd_is_encrypted;
use crate::chattr_util::{ChattrApplyFlags, chattr_secret};
use crate::copy::{CopyFlags, copy_file_at};
use crate::efi_api::efi_has_tpm2;
use crate::efivars::is_efi_secure_boot;
use crate::env_util::{secure_getenv, secure_getenv_bool};
use crate::errno::errno_of;
use crate::fd_util::{AT_FDCWD, FDNAME_MAX, fdname_is_valid};
use crate::fileio::{ReadFullFileFlags, read_full_fd, read_full_file_full};
use crate::fs_util::open_mkdir;
use crate::hexdecoct::{base64mem, unbase64mem};
use crate::hmac::hmac_sha256;
use crate::id128::{Id128, sd_id128_get_machine, sd_id128_get_machine_app_specific};
use crate::initrd_util::in_first_boot;
use crate::io_util::loop_write;
use crate::json::{Map, ParseFlags, Value, json};
use crate::memory_util::Erased;
use crate::mkdir::{mkdir_p_label, mkdir_parents};
use crate::parse_util::parse_boolean;
use crate::path_util::{
    NAME_MAX, filename_is_valid, path_is_absolute, path_is_normalized, path_join,
    path_split_prefix_filename,
};
use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key};
use crate::random_util::{crypto_random_bytes, crypto_random_bytes_allocate_iovec};
use crate::recurse_dir::{RecurseDirFlags, readdir_all};
use crate::sha256::{SHA256_DIGEST_SIZE, Sha256};
use crate::stat_util::{fd_is_temporary_fs, stat_verify_regular};
use crate::string_util::yes_no;
use crate::time::{USEC_INFINITY, Usec, format_timestamp, now};
use crate::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, link_tmpfile_at, open_tmpfile_linkable_at,
};
use crate::tpm2_util::{Tpm2Support, tpm2_support_full};
use crate::user_util::{UID_INVALID, getpwuid_malloc, uid_is_valid};
use crate::{Errno, Result};

pub const CREDENTIAL_NAME_MAX: usize = FDNAME_MAX;
/// Of a single credential.
pub const CREDENTIAL_SIZE_MAX: usize = 1024 * 1024;
/// Of all credentials of a service, which are kept in memory that cannot be swapped out.
pub const CREDENTIALS_TOTAL_SIZE_MAX: usize = CREDENTIAL_SIZE_MAX;
/// Leaves plenty of space for headers and TPM2 key material.
pub const CREDENTIAL_ENCRYPTED_SIZE_MAX: usize = CREDENTIAL_SIZE_MAX + 128 * 1024;

pub const SYSTEM_CREDENTIALS_DIRECTORY: &str = "/run/credentials/@system";
pub const ENCRYPTED_SYSTEM_CREDENTIALS_DIRECTORY: &str = "/run/credentials/@encrypted";

/// Names of credentials are file names, and can be names of descriptors too.
pub fn credential_name_valid(s: &str) -> bool {
    filename_is_valid(s) && fdname_is_valid(s)
}

/// Much stricter than fnmatch(): only a `*` at the end, and no other special characters.
pub fn credential_glob_valid(s: &str) -> bool {
    match s.find(['*', '?', '[', ']']) {
        None => credential_name_valid(s),
        Some(0) if s == "*" => true,
        Some(n) => &s[n..] == "*" && n <= NAME_MAX + 1 && credential_name_valid(&s[..n]),
    }
}

/// `ENXIO` if the variable is not set.
fn get_credentials_dir_internal(envvar: &str) -> Result<String> {
    let e = secure_getenv(envvar).ok_or(Errno::ENXIO)?;
    if path_is_absolute(&e) && path_is_normalized(&e) {
        Ok(e)
    } else {
        Err(Errno::EINVAL)
    }
}

/// Where the credentials of this service are, `ENXIO` if it has none.
pub fn get_credentials_dir() -> Result<String> {
    get_credentials_dir_internal("CREDENTIALS_DIRECTORY")
}

pub fn get_encrypted_credentials_dir() -> Result<String> {
    get_credentials_dir_internal("ENCRYPTED_CREDENTIALS_DIRECTORY")
}

pub fn open_credentials_dir() -> Result<OwnedFd> {
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    nix::fcntl::open(get_credentials_dir()?.as_str(), flags, Mode::empty())
}

fn or_default(r: Result<String>, default: &str) -> Result<String> {
    if r == Err(Errno::ENXIO) {
        Ok(default.to_owned())
    } else {
        r
    }
}

/// Where credentials passed to the system are. The variable is only for debugging.
pub fn get_system_credentials_dir() -> Result<String> {
    let r = get_credentials_dir_internal("SYSTEMD_SYSTEM_CREDENTIALS_DIRECTORY");
    or_default(r, SYSTEM_CREDENTIALS_DIRECTORY)
}

pub fn get_encrypted_system_credentials_dir() -> Result<String> {
    let r = get_credentials_dir_internal("SYSTEMD_ENCRYPTED_SYSTEM_CREDENTIALS_DIRECTORY");
    or_default(r, ENCRYPTED_SYSTEM_CREDENTIALS_DIRECTORY)
}

/// For services. `ENXIO` if no credentials were passed at all, `ENOENT` if not this one.
pub fn read_credential(name: &str) -> Result<Vec<u8>> {
    if !credential_name_valid(name) {
        return Err(Errno::EINVAL);
    }
    let path = path_join(&[&get_credentials_dir()?, name]);
    read_full_file_full(AT_FDCWD, &path, None, None, ReadFullFileFlags::SECURE, None)
}

fn credential_to_string(data: Vec<u8>) -> Result<String> {
    if data.contains(&0) {
        return Err(Errno::EBADMSG);
    }
    String::from_utf8(data).map_err(|_e| Errno::EBADMSG)
}

/// `EBADMSG` for a credential that is not text.
pub fn read_credential_string(name: &str) -> Result<String> {
    read_credential(name).and_then(credential_to_string)
}

/// For generators and PID 1, i.e. what does not get its credentials decrypted by somebody else.
/// Unlike [`read_credential`] it logs errors, and returns `None` if there is no such credential.
pub fn read_credential_with_decryption(name: &str) -> Result<Option<Vec<u8>>> {
    read_credential_with_decryption_full(name, false)
}

/// The same with a string as the result, in which a NUL byte is `EBADMSG`. What is not UTF-8 is
/// replaced, so that it does not pass for something valid.
pub fn read_credential_with_decryption_string(name: &str) -> Result<Option<String>> {
    Ok(read_credential_with_decryption_full(name, true)?
        .map(|data| String::from_utf8_lossy(&data).into_owned()))
}

fn read_credential_with_decryption_full(name: &str, is_string: bool) -> Result<Option<Vec<u8>>> {
    let refuse = |data: &[u8]| is_string && data.contains(&0);
    if !credential_name_valid(name) {
        crate::log_error!("Invalid credential name: {name}");
        return Err(Errno::EINVAL);
    }
    let unencrypted = match read_credential(name) {
        Ok(data) if refuse(&data) => Err(Errno::EBADMSG),
        r => r,
    };
    match unencrypted {
        Ok(data) => return Ok(Some(data)),
        Err(Errno::ENXIO | Errno::ENOENT) => {}
        Err(e) => {
            return Err(crate::log_error_errno!(
                e,
                "Failed to read unencrypted credential '{name}'"
            ));
        }
    }
    let d = match get_encrypted_credentials_dir() {
        Ok(d) => d,
        Err(Errno::ENXIO) => return Ok(None),
        Err(e) => {
            return Err(crate::log_error_errno!(
                e,
                "Failed to determine encrypted credentials directory"
            ));
        }
    };
    let flags = ReadFullFileFlags::SECURE
        | ReadFullFileFlags::UNBASE64
        | ReadFullFileFlags::FAIL_WHEN_LARGER;
    let path = path_join(&[&d, name]);
    let data = match read_full_file_full(
        AT_FDCWD,
        &path,
        None,
        Some(CREDENTIAL_ENCRYPTED_SIZE_MAX),
        flags,
        None,
    ) {
        Ok(data) => data,
        Err(Errno::ENOENT) => return Ok(None),
        Err(Errno::E2BIG) => {
            crate::log_error_errno_field!(
                Errno::E2BIG,
                "Encrypted credential '{name}' exceeds the size limit."
            );
            return Err(Errno::E2BIG);
        }
        Err(e) => {
            return Err(crate::log_error_errno!(
                e,
                "Failed to read or Base64-decode encrypted credential '{name}'"
            ));
        }
    };
    let uid = nix::unistd::getuid().as_raw();
    let decrypt = if nix::unistd::geteuid().is_root() {
        decrypt_credential_and_warn
    } else {
        ipc_decrypt_credential
    };
    let decrypted = decrypt(
        Some(name),
        now(libc::CLOCK_REALTIME),
        uid,
        &data,
        CredentialFlags::ANY_SCOPE,
    )?;
    if refuse(&decrypted) {
        return Err(crate::log_full_synthetic!(
            crate::log::LOG_ERR,
            Errno::EBADMSG,
            "Decrypted credential '{name}' contains embedded NUL bytes, refusing."
        ));
    }
    Ok(Some(decrypted))
}

/// Replaces the values for which there is a credential. Returns whether there is one for all of
/// them, or the first error, after which the others are still read.
pub fn read_credential_strings_many<const N: usize>(
    names: [&str; N],
    values: &mut [Option<String>; N],
) -> Result<bool> {
    let mut ret = Ok(true);
    for (name, value) in names.iter().zip(values) {
        match read_credential_string(name) {
            Ok(s) => *value = Some(s),
            Err(Errno::ENXIO) => return Ok(false),
            Err(Errno::ENOENT) => ret = ret.map(|_| false),
            Err(e) => ret = ret.and(Err(e)),
        }
    }
    ret
}

/// False if there is no such credential.
pub fn read_credential_bool(name: &str) -> Result<bool> {
    match read_credential_string(name) {
        Ok(s) => parse_boolean(&s),
        Err(Errno::ENXIO | Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The password of the user, and whether it is hashed.
pub fn get_credential_user_password(username: &str) -> Result<(String, bool)> {
    let read = |kind: &str| {
        let cn = format!("passwd.{kind}-password.{username}");
        read_credential_string(&cn).map_err(|e| (cn, e))
    };
    let r = match read("hashed") {
        Ok(password) => Ok((password, true)),
        Err((_, Errno::ENOENT)) => read("plaintext").map(|password| (password, false)),
        Err(e) => Err(e),
    };
    r.map_err(|(cn, e)| crate::log_debug_errno!(e, "Couldn't read credential '{cn}', ignoring"))
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct CredentialSecretFlags: u32 {
        const GENERATE = 1 << 0;
        const WARN_NOT_ENCRYPTED = 1 << 1;
        /// Fail with `ENOMEDIUM` instead of keeping the key where it gets lost.
        const FAIL_ON_TEMPORARY_FS = 1 << 2;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct CredentialFlags: u32 {
        /// Accept the null key even if there is a TPM.
        const ALLOW_NULL = 1 << 0;
        /// Refuse the null key even if SecureBoot is off.
        const REFUSE_NULL = 1 << 1;
        /// Decrypt credentials of the system as well as of users.
        const ANY_SCOPE = 1 << 2;
        /// Only for the `ipc_` functions.
        const IPC_ALLOW_INTERACTIVE = 1 << 3;
    }
}

crate::string_table! {
    /// When to accept a credential that is encrypted with the null key.
    pub enum CredentialBootPolicy {
        Strict = "strict",
        Tofu = "tofu",
        Relaxed = "relaxed",
        Off = "off",
    }
}

pub fn credential_boot_policy_accepts_null(
    policy: CredentialBootPolicy,
    first_boot: bool,
    have_tpm2: bool,
    secure_boot: bool,
) -> bool {
    match policy {
        CredentialBootPolicy::Strict => false,
        CredentialBootPolicy::Tofu => first_boot || !have_tpm2,
        CredentialBootPolicy::Relaxed => !secure_boot || !have_tpm2,
        CredentialBootPolicy::Off => true,
    }
}

macro_rules! key_types {
    ($($(#[$meta:meta])* $name:ident = $id:literal: $($trait:ident)*;)*) => {
        $($(#[$meta])* pub const $name: Id128 = Id128::make($id);)*
        const KEY_TYPES: &[(Id128, &[KeyTrait])] = &[$(($name, &[$(KeyTrait::$trait),*])),*];
    };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyTrait {
    /// Not stored, but stands for whatever is the best available.
    Auto,
    /// Bound to a user.
    Scoped,
    RequiresHost,
    WantsHost,
    RequiresTpm2,
    WantsTpm2,
    /// With a public key for signed PCR policies. The automatic types use one if they find it.
    RequiresPk,
    /// With the storage root key it was sealed with. The automatic types always have it.
    RequiresPinnedSrk,
}

// The names say what the key is derived from: a file on the host, a secret of the TPM2, which may
// be bound to signed PCR policies (PK) and to a storage root key (SRK), or nothing at all.
key_types! {
    CRED_AES256_GCM_BY_HOST = "5a1c6a86df9d4096b1d5a65e0862f19a": RequiresHost;
    CRED_AES256_GCM_BY_HOST_SCOPED = "55b9ed1d38594d43a8319d2ebb332ac6": RequiresHost Scoped;
    CRED_AES256_GCM_BY_TPM2_HMAC = "0c7cc07b117645919c4b0bea08bc20fe": RequiresTpm2;
    CRED_AES256_GCM_BY_TPM2_HMAC_WITH_PK = "faf7eb9341e3412ca1a436f95a29362f": RequiresTpm2 RequiresPk;
    CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC = "93a894094874449090caf2fc93cab553": RequiresHost RequiresTpm2;
    CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_SCOPED =
        "ef4ac13679a9480ea7db68897f9f165d": RequiresHost RequiresTpm2 Scoped;
    CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_WITH_PK =
        "af4950a849134eb1a73846304ff30c05": RequiresHost RequiresTpm2 RequiresPk;
    CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_WITH_PK_SCOPED =
        "adbc4ca3efb64201ba881b6f2e4095ea": RequiresHost RequiresTpm2 RequiresPk Scoped;
    CRED_AES256_GCM_BY_TPM2_HMAC_PINNED_SRK =
        "d4062dfb71ad4c86804b40ef1180f1fc": RequiresTpm2 RequiresPinnedSrk;
    CRED_AES256_GCM_BY_TPM2_HMAC_WITH_PK_PINNED_SRK =
        "5e2d5c7603724eaf843c6fb5f64098f5": RequiresTpm2 RequiresPk RequiresPinnedSrk;
    CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_PINNED_SRK =
        "1414258818a240cd900bce862db5c7b9": RequiresHost RequiresTpm2 RequiresPinnedSrk;
    CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_SCOPED_PINNED_SRK =
        "2a1f877a4275431ab3f9ed1f5d8f6601": RequiresHost RequiresTpm2 RequiresPinnedSrk Scoped;
    CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_WITH_PK_PINNED_SRK =
        "afbfeaaceb6a4a3795419d135c47f37b": RequiresHost RequiresTpm2 RequiresPk RequiresPinnedSrk;
    CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_WITH_PK_SCOPED_PINNED_SRK =
        "16e492949f94400286758f94b7c52bc7": RequiresHost RequiresTpm2 RequiresPk RequiresPinnedSrk Scoped;
    /// Neither confidential nor authentic, but the integrity is still checked.
    CRED_AES256_GCM_BY_NULL = "058469daf6f54324800549da0f8ea2fb": ;

    /// Host key if on physical media and TPM2 if there is one, but at least one of them.
    CRED_AUTO = "a219cb0785b24c04b16d18cab9d2ee01": Auto WantsHost WantsTpm2;
    /// Best kind of TPM2 key.
    CRED_AUTO_TPM2 = "45f3a67e0c124256a4ee75eb44c65a6f": Auto RequiresTpm2;
    CRED_AUTO_HOST_AND_TPM2 = "daf67a60d3eb47b3a9be2fd5fec21522": Auto RequiresHost RequiresTpm2;
    /// TPM2 if there is one, else the null key.
    CRED_AUTO_INITRD = "02dc8ede3a0243aba9ec549c05e6a071": Auto WantsTpm2;
    CRED_AUTO_SCOPED = "238896856f74488a9c786f6ab0e73b6a": Auto WantsHost WantsTpm2 Scoped;
}

fn key_has(key: Id128, t: KeyTrait) -> bool {
    KEY_TYPES
        .iter()
        .any(|(id, traits)| *id == key && traits.contains(&t))
}

pub fn cred_key_is_auto(key: Id128) -> bool {
    key_has(key, KeyTrait::Auto)
}

/// A type that can occur in a file.
pub fn cred_key_is_valid(key: Id128) -> bool {
    KEY_TYPES.iter().any(|(id, _)| *id == key) && !cred_key_is_auto(key)
}

pub fn cred_key_is_scoped(key: Id128) -> bool {
    key_has(key, KeyTrait::Scoped)
}

pub fn cred_key_requires_host(key: Id128) -> bool {
    key_has(key, KeyTrait::RequiresHost)
}

pub fn cred_key_wants_host(key: Id128) -> bool {
    key_has(key, KeyTrait::WantsHost)
}

pub fn cred_key_requires_tpm2(key: Id128) -> bool {
    key_has(key, KeyTrait::RequiresTpm2)
}

pub fn cred_key_requires_tpm2_pk(key: Id128) -> bool {
    key_has(key, KeyTrait::RequiresPk)
}

/// Which TPM2 to use, and what to bind a credential to.
#[derive(Clone, Copy, Debug, Default)]
pub struct Tpm2Parameters<'a> {
    /// `None` is the one of the system.
    pub device: Option<&'a str>,
    /// The PCRs that have to keep their current values.
    pub hash_pcr_mask: u32,
    /// The key for signed PCR policies. `None` looks for one, which need not exist.
    pub pubkey_path: Option<&'a str>,
    /// The PCRs that signed policies are about, `None` is the one for the kernel.
    pub pubkey_pcr_mask: Option<u32>,
    /// The signatures of such policies, for decryption. `None` looks for them.
    pub signature_path: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tpm2PublicKeyUse {
    No,
    IfAvailable,
    Required,
}

#[derive(Clone, Copy, Debug)]
pub struct Tpm2SealRequest<'a> {
    pub device: Option<&'a str>,
    pub hash_pcr_mask: u32,
    pub pubkey: Tpm2PublicKeyUse,
    pub pubkey_path: Option<&'a str>,
    pub pubkey_pcr_mask: u32,
    /// Whether to seal with the storage root key and to return it, or with a key made from the legacy template.
    pub pinned_srk: bool,
}

/// A random secret, and what a TPM2 needs to tell it again: all of this is for the headers.
#[derive(Debug, Default)]
pub struct Tpm2SealedKey {
    pub key: Erased,
    pub blob: Vec<u8>,
    pub policy_hash: Vec<u8>,
    pub pcr_bank: u16,
    pub primary_alg: u16,
    /// In PEM format, empty if there is none.
    pub pubkey: Vec<u8>,
    pub srk: Vec<u8>,
}

pub enum Tpm2SealError {
    /// Has been logged.
    Preparing(Errno),
    /// The TPM2 is there but does not work. Automatic key types go on without it.
    Sealing(Errno),
}

/// The contents of the headers. What a credential does not have is empty or 0.
#[derive(Clone, Copy, Debug)]
pub struct Tpm2UnsealRequest<'a> {
    pub device: Option<&'a str>,
    pub hash_pcr_mask: u32,
    pub pcr_bank: u16,
    pub pubkey: &'a [u8],
    pub pubkey_pcr_mask: u32,
    pub signature: Option<&'a Value>,
    pub primary_alg: u16,
    pub blob: &'a [u8],
    pub policy_hash: &'a [u8],
    pub srk: &'a [u8],
}

/// What a TPM2 does for credentials. `sd_tpm2::creds_hook::install()` sets it: this crate cannot depend on that one.
pub struct Tpm2Hook {
    pub seal: fn(&Tpm2SealRequest<'_>) -> std::result::Result<Tpm2SealedKey, Tpm2SealError>,
    /// Logs errors.
    pub unseal: fn(&Tpm2UnsealRequest<'_>) -> Result<Erased>,
    /// The JSON object in this file, or in the default one. `ENOENT` if there is none.
    pub load_pcr_signature: fn(Option<&str>) -> Result<Value>,
}

static TPM2_HOOK: OnceLock<Tpm2Hook> = OnceLock::new();

/// Without effect if there is one already.
pub fn install_tpm2_hook(hook: Tpm2Hook) {
    let _ = TPM2_HOOK.set(hook);
}

fn tpm2_hook() -> Result<&'static Tpm2Hook> {
    TPM2_HOOK.get().ok_or_else(|| {
        crate::log_error!("Credential requires TPM2 support, but TPM2 support not available.");
        Errno::EOPNOTSUPP
    })
}

const CREDENTIAL_HOST_SECRET_SIZE: usize = 4096;
const CREDENTIAL_APP_ID: Id128 = Id128::make("d3acecba0dad4cdfb8c9381528936c58");
/// The machine ID, hashed, precedes the key, so that a copy of the file is not used on another
/// machine by accident.
const SECRET_OFFSET: usize = 16;

fn warn_not_encrypted(fd: BorrowedFd<'_>, flags: CredentialSecretFlags, path: &str) {
    if !flags.contains(CredentialSecretFlags::WARN_NOT_ENCRYPTED) {
        return;
    }
    match fd_is_encrypted(fd) {
        Ok(true) => {}
        Ok(false) => crate::log_warning!(
            "Credential secret file '{path}' is not located on encrypted media, using anyway."
        ),
        Err(e) => {
            crate::log_full_errno_field!(
                crate::log::LOG_DEBUG,
                e,
                "Failed to determine if credential secret file '{path}' is encrypted."
            );
        }
    }
}

fn make_credential_host_secret(
    dfd: BorrowedFd<'_>,
    machine_id: Id128,
    flags: CredentialSecretFlags,
    dirname: &str,
    filename: &str,
) -> Result<Erased> {
    let (fd, t) = open_tmpfile_linkable_at(dfd, filename, OFlag::O_CLOEXEC | OFlag::O_WRONLY)
        .map_err(|e| {
            crate::log_debug_errno!(
                e,
                "Failed to create temporary file for credential host secret"
            )
        })?;
    let mut cleanup = TmpfileCleanup::new(dfd, t.clone());
    if let Err(e) = chattr_secret(fd.as_fd(), ChattrApplyFlags::empty()) {
        crate::log_debug_errno!(
            e,
            "Failed to set file attributes for secrets file, ignoring"
        );
    }
    let mut buf = Erased::from(vec![0; SECRET_OFFSET + CREDENTIAL_HOST_SECRET_SIZE]);
    buf[..SECRET_OFFSET].copy_from_slice(&machine_id.bytes);
    crypto_random_bytes(&mut buf[SECRET_OFFSET..])?;
    loop_write(fd.as_fd(), &buf)?;
    nix::sys::stat::fchmod(&fd, Mode::S_IRUSR)?;
    warn_not_encrypted(fd.as_fd(), flags, &path_join(&[dirname, filename]));
    link_tmpfile_at(
        fd.as_fd(),
        dfd,
        t.as_deref(),
        filename,
        LinkTmpfileFlags::SYNC,
    )
    .map_err(|e| crate::log_debug_errno!(e, "Failed to link host key into place"))?;
    cleanup.disarm();
    Ok(buf[SECRET_OFFSET..].to_vec().into())
}

/// The key in /var/lib/systemd/credential.secret, or where `$SYSTEMD_CREDENTIAL_SECRET` says.
pub fn get_credential_host_secret(flags: CredentialSecretFlags) -> Result<Erased> {
    let machine_id = sd_id128_get_machine_app_specific(CREDENTIAL_APP_ID)?;

    let (dirname, filename) = match secure_getenv("SYSTEMD_CREDENTIAL_SECRET") {
        None => (
            "/var/lib/systemd".to_owned(),
            "credential.secret".to_owned(),
        ),
        Some(e) => {
            if !path_is_normalized(&e) || !path_is_absolute(&e) {
                return Err(Errno::EINVAL);
            }
            match path_split_prefix_filename(&e)? {
                (Some(dirname), filename, false) => (dirname, filename),
                _ => return Err(Errno::EINVAL),
            }
        }
    };
    let _ = mkdir_parents(&dirname, 0o755);
    let dfd = open_mkdir(&dirname, OFlag::O_CLOEXEC, 0o755).map_err(|e| {
        crate::log_debug_errno!(e, "Failed to create or open directory '{dirname}'")
    })?;
    let dfd = dfd.as_fd();

    if flags.contains(CredentialSecretFlags::FAIL_ON_TEMPORARY_FS)
        && fd_is_temporary_fs(dfd)
            .map_err(|e| crate::log_debug_errno!(e, "Failed to check directory '{dirname}'"))?
    {
        crate::log_debug!("Directory '{dirname}' is on a temporary file system, refusing.");
        return Err(Errno::ENOMEDIUM);
    }

    let path = path_join(&[&dirname, &filename]);
    let refuse = |e: Errno, why: &str| {
        crate::log_debug!("{path} {why}");
        Err(e)
    };
    // Whenever somebody else changes the file under our feet this starts again.
    for _ in 0..3 {
        let open_flags = OFlag::O_CLOEXEC | OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_NOFOLLOW;
        let fd = match nix::fcntl::openat(dfd, filename.as_str(), open_flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) if flags.contains(CredentialSecretFlags::GENERATE) => {
                match make_credential_host_secret(dfd, machine_id, flags, &dirname, &filename) {
                    Err(Errno::EEXIST) => {
                        crate::log_debug!(
                            "Credential secret {path} appeared while we were creating it, rereading."
                        );
                        continue;
                    }
                    r => {
                        return r.map_err(|e| {
                            crate::log_debug_errno!(e, "Failed to create credential secret {path}")
                        });
                    }
                }
            }
            Err(e) => return Err(crate::log_debug_errno!(e, "Failed to open {path}")),
        };
        let stat = || fstat(&fd).map_err(|e| crate::log_debug_errno!(e, "Failed to stat {path}"));
        let st = stat()?;
        stat_verify_regular(&st)
            .map_err(|e| crate::log_debug_errno!(e, "{path} is not a regular file"))?;
        if st.st_nlink == 0 {
            continue;
        }
        if st.st_nlink > 1 {
            // Then the check whether it was deleted would not work.
            return refuse(Errno::EPERM, "has too many links, refusing.");
        }
        if st.st_mode & 0o7777 != 0o400 {
            return refuse(Errno::EPERM, "has permissive access mode, refusing.");
        }
        let l = st.st_size as usize;
        if l < SECRET_OFFSET + 1 {
            return refuse(Errno::EINVAL, "is too small, refusing.");
        }
        if l > 16 * 1024 * 1024 {
            return refuse(Errno::E2BIG, "is too big, refusing.");
        }
        let f = read_full_fd(fd.as_fd(), None, None, ReadFullFileFlags::SECURE)
            .map_err(|e| crate::log_debug_errno!(e, "Failed to read {path}"))?;
        let f = Erased::from(f);
        if f.len() != l {
            return refuse(Errno::EIO, "changed while it was read.");
        }
        if f[..SECRET_OFFSET] == machine_id.bytes {
            warn_not_encrypted(fd.as_fd(), flags, &path);
            return Ok(f[SECRET_OFFSET..].to_vec().into());
        }

        crate::log_notice!("'{path}' comes from a different machine ID, deleting.");
        // With the lock we are the only one to delete it.
        // SAFETY: plain system call on a descriptor we own.
        Errno::result(unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&fd), libc::LOCK_EX) })
            .map_err(|e| crate::log_debug_errno!(e, "Failed to flock {path}"))?;
        match stat()?.st_nlink {
            0 => continue,
            1 => {}
            _ => return refuse(Errno::EPERM, "unexpectedly has too many links."),
        }
        nix::unistd::unlinkat(
            dfd,
            filename.as_str(),
            nix::unistd::UnlinkatFlags::NoRemoveDir,
        )
        .map_err(|e| crate::log_debug_errno!(e, "Failed to unlink {path}"))?;
    }
    crate::log_debug!("All attempts to create secret store in {dirname} failed.");
    Err(Errno::EIO)
}

// An encrypted credential consists of, each aligned to 8 bytes:
//
//  - the main header, which says what the key is derived from, and has the IV
//  - headers about the TPM2 key, if there is one
//  - for the types bound to a user another one with flags
//  - encrypted: a header with name and time stamps, followed by the data
//  - the tag, which also authenticates the headers
const HEADER_SIZE: usize = 32;
/// PCR mask, bank and algorithm of the primary key, sizes of the blob and the policy hash, which follow
const TPM2_HEADER_SIZE: usize = 20;
/// PCR mask and size of the public key, which follows
const TPM2_PUBLIC_KEY_HEADER_SIZE: usize = 12;
/// Size of the storage root key, which follows
const TPM2_PINNED_SRK_HEADER_SIZE: usize = 4;
const SCOPED_HEADER_SIZE: usize = 8;
const METADATA_HEADER_SIZE: usize = 20;
const KEY_SIZE: usize = SHA256_DIGEST_SIZE;
/// GCM is a stream cipher.
const BLOCK_SIZE: u32 = 1;
const IV_SIZE: usize = 12;
const TAG_SIZE: usize = 16;
/// For the parts of variable size, to refuse invalid ones early.
const CREDENTIAL_FIELD_SIZE_MAX: usize = 16 * 1024;
const PUBLIC_KEY_MAX: usize = 1024 * 1024;
const TPM2_PCR_KERNEL_BOOT: u32 = 11;
const TPM2_PCRS_MAX: u32 = 24;
const TPM2_HASH_ALGORITHMS: [u16; 4] = [0x4, 0xb, 0xc, 0xd];
const TPM2_ASYMMETRIC_ALGORITHMS: [u16; 2] = [0x1, 0x23];
/// UID, user name and machine ID.
const SCOPE_HASH_DATA_BASE_FLAGS: u64 = 1 << 0 | 1 << 1 | 1 << 2;

fn align8(n: usize) -> usize {
    n.next_multiple_of(8)
}

fn le32(b: &[u8], at: usize) -> usize {
    u32::from_le_bytes(std::array::from_fn(|i| b[at + i])) as usize
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(std::array::from_fn(|i| b[at + i]))
}

/// The encryption key. Without any of the keys it is a fixed one, which is the null key.
fn derive_key(
    host_key: Option<&Erased>,
    tpm2_key: Option<&Erased>,
    uid: libc::uid_t,
) -> Result<Erased> {
    let mut hash = Sha256::new();
    for key in [host_key, tpm2_key].into_iter().flatten() {
        hash.process_bytes(key);
    }
    let key = Erased::from(hash.finish().to_vec());
    if !uid_is_valid(uid) {
        return Ok(key);
    }

    let pw = getpwuid_malloc(uid)
        .map_err(|e| crate::log_error_errno!(e, "Failed to resolve UID {uid}"))?;
    let mid = sd_id128_get_machine()
        .map_err(|e| crate::log_error_errno!(e, "Failed to read machine ID"))?;
    let mut d = SCOPE_HASH_DATA_BASE_FLAGS.to_le_bytes().to_vec();
    d.extend_from_slice(&uid.to_le_bytes());
    d.extend_from_slice(&mid.bytes);
    d.extend_from_slice(pw.name.as_bytes());
    d.push(0);
    Ok(hmac_sha256(&key, d).to_vec().into())
}

/// [`encrypt_credential_full`] with the defaults for a TPM2.
pub fn encrypt_credential_and_warn(
    with_key: Id128,
    name: Option<&str>,
    timestamp: Usec,
    not_after: Usec,
    uid: libc::uid_t,
    input: &[u8],
    flags: CredentialFlags,
) -> Result<Vec<u8>> {
    encrypt_credential_full(
        with_key,
        name,
        timestamp,
        not_after,
        &Tpm2Parameters::default(),
        uid,
        input,
        flags,
    )
}

/// Whether the kernel has a TPM2 for us, and whether the firmware has to have used it as well.
fn tpm2_supported(firmware: bool) -> bool {
    let mut need = Tpm2Support::SUBSYSTEM | Tpm2Support::DRIVER;
    need.set(Tpm2Support::FIRMWARE, firmware);
    tpm2_support_full(need).contains(need)
}

/// A new key that a TPM2 seals. `None` if the type needs none, or wants one but there is no TPM2 that works.
#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream has the assertion about the sizes too"
)]
fn seal_tpm2_key(with_key: Id128, tpm2: &Tpm2Parameters<'_>) -> Result<Option<Tpm2SealedKey>> {
    let hook = if cred_key_requires_tpm2(with_key) {
        tpm2_hook()?
    } else if let Some(hook) = TPM2_HOOK
        .get()
        .filter(|_| key_has(with_key, KeyTrait::WantsTpm2))
    {
        if !tpm2_supported(false) {
            crate::log_debug!(
                "System lacks TPM2 support or running in a container, not attempting to use TPM2."
            );
            return Ok(None);
        }
        hook
    } else {
        return Ok(None);
    };

    // Without a firmware that supports TPM2s nothing measures the kernel, which is what the signed policies are about.
    let pubkey = if cred_key_requires_tpm2_pk(with_key) {
        Tpm2PublicKeyUse::Required
    } else if cred_key_is_auto(with_key) && tpm2_supported(true) {
        Tpm2PublicKeyUse::IfAvailable
    } else {
        Tpm2PublicKeyUse::No
    };
    let request = Tpm2SealRequest {
        device: tpm2.device,
        hash_pcr_mask: tpm2.hash_pcr_mask,
        pubkey,
        pubkey_path: tpm2.pubkey_path,
        pubkey_pcr_mask: tpm2.pubkey_pcr_mask.unwrap_or(1 << TPM2_PCR_KERNEL_BOOT),
        pinned_srk: cred_key_is_auto(with_key) || key_has(with_key, KeyTrait::RequiresPinnedSrk),
    };
    match (hook.seal)(&request) {
        Ok(key) => {
            assert!(
                [&key.blob, &key.policy_hash, &key.srk]
                    .iter()
                    .all(|v| v.len() <= CREDENTIAL_FIELD_SIZE_MAX),
                "the TPM2 sealed something that decrypting would refuse as too large"
            );
            Ok(Some(key))
        }
        Err(Tpm2SealError::Preparing(e)) => Err(e),
        Err(Tpm2SealError::Sealing(e)) => {
            if with_key == CRED_AUTO_INITRD {
                crate::log_warning!(
                    "TPM2 present and used, but we didn't manage to talk to it. \
                     Credential will be refused if SecureBoot is enabled."
                );
            } else if with_key != CRED_AUTO && with_key != CRED_AUTO_SCOPED {
                return Err(crate::log_error_errno!(e, "Failed to seal to TPM2"));
            }
            crate::log_notice_errno!(e, "TPM2 sealing didn't work, continuing without TPM2");
            Ok(None)
        }
    }
}

/// The type to use for an automatic one, `None` if there is no key.
fn settle_key_type(with_key: Id128, host: bool, tpm2: Option<&Tpm2SealedKey>) -> Option<Id128> {
    let scoped = cred_key_is_scoped(with_key);
    Some(match tpm2.map(|t| !t.pubkey.is_empty()) {
        Some(true) if host && scoped => {
            CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_WITH_PK_SCOPED_PINNED_SRK
        }
        Some(true) if host => CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_WITH_PK_PINNED_SRK,
        Some(false) if host && scoped => CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_SCOPED_PINNED_SRK,
        Some(false) if host => CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_PINNED_SRK,
        Some(true) if !scoped => CRED_AES256_GCM_BY_TPM2_HMAC_WITH_PK_PINNED_SRK,
        Some(false) if !scoped => CRED_AES256_GCM_BY_TPM2_HMAC_PINNED_SRK,
        None if host && scoped => CRED_AES256_GCM_BY_HOST_SCOPED,
        None if host => CRED_AES256_GCM_BY_HOST,
        None if with_key == CRED_AUTO_INITRD => CRED_AES256_GCM_BY_NULL,
        _ => return None,
    })
}

fn put_tpm2_headers(
    output: &mut Vec<u8>,
    key: &Tpm2SealedKey,
    hash_pcr_mask: u32,
    pubkey_pcr_mask: u32,
) {
    let size = |v: &[u8]| (v.len() as u32).to_le_bytes();
    output.extend_from_slice(&u64::from(hash_pcr_mask).to_le_bytes());
    output.extend_from_slice(&key.pcr_bank.to_le_bytes());
    output.extend_from_slice(&key.primary_alg.to_le_bytes());
    output.extend_from_slice(&size(&key.blob));
    output.extend_from_slice(&size(&key.policy_hash));
    output.extend_from_slice(&key.blob);
    output.extend_from_slice(&key.policy_hash);
    output.resize(align8(output.len()), 0);
    if !key.pubkey.is_empty() {
        output.extend_from_slice(&u64::from(pubkey_pcr_mask).to_le_bytes());
        output.extend_from_slice(&size(&key.pubkey));
        output.extend_from_slice(&key.pubkey);
        output.resize(align8(output.len()), 0);
    }
    if !key.srk.is_empty() {
        output.extend_from_slice(&size(&key.srk));
        output.extend_from_slice(&key.srk);
        output.resize(align8(output.len()), 0);
    }
}

/// With an automatic key type the best available one is chosen. The name and the times (or
/// `USEC_INFINITY`) are checked when the credential is decrypted.
#[expect(
    clippy::too_many_arguments,
    reason = "the same ones as upstream's function"
)]
pub fn encrypt_credential_full(
    with_key: Id128,
    name: Option<&str>,
    timestamp: Usec,
    not_after: Usec,
    tpm2: &Tpm2Parameters<'_>,
    uid: libc::uid_t,
    input: &[u8],
    flags: CredentialFlags,
) -> Result<Vec<u8>> {
    if !cred_key_is_valid(with_key) && !cred_key_is_auto(with_key) {
        crate::log_error!("Invalid key type: {with_key}");
        return Err(Errno::EINVAL);
    }
    if let Some(name) = name.filter(|n| !credential_name_valid(n)) {
        crate::log_error!("Invalid credential name: {name}");
        return Err(Errno::EINVAL);
    }
    if not_after != USEC_INFINITY && timestamp != USEC_INFINITY && not_after <= timestamp {
        crate::log_error!(
            "Credential is invalidated before or when it becomes valid ({not_after} <= {timestamp})."
        );
        return Err(Errno::EINVAL);
    }
    if let Some(name) = name {
        crate::log_debug!("Including credential name '{name}' in encrypted credential.");
    }
    for (what, t) in [("timestamp", timestamp), ("not-after timestamp", not_after)] {
        if let Some(t) = format_timestamp(t).filter(|_| t != USEC_INFINITY) {
            crate::log_debug!("Including {what} '{t}' in encrypted credential.");
        }
    }

    let scoped = cred_key_is_scoped(with_key);
    if scoped && !uid_is_valid(uid) {
        crate::log_error!("Scoped credential key type {with_key} selected, but no UID specified.");
        return Err(Errno::EINVAL);
    }

    let wants_host = cred_key_wants_host(with_key);
    let mut host_key = None;
    if wants_host || cred_key_requires_host(with_key) {
        let mut secret_flags =
            CredentialSecretFlags::GENERATE | CredentialSecretFlags::WARN_NOT_ENCRYPTED;
        secret_flags.set(CredentialSecretFlags::FAIL_ON_TEMPORARY_FS, wants_host);
        match get_credential_host_secret(secret_flags) {
            Ok(key) => host_key = Some(key),
            Err(e @ Errno::ENOMEDIUM) if wants_host => {
                crate::log_full_errno_field!(
                    crate::log::LOG_DEBUG,
                    e,
                    "Credential host secret location on temporary file system, not using."
                );
            }
            Err(e) => {
                return Err(crate::log_error_errno!(
                    e,
                    "Failed to determine local credential host secret"
                ));
            }
        }
    }
    let tpm2_key = seal_tpm2_key(with_key, tpm2)?;

    let id = if !cred_key_is_auto(with_key) {
        with_key
    } else {
        settle_key_type(with_key, host_key.is_some(), tpm2_key.as_ref()).ok_or_else(|| {
            crate::log_error!(
                "TPM2 not available and host key located on temporary file system, no encryption key available."
            );
            Errno::ENOTRECOVERABLE
        })?
    };
    if id == CRED_AES256_GCM_BY_NULL {
        if flags.contains(CredentialFlags::REFUSE_NULL) {
            crate::log_error!("Attempted to encrypt with null key, but this is disallowed.");
            return Err(Errno::EHWPOISON);
        }
        if !flags.contains(CredentialFlags::ALLOW_NULL) {
            crate::log_warning!(
                "Using a null key for encryption and signing. Confidentiality or authenticity will not be provided."
            );
        }
    }

    let key = derive_key(
        host_key.as_ref(),
        tpm2_key.as_ref().map(|t| &t.key),
        if scoped { uid } else { UID_INVALID },
    )?;
    let iv = crypto_random_bytes_allocate_iovec(IV_SIZE)
        .map_err(|e| crate::log_error_errno!(e, "Failed to acquired randomized IV"))?;

    let mut output = id.bytes.to_vec();
    for n in [KEY_SIZE as u32, BLOCK_SIZE, IV_SIZE as u32, TAG_SIZE as u32] {
        output.extend_from_slice(&n.to_le_bytes());
    }
    output.extend_from_slice(&iv);
    output.resize(align8(output.len()), 0);
    if let Some(key) = &tpm2_key {
        let pubkey_pcr_mask = tpm2.pubkey_pcr_mask.unwrap_or(1 << TPM2_PCR_KERNEL_BOOT);
        put_tpm2_headers(&mut output, key, tpm2.hash_pcr_mask, pubkey_pcr_mask);
    }
    if scoped {
        output.extend_from_slice(&SCOPE_HASH_DATA_BASE_FLAGS.to_le_bytes());
    }

    let name = name.unwrap_or_default();
    let mut data = Vec::with_capacity(align8(METADATA_HEADER_SIZE + name.len()) + input.len());
    data.extend_from_slice(&timestamp.to_le_bytes());
    data.extend_from_slice(&not_after.to_le_bytes());
    data.extend_from_slice(&(name.len() as u32).to_le_bytes());
    data.extend_from_slice(name.as_bytes());
    data.resize(align8(data.len()), 0);
    data.extend_from_slice(input);

    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_e| Errno::EINVAL)?;
    let nonce = Nonce::try_from(&iv[..]).map_err(|_e| Errno::EINVAL)?;
    let tag = cipher
        .encrypt_inout_detached(&nonce, &output, data.as_mut_slice().into())
        .map_err(|_e| {
            crate::log_error!("Failed to encrypt data");
            Errno::EIO
        })?;
    output.extend_from_slice(&data);
    output.extend_from_slice(&tag);

    if !input.is_empty() {
        let base64_size = (output.len() * 4).div_ceil(3);
        crate::log_debug!(
            "Input of {} bytes grew to output of {base64_size} bytes (+{:2}%).",
            input.len(),
            base64_size * 100 / input.len() - 100
        );
    }
    Ok(output)
}

fn query_credential_boot_policy() -> CredentialBootPolicy {
    static CACHED: OnceLock<CredentialBootPolicy> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let default = CredentialBootPolicy::Relaxed;
        match proc_cmdline_get_key("systemd.credentials_boot_policy", ProcCmdlineFlags::STRIP_RD_PREFIX) {
            Ok(None) => default,
            Ok(Some(value)) => CredentialBootPolicy::from_string(&value).unwrap_or_else(|| {
                crate::log_warning!("Invalid systemd.credentials_boot_policy= value '{value}', ignoring.");
                default
            }),
            Err(e) => {
                crate::log_debug_errno!(
                    e,
                    "Failed to read systemd.credentials_boot_policy= from kernel command line, ignoring"
                );
                default
            }
        }
    })
}

/// The null key exists for initrds of systems without a TPM2, which have nothing to bind
/// credentials to. Where there is a TPM2, and SecureBoot, somebody could use it to pass off his
/// own credentials as trusted ones.
fn check_null_key_policy(flags: CredentialFlags) -> Result {
    if flags.contains(CredentialFlags::REFUSE_NULL) {
        crate::log_error!("Credential uses null key, but that's not allowed, refusing.");
        return Err(Errno::EHWPOISON);
    }
    if flags.contains(CredentialFlags::ALLOW_NULL) {
        return Ok(());
    }
    let policy = query_credential_boot_policy();
    let (have_tpm2, secure_boot) = (efi_has_tpm2(), is_efi_secure_boot());
    let first_boot = in_first_boot() == Ok(true);
    if !credential_boot_policy_accepts_null(policy, first_boot, have_tpm2, secure_boot) {
        crate::log_error!(
            "Credential uses null key, but systemd.credentials_boot_policy={policy} refuses it here \
             (TPM2={}, SecureBoot={}, first boot={}).",
            yes_no(have_tpm2),
            yes_no(secure_boot),
            yes_no(first_boot)
        );
        return Err(Errno::EHWPOISON);
    }
    if have_tpm2 && !first_boot {
        crate::log_warning!(
            "Credential uses null key intended for use when TPM2 is absent, but TPM2 is present! \
             Accepting anyway, under systemd.credentials_boot_policy={policy}."
        );
    } else {
        crate::log_debug!(
            "Credential uses null key, accepted under systemd.credentials_boot_policy={policy}."
        );
    }
    Ok(())
}

/// Whether to fail a check, which a variable can turn off for debugging.
fn validation_enabled(variable: &str) -> bool {
    secure_getenv_bool(variable).unwrap_or_else(|e| {
        if e != Errno::ENXIO {
            crate::log_debug_errno!(e, "Failed to parse ${variable}");
        }
        true
    })
}

/// [`decrypt_credential_full`] with the defaults for a TPM2.
pub fn decrypt_credential_and_warn(
    validate_name: Option<&str>,
    validate_timestamp: Usec,
    uid: libc::uid_t,
    input: &[u8],
    flags: CredentialFlags,
) -> Result<Vec<u8>> {
    decrypt_credential_full(
        validate_name,
        validate_timestamp,
        &Tpm2Parameters::default(),
        uid,
        input,
        flags,
    )
}

fn load_pcr_signature(path: Option<&str>) -> Result<Value> {
    (tpm2_hook()?.load_pcr_signature)(path).map_err(|e| match e {
        Errno::ENOENT => {
            crate::log_error_errno!(Errno::EHOSTDOWN, "Couldn't find PCR signature file")
        }
        Errno::EBADMSG => {
            crate::log_error_errno_field!(e, "PCR signature file is malformed.");
            e
        }
        _ => crate::log_error_errno!(e, "Failed to load PCR signature"),
    })
}

/// Unseals the key that the headers at `p` are about. Returns where they end, too.
fn unseal_tpm2_key(
    id: Id128,
    input: &[u8],
    mut p: usize,
    device: Option<&str>,
    signature: Option<&Value>,
) -> Result<(Erased, usize)> {
    let bad = |why: &str| {
        crate::log_error!("{why}");
        Errno::EBADMSG
    };
    let hook = tpm2_hook()?;
    let after = |p: usize, header: usize, size: usize| {
        let end = p + align8(header + size);
        let need = end + minimum_size_after(id, header);
        if input.len() < need {
            Err(bad("Encrypted file too short."))
        } else {
            Ok(end)
        }
    };
    let pcr_mask = |p: usize, zero_allowed: bool| {
        let valid = |m: &u32| *m < 1 << TPM2_PCRS_MAX && (*m != 0 || zero_allowed);
        match u32::try_from(le64(input, p)).ok().filter(valid) {
            Some(m) => Ok(m),
            None => Err(bad("TPM2 PCR mask out of range.")),
        }
    };

    let hash_pcr_mask = pcr_mask(p, true)?;
    let algorithms = le32(input, p + 8);
    let (pcr_bank, primary_alg) = ((algorithms & 0xffff) as u16, (algorithms >> 16) as u16);
    if !TPM2_HASH_ALGORITHMS.contains(&pcr_bank) {
        return Err(bad("TPM2 PCR bank invalid or not supported"));
    }
    if !TPM2_ASYMMETRIC_ALGORITHMS.contains(&primary_alg) {
        return Err(bad("TPM2 primary key algorithm invalid or not supported."));
    }
    let (blob_size, policy_hash_size) = (le32(input, p + 12), le32(input, p + 16));
    if blob_size > CREDENTIAL_FIELD_SIZE_MAX {
        return Err(bad("Unexpected TPM2 blob size."));
    }
    if policy_hash_size > CREDENTIAL_FIELD_SIZE_MAX {
        return Err(bad("Unexpected TPM2 policy hash size."));
    }
    let end = after(p, TPM2_HEADER_SIZE, blob_size + policy_hash_size)?;
    let (blob, rest) = input[p + TPM2_HEADER_SIZE..].split_at(blob_size);
    let policy_hash = &rest[..policy_hash_size];
    p = end;

    let (mut pubkey, mut pubkey_pcr_mask) = (&[][..], 0);
    if cred_key_requires_tpm2_pk(id) {
        pubkey_pcr_mask = pcr_mask(p, false)?;
        let size = le32(input, p + 8);
        if size > PUBLIC_KEY_MAX {
            return Err(bad("Unexpected public key size."));
        }
        let end = after(p, TPM2_PUBLIC_KEY_HEADER_SIZE, size)?;
        pubkey = &input[p + TPM2_PUBLIC_KEY_HEADER_SIZE..][..size];
        p = end;
    }

    let mut srk = &[][..];
    if key_has(id, KeyTrait::RequiresPinnedSrk) {
        let size = le32(input, p);
        if size > CREDENTIAL_FIELD_SIZE_MAX {
            return Err(bad("Unexpected pinned SRK size."));
        }
        let end = after(p, TPM2_PINNED_SRK_HEADER_SIZE, size)?;
        srk = &input[p + TPM2_PINNED_SRK_HEADER_SIZE..][..size];
        p = end;
    }

    let key = (hook.unseal)(&Tpm2UnsealRequest {
        device,
        hash_pcr_mask,
        pcr_bank,
        pubkey,
        pubkey_pcr_mask,
        signature,
        primary_alg,
        blob,
        policy_hash,
        srk,
    })?;
    Ok((key, p))
}

/// What has to follow a header, if all parts of variable size are empty. The headers have different sizes, which
/// identify them here.
fn minimum_size_after(id: Id128, header: usize) -> usize {
    let present = [
        (TPM2_HEADER_SIZE, cred_key_requires_tpm2(id)),
        (TPM2_PUBLIC_KEY_HEADER_SIZE, cred_key_requires_tpm2_pk(id)),
        (
            TPM2_PINNED_SRK_HEADER_SIZE,
            key_has(id, KeyTrait::RequiresPinnedSrk),
        ),
        (SCOPED_HEADER_SIZE, cred_key_is_scoped(id)),
    ];
    let first = present
        .iter()
        .position(|(size, _)| *size == header)
        .map_or(0, |n| n + 1);
    let headers: usize = present[first..]
        .iter()
        .filter(|(_, p)| *p)
        .map(|(size, _)| align8(*size))
        .sum();
    headers + align8(METADATA_HEADER_SIZE) + TAG_SIZE
}

/// Decrypts a credential and checks its name and age, unless that is `None` or `USEC_INFINITY`.
/// A `uid` is needed for the types bound to a user, and refused for others without `ANY_SCOPE`.
///
/// - `EBADMSG`: the data is corrupt, or the key is wrong, or the PCR signature is malformed
/// - `EOPNOTSUPP`: unknown format, or a TPM2 is needed
/// - `EHOSTDOWN`: there is no PCR signature, but one is needed
/// - what unsealing with a TPM2 returns: `EREMOTE`, `EADDRNOTAVAIL`, `EUCLEAN`, `EREMCHG`, `ENOANO`, `EPERM`...
/// - `EHWPOISON`: the null key is not acceptable
/// - `EMEDIUMTYPE`: of a user instead of the system, or the other way round
/// - `EDESTADDRREQ`: this is a credential with another name
/// - `ESTALE`: no longer valid
/// - `ESRCH`: there is no such user
#[expect(
    clippy::too_many_lines,
    reason = "one check after the other, in the order of upstream's function, which decides about the error"
)]
pub fn decrypt_credential_full(
    validate_name: Option<&str>,
    validate_timestamp: Usec,
    tpm2: &Tpm2Parameters<'_>,
    uid: libc::uid_t,
    input: &[u8],
    flags: CredentialFlags,
) -> Result<Vec<u8>> {
    let refuse = |e: Errno, why: &str| {
        crate::log_error!("{why}");
        Err(e)
    };

    let Some(id) = input.first_chunk().map(|b| Id128::from_bytes(*b)) else {
        return refuse(Errno::EBADMSG, "Encrypted file too short.");
    };
    if !cred_key_is_valid(id) {
        return refuse(
            Errno::EOPNOTSUPP,
            "Unknown encryption format, or corrupted data.",
        );
    }
    let mut signature = None;
    if cred_key_requires_tpm2_pk(id) {
        signature = Some(load_pcr_signature(tpm2.signature_path)?);
    }
    if id == CRED_AES256_GCM_BY_NULL {
        check_null_key_policy(flags)?;
    }
    let scoped = cred_key_is_scoped(id);
    if scoped && !uid_is_valid(uid) {
        return refuse(
            Errno::EMEDIUMTYPE,
            "Encrypted file is scoped to a user, but no user selected.",
        );
    }
    if !scoped && uid_is_valid(uid) && !flags.contains(CredentialFlags::ANY_SCOPE) {
        return refuse(
            Errno::EMEDIUMTYPE,
            "Encrypted file is scoped to the system, but user scope selected.",
        );
    }

    if input.len() < HEADER_SIZE {
        return refuse(Errno::EBADMSG, "Encrypted file too short.");
    }
    if le32(input, 16) != KEY_SIZE {
        return refuse(Errno::EBADMSG, "Unexpected key size in header.");
    }
    if le32(input, 20) != BLOCK_SIZE as usize {
        return refuse(Errno::EBADMSG, "Unexpected block size in header.");
    }
    if le32(input, 24) != IV_SIZE {
        return refuse(Errno::EBADMSG, "Unexpected IV size in header.");
    }
    if le32(input, 28) != TAG_SIZE {
        return refuse(Errno::EBADMSG, "Unexpected tag size in header.");
    }
    let mut p = align8(HEADER_SIZE + IV_SIZE);
    if input.len() < p + minimum_size_after(id, HEADER_SIZE) {
        return refuse(Errno::EBADMSG, "Encrypted file too short.");
    }
    let mut tpm2_key = None;
    if cred_key_requires_tpm2(id) {
        let (key, end) = unseal_tpm2_key(id, input, p, tpm2.device, signature.as_ref())?;
        tpm2_key = Some(key);
        p = end;
    }
    if scoped {
        if le64(input, p) != SCOPE_HASH_DATA_BASE_FLAGS {
            return refuse(
                Errno::EOPNOTSUPP,
                "Scoped credential with unsupported flags.",
            );
        }
        p += SCOPED_HEADER_SIZE;
    }

    let host_key = if cred_key_requires_host(id) {
        let key = get_credential_host_secret(CredentialSecretFlags::empty())
            .map_err(|e| crate::log_error_errno!(e, "Failed to determine local credential key"))?;
        Some(key)
    } else {
        None
    };
    if id == CRED_AES256_GCM_BY_NULL && !flags.contains(CredentialFlags::ALLOW_NULL) {
        crate::log_warning!(
            "Warning: using a null key for decryption and authentication. \
             Confidentiality or authenticity are not provided."
        );
    }
    let key = derive_key(
        host_key.as_ref(),
        tpm2_key.as_ref(),
        if scoped { uid } else { UID_INVALID },
    )?;

    let (head, tag) = input.split_at(input.len() - TAG_SIZE);
    let (aad, data) = head.split_at(p);
    let iv = &input[HEADER_SIZE..HEADER_SIZE + IV_SIZE];
    let mut plaintext = Erased::from(data.to_vec());
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_e| Errno::EINVAL)?;
    let nonce = Nonce::try_from(iv).map_err(|_e| Errno::EINVAL)?;
    let tag = Tag::try_from(tag).map_err(|_e| Errno::EINVAL)?;
    if cipher
        .decrypt_inout_detached(&nonce, aad, (&mut plaintext[..]).into(), &tag)
        .is_err()
    {
        return refuse(Errno::EBADMSG, "Decryption failed (incorrect key?)");
    }

    let (timestamp, not_after) = (le64(&plaintext, 0), le64(&plaintext, 8));
    if timestamp != USEC_INFINITY && not_after != USEC_INFINITY && timestamp >= not_after {
        return refuse(
            Errno::EBADMSG,
            "Timestamps of credential are not in order, refusing.",
        );
    }
    let name_size = le32(&plaintext, 16);
    if name_size > CREDENTIAL_NAME_MAX {
        return refuse(
            Errno::EBADMSG,
            "Embedded credential name too long, refusing.",
        );
    }
    let hs = align8(METADATA_HEADER_SIZE + name_size);
    if plaintext.len() < hs {
        return refuse(Errno::EBADMSG, "Metadata header incomplete.");
    }
    if name_size > 0 {
        let name = &plaintext[METADATA_HEADER_SIZE..METADATA_HEADER_SIZE + name_size];
        let Some(name) = std::str::from_utf8(name)
            .ok()
            .filter(|n| credential_name_valid(n))
        else {
            return refuse(
                Errno::EBADMSG,
                "Embedded credential name is not valid, refusing.",
            );
        };
        if let Some(expected) = validate_name.filter(|n| *n != name) {
            if validation_enabled("SYSTEMD_CREDENTIAL_VALIDATE_NAME") {
                crate::log_error!(
                    "Embedded credential name '{name}' does not match filename '{expected}', refusing."
                );
                return Err(Errno::EDESTADDRREQ);
            }
            crate::log_debug!(
                "Embedded credential name '{name}' does not match expected name '{expected}', \
                 but configured to use credential anyway."
            );
        }
    }
    if validate_timestamp != USEC_INFINITY {
        if timestamp != USEC_INFINITY && timestamp > validate_timestamp {
            crate::log_debug!("Credential timestamp is from the future, assuming clock skew.");
        }
        if not_after != USEC_INFINITY && not_after < validate_timestamp {
            if validation_enabled("SYSTEMD_CREDENTIAL_VALIDATE_NOT_AFTER") {
                return refuse(Errno::ESTALE, "Credential's time passed, refusing to use.");
            }
            crate::log_debug!(
                "Credential not-after timestamp has passed, but configured to use credential anyway."
            );
        }
    }
    Ok(plaintext[hs..].to_vec())
}

/// An error of the service that encrypts and decrypts on behalf of others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CredentialsVarlinkError {
    pub id: &'static str,
    pub error: Errno,
    pub msg: &'static str,
}

macro_rules! varlink_errors {
    ($($id:literal, $error:ident, $msg:literal;)*) => {
        const CREDENTIALS_VARLINK_ERROR_TABLE: &[CredentialsVarlinkError] = &[$(CredentialsVarlinkError {
            id: concat!("io.systemd.Credentials.", $id), error: Errno::$error, msg: $msg,
        }),*];
    };
}

varlink_errors! {
    "BadFormat", EBADMSG, "Bad credential format.";
    "NameMismatch", EDESTADDRREQ, "Name in credential doesn't match expectations.";
    "TimeMismatch", ESTALE, "Outside of credential validity time window.";
    "NoSuchUser", ESRCH, "No such user.";
    "BadScope", EMEDIUMTYPE, "Scope mismatch.";
    "CantFindPCRSignature", EHOSTDOWN, "PCR signature required for decryption, but could not be found.";
    "NullKeyNotAllowed", EHWPOISON,
        "The key was encrypted with a null key, but that's not allowed during decryption.";
    "KeyBelongsToOtherTPM", EREMOTE,
        "The TPM integrity check for this key failed, key probably belongs to another TPM, or was corrupted.";
    "TPMInDictionaryLockout", ENOLCK, "The TPM is in dictionary lockout mode, cannot operate.";
    "UnexpectedPCRState", EPERM, "Unexpected TPM PCR state of the system.";
    "PCRsKeptChanging", EUCLEAN,
        "PCR values kept changing while unsealing the TPM2 secret, something on this system extends a PCR continuously.";
    "NVIndexUnusable", EADDRNOTAVAIL,
        "The NV index referenced by the key is missing, unwritten, or unusable, it could be for another system.";
}

pub fn credentials_varlink_error_by_id(id: &str) -> Option<&'static CredentialsVarlinkError> {
    CREDENTIALS_VARLINK_ERROR_TABLE.iter().find(|e| e.id == id)
}

pub fn credentials_varlink_error_by_errno(
    error: Errno,
) -> Option<&'static CredentialsVarlinkError> {
    CREDENTIALS_VARLINK_ERROR_TABLE
        .iter()
        .find(|e| e.error == error)
}

/// Sends a message, and returns the reply. Both end with a NUL byte.
fn ipc_exchange(mut s: UnixStream, message: &[u8]) -> std::io::Result<Vec<u8>> {
    const TIMEOUT: Duration = Duration::from_secs(45);
    s.set_read_timeout(Some(TIMEOUT))?;
    s.set_write_timeout(Some(TIMEOUT))?;
    s.write_all(message)?;
    s.write_all(&[0])?;
    let mut reply = Vec::new();
    let mut buf = [0; 4096];
    while reply.last() != Some(&0) {
        match s.read(&mut buf)? {
            0 => return Err(std::io::Error::from_raw_os_error(libc::ECONNRESET)),
            n => reply.extend_from_slice(&buf[..n]),
        }
    }
    reply.pop();
    Ok(reply)
}

/// Calls a method of the service, and returns one field of the reply, decoded.
fn ipc_call(method: &str, parameters: &Map, field: &str) -> Result<Vec<u8>> {
    let call =
        json!({ "method": format!("io.systemd.Credentials.{method}"), "parameters": parameters });
    let message = Erased::from(call.to_string().into_bytes());
    let stream = UnixStream::connect("/run/systemd/io.systemd.Credentials")
        .map_err(|e| crate::log_error_errno!(e, "Failed to connect to io.systemd.Credentials"))?;
    let failed = |e: Errno| {
        crate::log_full_errno_field!(
            crate::log::LOG_ERR,
            e,
            "Failed to call {method}() varlink call."
        )
    };
    let reply = Erased::from(ipc_exchange(stream, &message).map_err(|e| failed(errno_of(&e)))?);
    let reply: Value =
        crate::json::parse(&reply, ParseFlags::empty()).map_err(|_e| failed(Errno::EPROTO))?;

    if let Some(id) = reply["error"].as_str() {
        if let Some(e) = credentials_varlink_error_by_id(id) {
            crate::log_error!("{}", e.msg);
            return Err(e.error);
        }
        let error = match id {
            "org.varlink.service.InvalidParameter" => Errno::EINVAL,
            "org.varlink.service.PermissionDenied" => Errno::EACCES,
            _ => reply["parameters"]["errno"]
                .as_i64()
                .map_or(Errno::EBADR, |e| Errno::from_raw(e as i32)),
        };
        return Err(crate::log_error_errno_field!(
            error,
            "Failed to {}: {id}",
            method.to_ascii_lowercase()
        ));
    }
    unbase64mem(reply["parameters"][field].as_str().ok_or(Errno::EPROTO)?)
}

fn ipc_parameters(
    name: Option<&str>,
    timestamp: Usec,
    uid: libc::uid_t,
    flags: CredentialFlags,
) -> Map {
    let mut p = Map::new();
    if let Some(name) = name {
        p.insert("name".to_owned(), name.into());
    }
    if timestamp != USEC_INFINITY {
        p.insert("timestamp".to_owned(), timestamp.into());
    }
    if !flags.contains(CredentialFlags::ANY_SCOPE) {
        p.insert(
            "scope".to_owned(),
            if uid_is_valid(uid) { "user" } else { "system" }.into(),
        );
    }
    if uid_is_valid(uid) {
        p.insert("uid".to_owned(), uid.into());
    }
    let interactive = flags.contains(CredentialFlags::IPC_ALLOW_INTERACTIVE);
    p.insert(
        "allowInteractiveAuthentication".to_owned(),
        interactive.into(),
    );
    p
}

/// Has somebody privileged encrypt the data.
pub fn ipc_encrypt_credential(
    name: Option<&str>,
    timestamp: Usec,
    not_after: Usec,
    uid: libc::uid_t,
    input: &[u8],
    flags: CredentialFlags,
) -> Result<Vec<u8>> {
    let mut p = ipc_parameters(name, timestamp, uid, flags);
    p.insert("data".to_owned(), base64mem(input).into());
    if not_after != USEC_INFINITY {
        p.insert("notAfter".to_owned(), not_after.into());
    }
    if flags.intersects(CredentialFlags::ALLOW_NULL | CredentialFlags::REFUSE_NULL) {
        p.insert(
            "allowNull".to_owned(),
            flags.contains(CredentialFlags::ALLOW_NULL).into(),
        );
    }
    ipc_call("Encrypt", &p, "blob")
}

/// Has somebody privileged decrypt the data.
pub fn ipc_decrypt_credential(
    validate_name: Option<&str>,
    validate_timestamp: Usec,
    uid: libc::uid_t,
    input: &[u8],
    flags: CredentialFlags,
) -> Result<Vec<u8>> {
    let mut p = ipc_parameters(validate_name, validate_timestamp, uid, flags);
    p.insert("blob".to_owned(), base64mem(input).into());
    ipc_call("Decrypt", &p, "data")
}

/// Credentials whose names start with the prefix become files in the directory, named after the
/// rest of the name plus the suffix.
#[derive(Clone, Copy, Debug)]
pub struct PickUpCredential<'a> {
    pub credential_prefix: &'a str,
    pub target_dir: &'a str,
    pub filename_suffix: &'a str,
}

/// Whether the credential is one of those the entry is for.
fn pick_up_credential_one(
    dir: BorrowedFd<'_>,
    credential: &str,
    entry: &PickUpCredential<'_>,
) -> Result<bool> {
    let Some(rest) = credential.strip_prefix(entry.credential_prefix) else {
        return Ok(false);
    };
    let filename = format!("{rest}{}", entry.filename_suffix);
    if !filename_is_valid(&filename) {
        crate::log_warning!(
            "Passed credential '{credential}' would result in invalid filename '{filename}'."
        );
        return Err(Errno::EINVAL);
    }

    let target_dir = entry.target_dir;
    mkdir_p_label(target_dir, 0o755)
        .map_err(|e| crate::log_warning_errno!(e, "Failed to create '{target_dir}'"))?;
    let target = path_join(&[target_dir, &filename]);
    copy_file_at(
        dir,
        credential,
        AT_FDCWD,
        &target,
        OFlag::empty(),
        0o644,
        CopyFlags::empty(),
    )
    .map_err(|e| {
        crate::log_warning_errno!(
            e,
            "Failed to copy credential {credential} \u{2192} file {target}"
        )
    })?;
    crate::log_info!("Installed {target} from credential.");
    Ok(true)
}

/// Goes on after a failure, and returns the first one.
pub fn pick_up_credentials(table: &[PickUpCredential<'_>]) -> Result {
    let dir = match open_credentials_dir() {
        Ok(dir) => dir,
        Err(Errno::ENXIO | Errno::ENOENT) => {
            crate::log_debug!("No credentials found.");
            return Ok(());
        }
        Err(e) => {
            return Err(crate::log_error_errno!(
                e,
                "Failed to open credentials directory"
            ));
        }
    };
    let flags =
        RecurseDirFlags::SORT | RecurseDirFlags::IGNORE_DOT | RecurseDirFlags::MUST_BE_REGULAR;
    let entries = readdir_all(dir.as_fd(), flags)
        .map_err(|e| crate::log_error_errno!(e, "Failed to enumerate credentials"))?;

    let mut r = Ok(());
    for de in &entries {
        let Some(name) = de.name() else {
            crate::log_warning!("Name of credential {:?} is not valid, ignoring.", de.name);
            continue;
        };
        for entry in table {
            match pick_up_credential_one(dir.as_fd(), name, entry) {
                Ok(false) => {}
                Ok(true) => break,
                Err(e) => {
                    r = r.and(Err(e));
                    break;
                }
            }
        }
    }
    r
}

#[cfg(test)]
#[path = "tests/creds_util.rs"]
mod tests;
