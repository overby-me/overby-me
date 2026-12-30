//! `src/home/homework-fscrypt.c`: directories that the file system encrypts.
//!
//! There are two versions of policies. With v1 the kernel looks for the key in the keyrings of the process. So whoever
//! did not unlock the home cannot read its files, unless they are cached: containers and other users. With v2 (Linux 5.4)
//! the key belongs to the file system, for everybody that accesses it. New homes have v2, existing ones keep what they
//! have, since that cannot be changed.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::mkdir;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::hexdecoct::{base64mem, hexmem, unbase64mem};
use sd_basic::ioctl::{PointerRequest, ioctl_ptr};
use sd_basic::log::{LOG_ERR, LOG_WARNING};
use sd_basic::memory_util::Erased;
use sd_basic::mkdir::mkdir_parents;
use sd_basic::parse_util::safe_atou;
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::rm_rf::RemoveFlags;
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::user_util::{fully_set_uid_gid, uid_is_valid};
use sd_basic::xattr_util::{fgetxattr_malloc, flistxattr_malloc, xremovexattr, xsetxattr};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field, log_info,
    log_notice, log_warning_errno,
};
use sd_shared::crypto_util::{
    dlopen_libcrypto, kdf_hkdf_derive, openssl_aead_decrypt, openssl_aead_encrypt, openssl_decrypt,
    openssl_digest, openssl_pbkdf2_hmac,
};
use sd_shared::{log_error_synthetic, log_full_synthetic};
use sd_userdb::{UserRecord, UserStorage};

use crate::homework::{HomeSetup, HomeSetupFlags, exit_child, home_setup_undo_mount};
use crate::homework_directory::{
    TemporaryDirectory, mount_image_directory, open_and_shift, populate_and_clone,
};
use crate::homework_mount::home_unshare_and_mkdir;
use crate::homework_password_cache::PasswordCache;
use crate::homework_quota::home_update_quota_classic;
use crate::keyring_util::{
    KEY_SPEC_THREAD_KEYRING, KEY_SPEC_USER_KEYRING, add_key, keyctl_unlink, keyring_describe,
    keyring_read,
};

const FSCRYPT_KEY_DESC_PREFIX: &str = "fscrypt:";
const FSCRYPT_MAX_KEY_SIZE: usize = 64;

const FSCRYPT_POLICY_V1: u8 = 0;
const FSCRYPT_POLICY_V2: u8 = 2;
const FSCRYPT_MODE_AES_256_XTS: u8 = 1;
const FSCRYPT_MODE_AES_256_CTS: u8 = 4;
const FSCRYPT_POLICY_FLAGS_PAD_32: u8 = 3;

const FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER: u32 = 2;

const FSCRYPT_KEY_REMOVAL_STATUS_FLAG_FILES_BUSY: u32 = 1;
const FSCRYPT_KEY_REMOVAL_STATUS_FLAG_OTHER_USERS: u32 = 2;

type KeyDescriptor = [u8; 8];
type KeyIdentifier = [u8; 16];

/// Which master key a policy wants: v1 has a descriptor, v2 an identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FscryptKeySpecifier {
    Descriptor(KeyDescriptor),
    Identifier(KeyIdentifier),
}

impl Default for FscryptKeySpecifier {
    fn default() -> Self {
        Self::Descriptor([0; 8])
    }
}

/// `struct fscrypt_policy_v1`
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct PolicyV1 {
    version: u8,
    contents_encryption_mode: u8,
    filenames_encryption_mode: u8,
    flags: u8,
    master_key_descriptor: KeyDescriptor,
}

/// `struct fscrypt_policy_v2`
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct PolicyV2 {
    version: u8,
    contents_encryption_mode: u8,
    filenames_encryption_mode: u8,
    flags: u8,
    log2_data_unit_size: u8,
    reserved: [u8; 3],
    master_key_identifier: KeyIdentifier,
}

/// `struct fscrypt_get_policy_ex_arg`, with the policy as bytes
#[repr(C)]
struct GetPolicyExArg {
    policy_size: u64,
    policy: [u8; size_of::<PolicyV2>()],
}

/// `struct fscrypt_key_specifier`
#[repr(C)]
#[derive(Clone, Copy)]
struct KeySpecifier {
    kind: u32,
    reserved: u32,
    u: [u8; 32],
}

impl KeySpecifier {
    fn identifier(identifier: &KeyIdentifier) -> Self {
        let mut u = [0; 32];
        u[..identifier.len()].copy_from_slice(identifier);
        Self {
            kind: FSCRYPT_KEY_SPEC_TYPE_IDENTIFIER,
            reserved: 0,
            u,
        }
    }
}

/// `struct fscrypt_add_key_arg`, with room for the longest key
#[repr(C)]
struct AddKeyArg {
    key_spec: KeySpecifier,
    raw_size: u32,
    key_id: u32,
    flags: u32,
    reserved: [u32; 7],
    raw: [u8; FSCRYPT_MAX_KEY_SIZE],
}

/// `struct fscrypt_remove_key_arg`
#[repr(C)]
struct RemoveKeyArg {
    key_spec: KeySpecifier,
    removal_status_flags: u32,
    reserved: [u32; 5],
}

/// # Safety
/// `T` is the structure for this request.
const unsafe fn ioc<T>(dir: u32, nr: u32, size: usize) -> PointerRequest<T> {
    let request = dir << 30 | (size as u32) << 16 | (b'f' as u32) << 8 | nr;
    // SAFETY: passed on to the caller.
    unsafe { PointerRequest::new(request as _) }
}

const _: () = assert!(
    std::mem::offset_of!(AddKeyArg, raw) == 0x50 && size_of::<RemoveKeyArg>() == 0x40,
    "the structures have the sizes that the kernel expects"
);

// SAFETY: the kernel looks at the version, and then reads the structure for that.
const SET_POLICY_V1: PointerRequest<PolicyV1> = unsafe { ioc(2, 19, size_of::<PolicyV1>()) };
// SAFETY: as above.
const SET_POLICY_V2: PointerRequest<PolicyV2> = unsafe { ioc(2, 19, size_of::<PolicyV1>()) };
// SAFETY: it is given the size of the policy, and has 9 bytes at least.
const FS_IOC_GET_ENCRYPTION_POLICY_EX: PointerRequest<GetPolicyExArg> = unsafe { ioc(3, 22, 9) };
// SAFETY: it is given the size of the key.
const FS_IOC_ADD_ENCRYPTION_KEY: PointerRequest<AddKeyArg> =
    unsafe { ioc(3, 23, std::mem::offset_of!(AddKeyArg, raw)) };
// SAFETY: the structure of the kernel.
const FS_IOC_REMOVE_ENCRYPTION_KEY: PointerRequest<RemoveKeyArg> =
    unsafe { ioc(3, 24, size_of::<RemoveKeyArg>()) };

/// The first bytes of what always has at least that many.
fn array<const N: usize>(bytes: &[u8]) -> Result<[u8; N]> {
    bytes.first_chunk().copied().ok_or(Errno::EINVAL)
}

/// The first bytes of SHA-512(SHA-512(key)), as e4crypt has it.
fn compute_fscrypt_key_descriptor_v1(key: &[u8]) -> Result<KeyDescriptor> {
    let hashed = Erased::from(openssl_digest("SHA512", key)?);
    let hashed2 = Erased::from(openssl_digest("SHA512", &hashed)?);
    array(&hashed2)
}

/// HKDF-SHA512 without salt, as `fs/crypto/hkdf.c` does it for HKDF_CONTEXT_KEY_IDENTIFIER.
fn compute_fscrypt_key_identifier_v2(key: &[u8]) -> Result<KeyIdentifier> {
    let derived = kdf_hkdf_derive(
        "SHA512",
        key,
        &[],
        b"fscrypt\0\x01",
        size_of::<KeyIdentifier>(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to derive fscrypt v2 key identifier"))?;
    array(&derived)
}

fn fscrypt_key_spec_matches(spec: &FscryptKeySpecifier, key: &[u8]) -> Result<bool> {
    Ok(match spec {
        FscryptKeySpecifier::Descriptor(d) => compute_fscrypt_key_descriptor_v1(key)? == *d,
        FscryptKeySpecifier::Identifier(i) => compute_fscrypt_key_identifier_v2(key)? == *i,
    })
}

/// `struct fscrypt_key`: mode, key and size
fn fscrypt_key_payload(volume_key: &[u8]) -> Erased {
    let mut key = Erased::from(vec![0; 4 + FSCRYPT_MAX_KEY_SIZE + 4]);
    key[4..4 + volume_key.len()].copy_from_slice(volume_key);
    key[4 + FSCRYPT_MAX_KEY_SIZE..].copy_from_slice(&(volume_key.len() as u32).to_ne_bytes());
    key
}

fn fscrypt_v1_keyring_add(
    descriptor: &KeyDescriptor,
    volume_key: &[u8],
    keyring: i32,
) -> Result<i32> {
    if volume_key.len() > FSCRYPT_MAX_KEY_SIZE {
        return Err(log_error_synthetic!(Errno::EINVAL, "Volume key too long."));
    }
    let description = format!("{FSCRYPT_KEY_DESC_PREFIX}{}", hexmem(descriptor));
    let serial = add_key(
        "logon",
        &description,
        &fscrypt_key_payload(volume_key),
        keyring,
    )
    .map_err(|e| log_error_errno!(e, "Failed to install master key in keyring"))?;
    log_debug!("Uploaded fscrypt v1 master key to keyring {keyring}.");
    Ok(serial)
}

/// Adds the key to the file system. The kernel computes the identifier as well, and has to get the same one. Returns
/// false if kernel or file system do not know v2.
fn fscrypt_v2_ioctl_add(
    dir_fd: BorrowedFd<'_>,
    expected_identifier: &KeyIdentifier,
    volume_key: &[u8],
) -> Result<bool> {
    if volume_key.len() > FSCRYPT_MAX_KEY_SIZE {
        return Err(log_error_synthetic!(Errno::EINVAL, "Volume key too long."));
    }
    let mut arg = AddKeyArg {
        key_spec: KeySpecifier::identifier(&[0; 16]),
        raw_size: volume_key.len() as u32,
        key_id: 0,
        flags: 0,
        reserved: [0; 7],
        raw: [0; FSCRYPT_MAX_KEY_SIZE],
    };
    arg.raw[..volume_key.len()].copy_from_slice(volume_key);
    let r = ioctl_ptr(dir_fd, FS_IOC_ADD_ENCRYPTION_KEY, &mut arg);
    sd_basic::memory_util::explicit_bzero_safe(&mut arg.raw);
    match r {
        Err(e) if errno_is_not_supported(e) => return Ok(false),
        r => {
            r.map_err(|e| log_error_errno!(e, "FS_IOC_ADD_ENCRYPTION_KEY failed"))?;
        }
    }

    let identifier: KeyIdentifier = array(&arg.key_spec.u)?;
    if identifier != *expected_identifier {
        let _ = fscrypt_v2_ioctl_remove(dir_fd, &identifier);
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "Kernel-computed fscrypt v2 identifier did not match policy."
        ));
    }
    log_debug!("Added fscrypt v2 master key to filesystem keyring.");
    Ok(true)
}

/// `EBUSY` if another user has added the key as well: then it is still there.
fn fscrypt_v2_ioctl_remove(dir_fd: BorrowedFd<'_>, identifier: &KeyIdentifier) -> Result {
    let mut arg = RemoveKeyArg {
        key_spec: KeySpecifier::identifier(identifier),
        removal_status_flags: 0,
        reserved: [0; 5],
    };
    match ioctl_ptr(dir_fd, FS_IOC_REMOVE_ENCRYPTION_KEY, &mut arg) {
        // It is gone already.
        Err(Errno::ENOKEY) => return Ok(()),
        r => {
            r.map_err(|e| log_error_errno!(e, "FS_IOC_REMOVE_ENCRYPTION_KEY failed"))?;
        }
    }
    if arg.removal_status_flags & FSCRYPT_KEY_REMOVAL_STATUS_FLAG_FILES_BUSY != 0 {
        log_debug!(
            "fscrypt v2 master key removal reported files still in use; encrypted contents will be inaccessible once the last reference goes away."
        );
    }
    if arg.removal_status_flags & FSCRYPT_KEY_REMOVAL_STATUS_FLAG_OTHER_USERS != 0 {
        return Err(log_full_synthetic!(
            LOG_WARNING,
            Errno::EBUSY,
            "fscrypt v2 master key is still claimed by other users; key remains installed."
        ));
    }
    Ok(())
}

/// Takes a v2 master key out of the file system again, unless it is disarmed because a home stays active that needs the
/// key. Otherwise everybody could read the files until the next deactivation or reboot. A v1 key is in the keyring of
/// our thread and goes away with us.
#[derive(Debug, Default)]
pub struct FscryptV2KeyUndo(Option<(OwnedFd, KeyIdentifier)>);

impl FscryptV2KeyUndo {
    /// To be called when the key was added. If that fails the key is removed at once.
    #[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
    fn arm(&mut self, dir_fd: BorrowedFd<'_>, spec: &FscryptKeySpecifier) -> Result {
        assert!(self.0.is_none(), "only one key is added");
        let FscryptKeySpecifier::Identifier(identifier) = spec else {
            return Ok(());
        };
        // The descriptor stands for the file system, whatever happens to the directory.
        let duped = dir_fd.try_clone_to_owned().map_err(|e| {
            let e = log_error_errno!(e, "Failed to dup directory fd for fscrypt v2 rollback");
            let _ = fscrypt_v2_ioctl_remove(dir_fd, identifier);
            e
        })?;
        self.0 = Some((duped, *identifier));
        Ok(())
    }

    pub fn fire(&mut self) {
        if let Some((dir_fd, identifier)) = self.0.take() {
            let _ = fscrypt_v2_ioctl_remove(dir_fd.as_fd(), &identifier);
        }
    }

    pub fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for FscryptV2KeyUndo {
    fn drop(&mut self) {
        self.fire();
    }
}

/// Becomes the user, whose keyring this is about.
fn become_user(h: &UserRecord) -> Result {
    fully_set_uid_gid(h.uid, h.gid(), &[])
        .map_err(|e| log_error_errno!(e, "Failed to change UID/GID to {}/{}", h.uid, h.gid()))
}

/// Runs a function in a process of its own that takes on the UID of the user.
fn as_user(name: &str, h: &UserRecord, f: impl FnOnce() -> Result) -> Result {
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::LOG
        | ForkFlags::WAIT
        | ForkFlags::REOPEN_LOG;
    match pidref_safe_fork(name, flags)? {
        ForkResult::Parent(_) => Ok(()),
        ForkResult::Child(_) => {
            let r = become_user(h).and_then(|()| f());
            exit_child(if r.is_ok() {
                libc::EXIT_SUCCESS
            } else {
                libc::EXIT_FAILURE
            })
        }
    }
}

/// All keys of ours in the keyring of the user, since without the key nobody can tell which one it is.
fn fscrypt_v1_keyring_unlink_all(h: &UserRecord) -> Result {
    let uid = h.uid;
    let keyring = keyring_read(KEY_SPEC_USER_KEYRING)
        .map_err(|e| log_error_errno!(e, "Failed to read the keyring of user {uid}"))?;
    for key in keyring.as_chunks::<4>().0 {
        let key = i32::from_ne_bytes(*key);
        let description = match keyring_describe(key) {
            // Somebody else deleted it, which is fine.
            Err(Errno::ENOKEY) => continue,
            r => r.map_err(|e| log_error_errno!(e, "Failed to describe key id {key}"))?,
        };
        let Some((_, d)) = description.rsplit_once(';') else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Failed to parse description of key id {key}: {description}"
            ));
        };
        if !d.starts_with(FSCRYPT_KEY_DESC_PREFIX) {
            continue;
        }
        match keyctl_unlink(key, KEY_SPEC_USER_KEYRING) {
            Err(Errno::ENOKEY) => continue,
            r => r.map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to delete encryption key with id '{key}' from the keyring of user {uid}"
                )
            })?,
        }
        log_debug!("Deleted encryption key with id '{key}' from the keyring of user {uid}.");
    }
    Ok(())
}

/// The version of the policy, and its key. Without logging: `ENODATA` if the directory is not encrypted, and `ENOLINK` if
/// the file system cannot do that.
fn fscrypt_policy_get(dir_fd: BorrowedFd<'_>) -> Result<(u8, FscryptKeySpecifier)> {
    let mut ex = GetPolicyExArg {
        policy_size: size_of::<PolicyV2>() as u64,
        policy: [0; size_of::<PolicyV2>()],
    };
    match ioctl_ptr(dir_fd, FS_IOC_GET_ENCRYPTION_POLICY_EX, &mut ex) {
        Err(Errno::ENODATA) => return Err(Errno::ENODATA),
        Err(e) if errno_is_not_supported(e) => return Err(Errno::ENOLINK),
        r => {
            r.map_err(|e| log_error_errno!(e, "FS_IOC_GET_ENCRYPTION_POLICY_EX failed"))?;
        }
    }
    match ex.policy[0] {
        FSCRYPT_POLICY_V1 => {
            const AT: usize = std::mem::offset_of!(PolicyV1, master_key_descriptor);
            let descriptor = array(&ex.policy[AT..])?;
            Ok((1, FscryptKeySpecifier::Descriptor(descriptor)))
        }
        FSCRYPT_POLICY_V2 => {
            const AT: usize = std::mem::offset_of!(PolicyV2, master_key_identifier);
            let identifier = array(&ex.policy[AT..])?;
            Ok((2, FscryptKeySpecifier::Identifier(identifier)))
        }
        version => Err(log_error_synthetic!(
            Errno::EINVAL,
            "Unsupported fscrypt policy version {version}."
        )),
    }
}

pub fn home_flush_keyring_fscrypt(h: &UserRecord) -> Result {
    if !uid_is_valid(h.uid) {
        return Ok(());
    }
    let ip = h.image_path().ok_or(Errno::EINVAL)?;

    // Whatever is not clearly v2 is treated as v1, which does no harm if there is nothing. So old keys go away even if
    // the directory is gone.
    let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    match open(ip, oflags, Mode::empty()) {
        Ok(dir_fd) => match fscrypt_policy_get(dir_fd.as_fd()) {
            Ok((_, FscryptKeySpecifier::Identifier(i))) => {
                return fscrypt_v2_ioctl_remove(dir_fd.as_fd(), &i);
            }
            Ok(_) | Err(Errno::ENODATA | Errno::ENOLINK) => {}
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to read fscrypt policy of {ip}, falling back to v1 keyring walk"
                );
            }
        },
        Err(e) => {
            log_debug_errno!(e, "Failed to open {ip}, falling back to v1 keyring walk");
        }
    }
    as_user("(sd-delkey)", h, || fscrypt_v1_keyring_unlink_all(h))
}

// The key slots are extended attributes with the master key, encrypted with a password. There are two formats, which have
// nothing to do with the versions of the policies:
//
//   v1, only read these days: <salt>:<ciphertext>
//      PBKDF2-HMAC-SHA512 with 0xFFFF iterations, AES-256-CTR with an IV of zeros. Whether the password was right is
//      only seen by comparing the key with the policy.
//
//   v2: $v2:<iterations>:<salt>:<iv>:<ciphertext>:<tag>
//      PBKDF2-HMAC-SHA512 and AES-256-GCM.
//
// All but the number is in Base64. Of the 512 bits that PBKDF2 derives the ciphers use the first 256.
const FSCRYPT_SLOT_V2_PREFIX: &[u8] = b"$v2:";
const FSCRYPT_SLOT_PBKDF2_ITERATIONS: u32 = 600_000;
const FSCRYPT_SLOT_PBKDF2_ITERATIONS_V1: u32 = 0xFFFF;
const FSCRYPT_SLOT_SALT_SIZE: usize = 64;
const FSCRYPT_SLOT_GCM_IV_SIZE: usize = 12;
const FSCRYPT_SLOT_GCM_TAG_SIZE: usize = 16;

fn derive(password: &str, salt: &[u8], iterations: u32) -> Result<Erased> {
    dlopen_libcrypto(LOG_ERR)?;
    openssl_pbkdf2_hmac("SHA512", password.as_bytes(), salt, iterations, 512 / 8)
        .map_err(|_e| log_error_synthetic!(Errno::ENOTRECOVERABLE, "PBKDF2 failed."))
}

/// `ENOANO` if the key is not the one of the policy, the slot being a leftover, or with v1 because of a wrong password.
fn check_key(decrypted: Erased, spec: &FscryptKeySpecifier) -> Result<Erased> {
    if fscrypt_key_spec_matches(spec, &decrypted)? {
        Ok(decrypted)
    } else {
        Err(Errno::ENOANO)
    }
}

fn fscrypt_slot_try_v1(
    password: &str,
    salt: &[u8],
    encrypted: &[u8],
    spec: &FscryptKeySpecifier,
) -> Result<Erased> {
    let derived = derive(password, salt, FSCRYPT_SLOT_PBKDF2_ITERATIONS_V1)?;
    let decrypted = openssl_decrypt("aes-256-ctr", &derived, &[0; 16], encrypted)
        .map_err(|_e| log_error_synthetic!(Errno::EINVAL, "Failed to decrypt volume key."))?;
    check_key(decrypted, spec)
}

struct SlotV2 {
    iterations: u32,
    salt: Vec<u8>,
    iv: Vec<u8>,
    encrypted: Vec<u8>,
    tag: Vec<u8>,
}

impl SlotV2 {
    /// `body` is what comes after the prefix.
    fn parse(body: &[u8]) -> Result<Self> {
        let invalid = |message: &str| log_error_synthetic!(Errno::EINVAL, "{message}");
        let body = std::str::from_utf8(body)
            .ok()
            .filter(|b| !b.contains('\0'))
            .ok_or_else(|| log_error_errno!(Errno::EINVAL, "Malformed v2 fscrypt slot"))?;

        let words: Vec<&str> = body.split(':').collect();
        let [iterations, salt, iv, encrypted, tag, ..] = words[..] else {
            return Err(invalid("Malformed v2 fscrypt slot."));
        };
        let iterations = safe_atou(iterations)
            .ok()
            .filter(|i| *i != 0 && *i <= i32::MAX as u32)
            .ok_or_else(|| invalid("Invalid iteration count in v2 fscrypt slot."))?;
        let decode = |s: &str, what: &str| {
            unbase64mem(s).map_err(|e| log_error_errno!(e, "Failed to decode v2 {what}"))
        };

        let salt = decode(salt, "salt")?;
        if salt.is_empty() {
            return Err(invalid("Invalid v2 salt size."));
        }
        let iv = decode(iv, "IV")?;
        if iv.len() != FSCRYPT_SLOT_GCM_IV_SIZE {
            return Err(invalid("Invalid v2 IV size."));
        }
        let encrypted = decode(encrypted, "ciphertext")?;
        if encrypted.is_empty() {
            return Err(invalid("Empty v2 ciphertext."));
        }
        let tag = decode(tag, "tag")?;
        if tag.len() != FSCRYPT_SLOT_GCM_TAG_SIZE {
            return Err(invalid("Invalid v2 tag size."));
        }
        Ok(Self {
            iterations,
            salt,
            iv,
            encrypted,
            tag,
        })
    }
}

fn fscrypt_slot_try_v2(
    password: &str,
    slot: &SlotV2,
    spec: &FscryptKeySpecifier,
) -> Result<Erased> {
    let derived = derive(password, &slot.salt, slot.iterations)?;
    let decrypted = openssl_aead_decrypt(
        "aes-256-gcm",
        &derived,
        &slot.iv,
        &slot.encrypted,
        &slot.tag,
    )
    .map_err(|_e| log_error_synthetic!(Errno::EINVAL, "Failed to decrypt volume key."))?
    .ok_or(Errno::ENOANO)?;
    check_key(decrypted, spec)
}

/// The master key, or `ENOANO` if this is not the password for the slot.
fn fscrypt_slot_try_one(
    password: &str,
    xattr_value: &[u8],
    spec: &FscryptKeySpecifier,
) -> Result<Erased> {
    if let Some(body) = xattr_value.strip_prefix(FSCRYPT_SLOT_V2_PREFIX) {
        return fscrypt_slot_try_v2(password, &SlotV2::parse(body)?, spec);
    }

    log_debug!("fscrypt slot uses legacy v1 format, will upgrade to v2 on next password change.");
    let Some(i) = xattr_value.iter().position(|b| *b == b':') else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Malformed legacy fscrypt slot (no separator)."
        ));
    };
    let salt = unbase64mem(&xattr_value[..i])
        .map_err(|e| log_error_errno!(e, "Failed to decode legacy salt"))?;
    let encrypted = unbase64mem(&xattr_value[i + 1..])
        .map_err(|e| log_error_errno!(e, "Failed to decode legacy ciphertext"))?;
    fscrypt_slot_try_v1(password, &salt, &encrypted, spec)
}

/// The number of the slot, if this attribute is one.
fn slot_nr(xa: &str) -> Option<u32> {
    safe_atou(xa.strip_prefix("trusted.fscrypt_slot")?).ok()
}

/// Finds the master key with one of the passwords.
fn fscrypt_setup(cache: &PasswordCache, password: &[String], setup: &HomeSetup) -> Result<Erased> {
    let root_fd = setup.root_fd();
    let xattrs = flistxattr_malloc(root_fd)
        .map_err(|e| log_error_errno!(e, "Failed to retrieve xattr list"))?;
    for xa in xattrs.iter().filter(|xa| slot_nr(xa).is_some()) {
        let value = match fgetxattr_malloc(root_fd, xa) {
            // Deleted meanwhile
            Err(Errno::ENODATA) => continue,
            r => r.map_err(|e| log_error_errno!(e, "Failed to read {xa} xattr"))?,
        };
        if value.is_empty() {
            return Err(log_error_synthetic!(Errno::EINVAL, "xattr {xa} is empty."));
        }
        let lists = [&*cache.pkcs11_passwords, &*cache.fido2_passwords, password];
        for i in lists.into_iter().flatten() {
            match fscrypt_slot_try_one(i, &value, &setup.fscrypt_key_spec) {
                Err(Errno::ENOANO) => {}
                r => return r,
            }
        }
    }
    Err(log_error_synthetic!(
        Errno::ENOKEY,
        "Failed to set up home directory with provided passwords."
    ))
}

fn fscrypt_install_master_key(h: &UserRecord, setup: &HomeSetup, volume_key: &[u8]) -> Result {
    match &setup.fscrypt_key_spec {
        FscryptKeySpecifier::Descriptor(descriptor) => {
            fscrypt_v1_keyring_add(descriptor, volume_key, KEY_SPEC_THREAD_KEYRING)?;
            if uid_is_valid(h.uid) {
                // The processes of the user have to find it too.
                as_user("(sd-addkey)", h, || {
                    fscrypt_v1_keyring_add(descriptor, volume_key, KEY_SPEC_USER_KEYRING).map(drop)
                })
                .map_err(|e| {
                    log_error_errno!(e, "Failed to install encryption key in user's keyring")
                })?;
            }
        }
        FscryptKeySpecifier::Identifier(identifier) => {
            if !fscrypt_v2_ioctl_add(setup.root_fd(), identifier, volume_key)? {
                return Err(log_error_synthetic!(
                    Errno::EOPNOTSUPP,
                    "Kernel rejected fscrypt v2 key install on existing v2 home."
                ));
            }
        }
    }
    Ok(())
}

#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
pub fn home_setup_fscrypt(
    h: &UserRecord,
    flags: HomeSetupFlags,
    setup: &mut HomeSetup,
    cache: &PasswordCache,
) -> Result {
    assert!(setup.root_fd.is_none(), "the home is set up already");
    let ip = h.image_path().ok_or(Errno::EINVAL)?;
    let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let root_fd = open(ip, oflags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open home directory"))?;
    let root_fd = setup.root_fd.insert(root_fd);

    let (version, spec) = fscrypt_policy_get(root_fd.as_fd()).map_err(|e| match e {
        Errno::ENODATA => {
            log_full_errno_field!(LOG_ERR, e, "Home directory {ip} is not encrypted.")
        }
        Errno::ENOLINK => {
            log_full_errno_field!(LOG_ERR, e, "File system does not support fscrypt.")
        }
        _ => e,
    })?;
    setup.fscrypt_key_spec = spec;
    log_debug!("Detected fscrypt policy v{version} on {ip}.");

    // The key of an active home is there already. If we added it again we would take it out again after an error, from under
    // the user. With v1 however it is in the keyring of the user and not in ours, so we need to add it.
    if flags.contains(HomeSetupFlags::ALREADY_ACTIVATED) && version == 2 {
        return Ok(());
    }

    let volume_key = fscrypt_setup(cache, &h.password, setup)?;
    fscrypt_install_master_key(h, setup, &volume_key)?;
    // It stays that way at the end, too: only if the home gets active the key remains, and that is up to
    // home_activate_directory().
    let spec = setup.fscrypt_key_spec;
    let root_fd = setup.root_fd.as_ref().ok_or(Errno::EBADF)?.as_fd();
    setup.fscrypt_v2_key_undo.arm(root_fd, &spec)?;

    mount_image_directory(h, setup)
}

/// The value of a slot.
fn fscrypt_slot_encrypt(volume_key: &[u8], password: &str) -> Result<String> {
    dlopen_libcrypto(LOG_ERR)?;
    let mut salt = [0; FSCRYPT_SLOT_SALT_SIZE];
    let mut iv = [0; FSCRYPT_SLOT_GCM_IV_SIZE];
    crypto_random_bytes(&mut salt).map_err(|e| log_error_errno!(e, "Failed to generate salt"))?;
    crypto_random_bytes(&mut iv).map_err(|e| log_error_errno!(e, "Failed to generate IV"))?;

    let derived = derive(password, &salt, FSCRYPT_SLOT_PBKDF2_ITERATIONS)?;
    let mut tag = [0; FSCRYPT_SLOT_GCM_TAG_SIZE];
    let encrypted = openssl_aead_encrypt("aes-256-gcm", &derived, &iv, volume_key, &mut tag)
        .map_err(|_e| log_error_synthetic!(Errno::EINVAL, "Failed to encrypt volume key."))?;
    Ok(format!(
        "$v2:{FSCRYPT_SLOT_PBKDF2_ITERATIONS}:{}:{}:{}:{}",
        base64mem(salt),
        base64mem(iv),
        base64mem(encrypted),
        base64mem(tag)
    ))
}

fn fscrypt_slot_set(
    root_fd: BorrowedFd<'_>,
    volume_key: &[u8],
    password: &str,
    nr: usize,
) -> Result {
    let joined = fscrypt_slot_encrypt(volume_key, password)?;
    let label = format!("trusted.fscrypt_slot{nr}");
    xsetxattr(root_fd, "", libc::AT_EMPTY_PATH, &label, &joined)
        .map_err(|e| log_error_errno!(e, "Failed to write xattr {label}"))?;
    log_info!("Written key slot {label}.");
    Ok(())
}

/// Encrypts a directory that is still empty. `None` if there is no support for v2. The key stays installed.
fn fscrypt_create_policy_v2(
    dir_fd: BorrowedFd<'_>,
    volume_key: &[u8],
) -> Result<Option<FscryptKeySpecifier>> {
    let identifier = compute_fscrypt_key_identifier_v2(volume_key)?;
    let mut policy = PolicyV2 {
        version: FSCRYPT_POLICY_V2,
        contents_encryption_mode: FSCRYPT_MODE_AES_256_XTS,
        filenames_encryption_mode: FSCRYPT_MODE_AES_256_CTS,
        flags: FSCRYPT_POLICY_FLAGS_PAD_32,
        log2_data_unit_size: 0,
        reserved: [0; 3],
        master_key_identifier: identifier,
    };
    if !fscrypt_v2_ioctl_add(dir_fd, &identifier, volume_key)? {
        return Ok(None);
    }
    ioctl_ptr(dir_fd, SET_POLICY_V2, &mut policy).inspect_err(|_| {
        let _ = fscrypt_v2_ioctl_remove(dir_fd, &identifier);
    })?;
    Ok(Some(FscryptKeySpecifier::Identifier(identifier)))
}

fn fscrypt_create_policy_v1(
    dir_fd: BorrowedFd<'_>,
    volume_key: &[u8],
) -> Result<FscryptKeySpecifier> {
    let descriptor = compute_fscrypt_key_descriptor_v1(volume_key)?;
    let mut policy = PolicyV1 {
        version: FSCRYPT_POLICY_V1,
        contents_encryption_mode: FSCRYPT_MODE_AES_256_XTS,
        filenames_encryption_mode: FSCRYPT_MODE_AES_256_CTS,
        flags: FSCRYPT_POLICY_FLAGS_PAD_32,
        master_key_descriptor: descriptor,
    };
    let serial = fscrypt_v1_keyring_add(&descriptor, volume_key, KEY_SPEC_THREAD_KEYRING)?;
    ioctl_ptr(dir_fd, SET_POLICY_V1, &mut policy).inspect_err(|_| {
        if let Err(e) = keyctl_unlink(serial, KEY_SPEC_THREAD_KEYRING) {
            log_debug_errno!(
                e,
                "Failed to roll back fscrypt v1 master key from thread keyring, ignoring"
            );
        }
    })?;
    Ok(FscryptKeySpecifier::Descriptor(descriptor))
}

pub fn home_create_fscrypt(
    h: &UserRecord,
    setup: &mut HomeSetup,
    effective_passwords: &[String],
) -> Result<UserRecord> {
    dlopen_libcrypto(LOG_ERR)?;
    let ip = h.image_path().ok_or(Errno::EINVAL)?;
    let d = tempfn_random(ip, Some("homework"))
        .map_err(|e| log_error_errno!(e, "Failed to allocate temporary directory"))?;
    let _ = mkdir_parents(&d, 0o755);
    mkdir(d.as_str(), Mode::S_IRWXU)
        .map_err(|e| log_error_errno!(e, "Failed to create temporary home directory {d}"))?;
    let temporary = TemporaryDirectory::new(d, RemoveFlags::ROOT | RemoveFlags::PHYSICAL);
    // Fires at the end in any case: a new home is not active, so the key, which we only need to fill it, must not stay.
    let mut v2_key_undo = FscryptV2KeyUndo::default();

    home_unshare_and_mkdir()?;
    let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    let root_fd = open(temporary.path(), oflags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open temporary home directory"))?;
    setup.root_fd = Some(root_fd);

    match fscrypt_policy_get(setup.root_fd()) {
        Err(Errno::ENODATA) => {}
        Err(e @ Errno::ENOLINK) => {
            return Err(log_full_errno_field!(
                LOG_ERR,
                e,
                "File system does not support fscrypt."
            ));
        }
        Err(e) => return Err(e),
        // It would be inherited.
        Ok(_) => {
            return Err(log_error_synthetic!(
                Errno::EBUSY,
                "Parent of {} already encrypted, refusing.",
                temporary.path()
            ));
        }
    }

    let mut volume_key = Erased::from(vec![0; 512 / 8]);
    crypto_random_bytes(&mut volume_key)
        .map_err(|e| log_error_errno!(e, "Failed to acquire volume key"))?;
    log_info!("Generated volume key of size {}.", volume_key.len());

    let spec = fscrypt_create_policy_v2(setup.root_fd(), &volume_key).and_then(|spec| match spec {
        Some(spec) => Ok(spec),
        None => {
            log_notice!("Kernel does not support fscrypt v2 policies, falling back to v1.");
            fscrypt_create_policy_v1(setup.root_fd(), &volume_key)
        }
    });
    setup.fscrypt_key_spec =
        spec.map_err(|e| log_error_errno!(e, "Failed to set fscrypt policy on directory"))?;
    v2_key_undo.arm(setup.root_fd(), &setup.fscrypt_key_spec)?;
    log_info!(
        "Encryption policy set (v{}).",
        if matches!(setup.fscrypt_key_spec, FscryptKeySpecifier::Identifier(_)) {
            2
        } else {
            1
        }
    );

    for (nr, i) in effective_passwords.iter().enumerate() {
        fscrypt_slot_set(setup.root_fd(), &volume_key, i, nr)?;
    }
    let _ = home_update_quota_classic(h, Some(setup.root_fd()), temporary.path());

    open_and_shift(h, setup, temporary.path(), h.uid)?;
    let new_home = populate_and_clone(h, setup, UserStorage::Fscrypt, ip)?;
    setup.root_fd = None;
    home_setup_undo_mount(setup, LOG_ERR)?;
    temporary.rename(ip)?;

    log_info!("Everything completed.");
    Ok(new_home)
}

pub fn home_passwd_fscrypt(
    h: &UserRecord,
    setup: &HomeSetup,
    cache: &PasswordCache,
    effective_passwords: &[String],
) -> Result {
    let volume_key = fscrypt_setup(cache, &h.password, setup)?;
    for (slot, p) in effective_passwords.iter().enumerate() {
        fscrypt_slot_set(setup.root_fd(), &volume_key, p, slot)?;
    }

    let root_fd = setup.root_fd();
    let xattrs = flistxattr_malloc(root_fd)
        .map_err(|e| log_error_errno!(e, "Failed to retrieve xattr list"))?;
    for xa in xattrs {
        if slot_nr(&xa).is_none_or(|z| (z as usize) < effective_passwords.len()) {
            continue;
        }
        match xremovexattr(root_fd, "", libc::AT_EMPTY_PATH, &xa) {
            Ok(()) | Err(Errno::ENODATA) => {}
            Err(e) => {
                log_warning_errno!(e, "Failed to remove xattr {xa}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/homework_fscrypt.rs"]
mod tests;
