//! `src/home/homework.c`

use std::ffi::OsString;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::rc::Rc;

use libc::uid_t;
use nix::fcntl::{OFlag, open, openat, renameat};
use nix::mount::{MntFlags, MsFlags};
use nix::sys::stat::{Mode, fchmod, fstat, umask};
use nix::unistd::{Gid, Uid, UnlinkatFlags, fchown, syncfs, unlink, unlinkat};
use sd_basic::blockdev_util::path_is_encrypted;
use sd_basic::chase::{ChaseFlags, chase_fd};
use sd_basic::chown_recursive::fd_chown_recursive;
use sd_basic::copy::{CopyFlags, copy_tree_at};
use sd_basic::env_util::{getenv, getenv_bool};
use sd_basic::errno::{errno_is_disk_space, errno_of, strerror};
use sd_basic::fd_util::{AT_FDCWD, fd_cloexec, fd_get_path, fd_reopen};
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::filesystems::{BTRFS_SUPER_MAGIC, fs_type_to_string};
use sd_basic::fs_util::{XOpenFlags, xopenat_full};
use sd_basic::id128::Id128;
use sd_basic::libcrypt_util::test_password_one;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, log_enabled};
use sd_basic::memory_util::Erased;
use sd_basic::mount_util::{mount_nofollow_verbose, umount_recursive, umount_verbose};
use sd_basic::path_util::{path_equal, path_extract_directory};
use sd_basic::recovery_key::normalize_recovery_key;
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::sd_daemon::SD_LISTEN_FDS_START;
use sd_basic::stat_util::{path_is_fs_type, xstatfsat};
use sd_basic::sync_util::fsync_path_at;
use sd_basic::time::{USEC_PER_SEC, Usec, now, usec_sub_unsigned, usleep_safe};
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::user_util::{get_home_root, uid_is_valid};
use sd_basic::virt::detect_container;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_full_errno, log_full_errno_field, log_info, log_notice, log_warning, log_warning_errno,
};
use sd_bus_shared::bus_unit_util::{
    UnitFreezer, unit_freezer_freeze, unit_freezer_new, unit_freezer_thaw,
};
use sd_dissect::loop_util::LoopDevice;
use sd_home_shared::{
    BlobFds, HOMEWORK_BLOB_FDMAP_FIELD, SecretRecord, UserBinding, UserReconcile,
    UserReconcileMode, UserTest, erase_json, user_record_add_binding, user_record_reconcile,
    user_record_test_home_directory_and_warn, user_record_test_image_path_and_warn,
    user_record_test_password, user_record_test_recovery_key,
};
use sd_shared::cryptsetup_util::{CryptDevice, dlopen_cryptsetup};
use sd_shared::main_func::log_setup;
use sd_shared::{log_error_synthetic, log_full_synthetic};
use sd_userdb::{UserRecord, UserRecordLoadFlags as L, UserStorage};
use sd_varlink::json::{self, FormatFlags, Kind, ParseFlags, Value};

use crate::homework_blob::{home_apply_new_blob_dir, home_reconcile_blob_dirs};
use crate::homework_cifs::{home_activate_cifs, home_create_cifs, home_setup_cifs};
use crate::homework_directory::{
    home_activate_directory, home_create_directory_or_subvolume, home_resize_directory,
    home_setup_directory,
};
use crate::homework_fido2::fido2_use_token;
use crate::homework_fscrypt::{
    FscryptKeySpecifier, FscryptV2KeyUndo, home_create_fscrypt, home_flush_keyring_fscrypt,
    home_passwd_fscrypt, home_setup_fscrypt,
};
use crate::homework_luks::{
    home_activate_luks, home_auto_shrink_luks, home_create_luks, home_deactivate_luks,
    home_get_state_luks, home_lock_luks, home_passwd_luks, home_resize_luks, home_setup_luks,
    home_store_header_identity_luks, home_trim_luks, home_unlock_luks,
    luks_volume_key_size_convert, run_fallocate, run_fitrim, run_mark_dirty,
    wait_for_block_device_gone,
};
use crate::homework_mount::{home_shift_uid, home_unshare_and_mkdir};
use crate::homework_password_cache::{PasswordCache, Secrets, password_cache_load_keyring};
use crate::homework_pkcs11::pkcs11_decrypt_password;
use crate::keyring_util::{KEY_SPEC_SESSION_KEYRING, keyctl_search, keyctl_unlink};

pub const HOME_RUNTIME_WORK_DIR: &str = "/run/systemd/user-home-mount";

/// A wrong password always takes that long, no matter what.
const BAD_PASSWORD_DELAY_USEC: Usec = 3 * USEC_PER_SEC;

bitflags::bitflags! {
    /// How to set up a home directory.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct HomeSetupFlags: u32 {
        /// Open a home that is active already.
        const ALREADY_ACTIVATED = 1 << 0;
        /// Create the subdirectory of the share if it is missing.
        const CIFS_MKDIR = 1 << 1;
        const RESIZE_DONT_SYNC_IDENTITIES = 1 << 2;
        const RESIZE_MINIMIZE = 1 << 3;
        /// Do nothing if that would make it larger.
        const RESIZE_DONT_GROW = 1 << 4;
        const RESIZE_DONT_SHRINK = 1 << 5;
        /// Leave everything open after success.
        const RESIZE_DONT_UNDO = 1 << 6;
        /// Do not allocate the image file.
        const LUKS_DONT_FALLOCATE = 1 << 7;
    }
}

/// A key in the session keyring, which is taken out when this is dropped.
#[derive(Debug, Default)]
pub struct KeySerial(Option<i32>);

impl KeySerial {
    pub fn new(serial: i32) -> Self {
        Self(Some(serial))
    }

    /// Leaves the key in the keyring.
    pub fn leak(&mut self) {
        self.0 = None;
    }
}

impl Drop for KeySerial {
    fn drop(&mut self) {
        if let Some(k) = self.0 {
            keyring_unlink(k);
        }
    }
}

/// What is open and set up while we work on a home, and what has to be undone at the end.
#[derive(Default)]
pub struct HomeSetup {
    /// "home-USER"
    pub dm_name: Option<String>,
    /// "/dev/mapper/home-USER"
    pub dm_node: Option<String>,

    pub loop_device: Option<Rc<LoopDevice>>,
    pub crypt_device: Option<CryptDevice>,
    pub root_fd: Option<OwnedFd>,
    pub image_fd: Option<OwnedFd>,
    pub found_partition_uuid: Id128,
    pub found_luks_uuid: Id128,
    pub found_fs_uuid: Id128,

    pub fscrypt_key_spec: FscryptKeySpecifier,
    pub fscrypt_v2_key_undo: FscryptV2KeyUndo,

    pub volume_key: Option<Erased>,
    pub key_serial: KeySerial,

    pub undo_dm: bool,
    /// Unmount [`HOME_RUNTIME_WORK_DIR`].
    pub undo_mount: bool,
    pub do_offline_fitrim: bool,
    pub do_offline_fallocate: bool,
    pub tolerate_offline_fallocate_enospc: bool,
    pub do_mark_clean: bool,
    pub do_drop_caches: bool,

    pub partition_offset: u64,
    pub partition_size: u64,

    /// The home directory is this one below [`HOME_RUNTIME_WORK_DIR`].
    pub mount_suffix: Option<String>,
    pub temporary_image_path: Option<String>,
}

#[expect(
    clippy::expect_used,
    reason = "upstream asserts the same: the steps before have set these"
)]
impl HomeSetup {
    pub fn root_fd(&self) -> BorrowedFd<'_> {
        self.root_fd
            .as_ref()
            .expect("the home directory is open")
            .as_fd()
    }

    pub fn image_fd(&self) -> BorrowedFd<'_> {
        self.image_fd.as_ref().expect("the image is open").as_fd()
    }

    pub fn crypt_device(&self) -> &CryptDevice {
        self.crypt_device.as_ref().expect("the LUKS device is open")
    }

    pub fn loop_device(&self) -> &LoopDevice {
        self.loop_device.as_ref().expect("the loop device is open")
    }

    pub fn volume_key(&self) -> &Erased {
        self.volume_key
            .as_ref()
            .expect("comes with the LUKS device")
    }

    pub fn dm_name(&self) -> &str {
        self.dm_name.as_deref().expect("make_dm_names() was called")
    }

    pub fn dm_node(&self) -> &str {
        self.dm_node.as_deref().expect("make_dm_names() was called")
    }
}

impl Drop for HomeSetup {
    fn drop(&mut self) {
        let _ = home_setup_done(self);
    }
}

/// Ends a forked child without running what the parent has registered for its own exit.
pub fn exit_child(status: i32) -> ! {
    // SAFETY: does not return.
    unsafe { libc::_exit(status) }
}

fn is_blank_object(v: Option<&Value>) -> bool {
    match v.map(Value::kind) {
        None | Some(Kind::Null) => true,
        Some(Kind::Object(m)) => m.is_empty(),
        Some(_) => false,
    }
}

/// Whether one of the passwords, or a security token, unlocks the record `h`. If it has nothing to unlock it with the
/// result is false, or with `strict_verify` an error.
///
/// This happens several times during one operation: for the record of the host, for the one in the LUKS header and for
/// the one in the home directory. `cache` keeps the passwords that tokens gave us, so that this is not repeated each
/// time. If it has the volume key from the keyring of the kernel no password is needed, but it is checked if there
/// is one. So the caller has to consider whether that is enough: a key in the keyring means that the home is active, and
/// the user had to authenticate for that. ChangePassword() and Authenticate() want more.
#[expect(
    clippy::too_many_lines,
    reason = "the attempts in the order of upstream's function"
)]
pub fn user_record_authenticate(
    h: &UserRecord,
    secret: &UserRecord,
    cache: &mut PasswordCache,
    strict_verify: bool,
) -> Result<bool> {
    let mut need_password = false;
    let mut need_recovery_key = false;
    // In the order of relevance: the most important or interesting one is returned.
    const TOKEN_ERRORS: [Errno; 10] = [
        // Only one try is left for the PIN, or few
        Errno::EUCLEAN,
        Errno::ETOOMANYREFS,
        // The PIN is wrong, or locked
        Errno::ENOLCK,
        Errno::EOWNERDEAD,
        // The user did not react
        Errno::ENOSTR,
        // Something is not permitted: the protected authentication path, asking for presence and for verification
        Errno::ERFKILL,
        Errno::EMEDIUMTYPE,
        Errno::ENOCSI,
        // A PIN is needed, or the token
        Errno::ENOANO,
        Errno::EBADSLT,
    ];
    let mut token_errors = [false; TOKEN_ERRORS.len()];
    let mut token_failed = |e: Errno, known: &[Errno]| -> Result {
        // No token is plugged in
        let e = if e == Errno::EAGAIN {
            Errno::EBADSLT
        } else {
            e
        };
        match TOKEN_ERRORS.iter().position(|t| *t == e) {
            Some(i) if known.contains(&e) => {
                token_errors[i] = true;
                Ok(())
            }
            _ => Err(e),
        }
    };

    if cache.volume_key.is_some() && is_blank_object(secret.json.get("secret")) {
        log_info!("LUKS volume key from keyring unlocks user record.");
        return Ok(true);
    }

    match user_record_test_password(h, secret) {
        Err(Errno::ENOKEY) => need_password = true,
        Err(e @ Errno::ENXIO) => {
            log_debug_errno_field!(
                e,
                "User record has no hashed passwords, plaintext passwords not tested.",
            );
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to validate password of record")),
        Ok(()) => {
            log_info!("Provided password unlocks user record.");
            return Ok(true);
        }
    }
    match user_record_test_recovery_key(h, secret) {
        Err(Errno::ENOKEY) => need_recovery_key = true,
        Err(e @ Errno::ENXIO) => {
            log_debug_errno_field!(
                e,
                "User record has no recovery keys, plaintext passwords not tested against it.",
            );
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to validate the recovery key of the record"
            ));
        }
        Ok(()) => {
            log_info!("Provided password is a recovery key that unlocks the user record.");
            return Ok(true);
        }
    }
    if need_password && need_recovery_key {
        log_info!(
            "None of the supplied plaintext passwords unlock the user record's hashed passwords or recovery keys."
        );
    } else if need_password {
        log_info!(
            "None of the supplied plaintext passwords unlock the user record's hashed passwords."
        );
    } else {
        log_info!(
            "None of the supplied plaintext passwords unlock the user record's hashed recovery keys."
        );
    }

    let test = |hashed: &Option<String>, password: &str| {
        test_password_one(hashed.as_deref().ok_or(Errno::EINVAL)?, password)
    };
    for i in &h.pkcs11_encrypted_key {
        for pp in cache.pkcs11_passwords.iter() {
            if test(&i.hashed_password, pp)
                .map_err(|e| log_error_errno!(e, "Failed to check supplied PKCS#11 password"))?
            {
                log_info!("Previously acquired PKCS#11 password unlocks user record.");
                return Ok(true);
            }
        }
    }
    for i in &h.fido2_hmac_salt {
        for pp in cache.fido2_passwords.iter() {
            if test(&i.hashed_password, pp)
                .map_err(|e| log_error_errno!(e, "Failed to check supplied FIDO2 password"))?
            {
                log_info!("Previously acquired FIDO2 password unlocks user record.");
                return Ok(true);
            }
        }
    }

    for i in &h.pkcs11_encrypted_key {
        let password = match pkcs11_decrypt_password(secret, i) {
            Ok(password) => password,
            Err(e) => {
                use Errno as E;
                let known = [
                    E::EBADSLT,
                    E::ENOANO,
                    E::ERFKILL,
                    E::EOWNERDEAD,
                    E::ENOLCK,
                    E::ETOOMANYREFS,
                    E::EUCLEAN,
                ];
                token_failed(e, &known)?;
                continue;
            }
        };
        let uri = i.uri.as_deref().unwrap_or("(null)");
        let password = password_str(&password)?;
        if !test(&i.hashed_password, password)
            .map_err(|e| log_error_errno!(e, "Failed to test PKCS#11 password"))?
        {
            return Err(log_error_synthetic!(
                Errno::EPERM,
                "Configured PKCS#11 security token {uri} does not decrypt encrypted key correctly."
            ));
        }
        log_info!("Decrypted password from PKCS#11 security token {uri} unlocks user record.");
        cache.pkcs11_passwords.push(password);
        return Ok(true);
    }

    for i in &h.fido2_hmac_salt {
        let password = match fido2_use_token(h, secret, i) {
            Ok(password) => password,
            Err(e) => {
                use Errno as E;
                let known = [
                    E::EBADSLT,
                    E::ENOANO,
                    E::EOWNERDEAD,
                    E::ENOLCK,
                    E::EMEDIUMTYPE,
                    E::ENOCSI,
                    E::ENOSTR,
                ];
                token_failed(e, &known)?;
                continue;
            }
        };
        let password = password_str(&password)?;
        if !test(&i.hashed_password, password)
            .map_err(|e| log_error_errno!(e, "Failed to test FIDO2 password"))?
        {
            return Err(log_error_synthetic!(
                Errno::EPERM,
                "Configured FIDO2 security token does not decrypt encrypted key correctly."
            ));
        }
        log_info!("Decrypted password from FIDO2 security token unlocks user record.");
        cache.fido2_passwords.push(password);
        return Ok(true);
    }

    if let Some(i) = token_errors.iter().position(|b| *b) {
        return Err(TOKEN_ERRORS[i]);
    }
    if need_password {
        return Err(Errno::ENOKEY);
    }
    if need_recovery_key {
        return Err(Errno::EREMOTEIO);
    }

    if strict_verify {
        return Err(sd_basic::log_debug_synthetic!(
            Errno::EKEYREVOKED,
            "No hashed passwords, no recovery keys and no PKCS#11/FIDO2 tokens defined, cannot authenticate user record, refusing.",
        ));
    }
    // The record may be a synthetic one without anything to authenticate with. The next ones, of the LUKS header or
    // the home directory, are always checked strictly.
    log_debug!(
        "No hashed passwords, not recovery keys and no PKCS#11 tokens defined in record, cannot authenticate user record. Deferring to embedded user record."
    );
    Ok(false)
}

/// Passwords from tokens are Base64.
fn password_str(password: &Erased) -> Result<&str> {
    std::str::from_utf8(password).map_err(|_e| Errno::EINVAL)
}

/// Makes the kernel forget all file contents, names and inodes that it has cached.
fn drop_caches_now() {
    match write_string_file(
        "/proc/sys/vm/drop_caches",
        "3\n",
        WriteStringFileFlags::DISABLE_BUFFER,
    ) {
        Ok(()) => log_debug!("Dropped caches."),
        Err(e) => {
            log_warning_errno!(e, "Failed to drop caches, ignoring");
        }
    }
}

pub fn home_setup_undo_mount(setup: &mut HomeSetup, level: i32) -> Result<bool> {
    if !setup.undo_mount {
        return Ok(false);
    }
    umount_recursive(HOME_RUNTIME_WORK_DIR, MntFlags::empty()).inspect_err(|&e| {
        // The function itself logs at debug level already.
        if level < LOG_DEBUG {
            log_full_errno!(
                level,
                e,
                "Failed to unmount mount tree below {HOME_RUNTIME_WORK_DIR}"
            );
        }
    })?;
    setup.undo_mount = false;
    Ok(true)
}

pub fn home_setup_undo_dm(setup: &mut HomeSetup, level: i32) -> Result<bool> {
    let undo = setup.undo_dm;
    if undo {
        setup
            .crypt_device()
            .deactivate_by_name(setup.dm_name(), 0)
            .map_err(|e| log_full_errno!(level, e, "Failed to deactivate LUKS device"))?;
        // It may have been removed asynchronously after unmounting, if it was marked for that.
        let _ = wait_for_block_device_gone(setup, 30 * USEC_PER_SEC);
        setup.undo_dm = false;
    }
    setup.crypt_device = None;
    Ok(undo)
}

pub fn keyring_unlink(k: i32) {
    if let Err(e) = keyctl_unlink(k, KEY_SPEC_SESSION_KEYRING) {
        log_debug_errno!(
            e,
            "Failed to unlink key from session kernel keyring, ignoring"
        );
    }
}

fn keyring_flush(h: &UserRecord) {
    if h.storage() == UserStorage::Fscrypt {
        let _ = home_flush_keyring_fscrypt(h);
    }
    let name = format!(
        "homework-user-{}",
        h.user_name.as_deref().unwrap_or_default()
    );
    match keyctl_search(KEY_SPEC_SESSION_KEYRING, "user", &name) {
        Ok(serial) => keyring_unlink(serial),
        Err(e) => {
            log_debug_errno!(e, "Failed to find kernel keyring entry for user, ignoring");
        }
    }
}

/// Undoes whatever is still set up. Of several errors the last one is returned.
pub fn home_setup_done(setup: &mut HomeSetup) -> Result {
    let mut r = Ok(());

    if let Some(root_fd) = setup.root_fd.take() {
        if setup.do_offline_fitrim
            && let Err(e) = run_fitrim(root_fd.as_fd())
        {
            r = Err(e);
        }
        if let Err(e) = syncfs(&root_fd) {
            log_debug_errno!(e, "Failed to synchronize home directory, ignoring");
        }
    }

    if let Err(e) = home_setup_undo_mount(setup, LOG_DEBUG) {
        r = Err(e);
    }
    if let Err(e) = home_setup_undo_dm(setup, LOG_DEBUG) {
        r = Err(e);
    }

    if let Some(image_fd) = setup.image_fd.take() {
        if setup.do_offline_fallocate {
            match run_fallocate(image_fd.as_fd(), None) {
                Err(e) if setup.tolerate_offline_fallocate_enospc && errno_is_disk_space(e) => {
                    log_warning_errno!(e, "Failed to allocate backing file, ignoring");
                }
                Err(e) => r = Err(e),
                Ok(()) => {}
            }
        }
        if setup.do_mark_clean
            && let Err(e) = run_mark_dirty(image_fd.as_fd(), false)
        {
            r = Err(e);
        }
    }

    if let Some(path) = setup.temporary_image_path.take()
        && let Err(e) = unlink(path.as_str())
    {
        log_debug_errno!(
            e,
            "Failed to remove temporary image file '{path}', ignoring"
        );
    }

    setup.key_serial = KeySerial::default();
    // The key that home_setup_fscrypt() installed, if no active home owns it.
    setup.fscrypt_v2_key_undo.fire();

    setup.undo_mount = false;
    setup.undo_dm = false;
    setup.do_offline_fitrim = false;
    setup.do_offline_fallocate = false;
    setup.tolerate_offline_fallocate_enospc = false;
    setup.do_mark_clean = false;

    setup.dm_name = None;
    setup.dm_node = None;
    setup.loop_device = None;
    setup.volume_key = None;

    if setup.do_drop_caches {
        drop_caches_now();
    }
    setup.mount_suffix = None;
    r
}

/// Makes a home directory accessible, through `setup.root_fd` and not by its path. Returns the record from the LUKS
/// header if there is one, and the caller wants it.
#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream has the same assertions"
)]
pub fn home_setup(
    h: &UserRecord,
    flags: HomeSetupFlags,
    setup: &mut HomeSetup,
    cache: &mut PasswordCache,
    want_header_home: bool,
) -> Result<Option<UserRecord>> {
    assert!(
        setup.loop_device.is_none() && setup.crypt_device.is_none() && setup.root_fd.is_none(),
        "the home is set up already"
    );
    assert!(
        !setup.undo_dm && !setup.undo_mount,
        "nothing is to be undone yet"
    );

    // Who sets it up drops the caches at the end.
    if !flags.contains(HomeSetupFlags::ALREADY_ACTIVATED) {
        setup.do_drop_caches |= h.drop_caches();
    }

    match h.storage() {
        UserStorage::Luks => {
            return home_setup_luks(h, flags, None, setup, cache, want_header_home);
        }
        UserStorage::Subvolume | UserStorage::Directory => home_setup_directory(h, setup)?,
        UserStorage::Fscrypt => home_setup_fscrypt(h, flags, setup, cache)?,
        UserStorage::Cifs => home_setup_cifs(h, flags, setup)?,
        UserStorage::Classic => {
            return Err(log_error_synthetic!(
                Errno::ENOLINK,
                "Processing home directories of type '{}' currently not supported.",
                h.storage()
            ));
        }
    }
    Ok(None)
}

/// Some file systems, such as btrfs, only know how much space is free once they are synced.
pub fn home_sync_and_statfs(root_fd: BorrowedFd<'_>) -> Result<libc::statfs> {
    syncfs(root_fd).map_err(|e| log_error_errno!(e, "Failed to synchronize file system"))?;
    let sfs = xstatfsat(root_fd, "")
        .map_err(|e| log_error_errno!(e, "Failed to statfs() file system"))?;
    log_info!("Synchronized disk.");
    Ok(sfs)
}

fn read_identity_file(root_fd: BorrowedFd<'_>) -> Result<Value> {
    let flags = OFlag::O_RDONLY
        | OFlag::O_CLOEXEC
        | OFlag::O_NOCTTY
        | OFlag::O_NOFOLLOW
        | OFlag::O_NONBLOCK;
    let identity_fd = xopenat_full(
        root_fd,
        ".identity",
        flags,
        XOpenFlags::REGULAR,
        libc::mode_t::MAX,
    )
    .map_err(|e| log_error_errno!(e, "Failed to open .identity file in home directory"))?;
    let v = json::parse_file(
        &mut File::from(identity_fd),
        Some(".identity"),
        ParseFlags::MUST_BE_OBJECT,
    )
    .map_err(|e| {
        log_error_errno!(
            e.errno,
            "[.identity:{}:{}] Failed to parse JSON data",
            e.line,
            e.column
        )
    })?;
    log_info!("Read embedded .identity file.");
    Ok(v)
}

fn write_identity_file(root_fd: BorrowedFd<'_>, v: &Value, uid: uid_t) -> Result {
    let mut normalized = v.clone();
    if let Err(e) = json::normalize(&mut normalized) {
        log_warning_errno!(e, "Failed to normalize user record, ignoring");
    }

    let name = tempfn_random(".identity", None)?;
    let flags = OFlag::O_WRONLY
        | OFlag::O_CREAT
        | OFlag::O_EXCL
        | OFlag::O_CLOEXEC
        | OFlag::O_NOCTTY
        | OFlag::O_NOFOLLOW;
    let fd = openat(root_fd, name.as_str(), flags, Mode::S_IRUSR | Mode::S_IWUSR)
        .map_err(|e| log_error_errno!(e, "Failed to create .identity file in home directory"))?;
    let mut identity_file = File::from(fd);

    let mut fill = || {
        json::format(&normalized, FormatFlags::PRETTY)
            .and_then(|text| {
                identity_file
                    .write_all(text.as_bytes())
                    .map_err(|e| errno_of(&e))
            })
            .map_err(|e| log_error_errno!(e, "Failed to write .identity file"))?;
        fchown(
            &identity_file,
            Some(Uid::from_raw(uid)),
            Some(Gid::from_raw(uid)),
        )
        .map_err(|e| log_error_errno!(e, "Failed to change ownership of identity file"))?;
        renameat(root_fd, name.as_str(), root_fd, ".identity")
            .map_err(|e| log_error_errno!(e, "Failed to move identity file into place"))
    };
    fill().inspect_err(|_| {
        let _ = unlinkat(root_fd, name.as_str(), UnlinkatFlags::NoRemoveDir);
    })?;
    log_info!("Wrote embedded .identity file.");
    Ok(())
}

pub struct LoadedIdentity {
    pub reconciled: UserReconcile,
    pub embedded_home: UserRecord,
    pub new_home: UserRecord,
}

/// Loads the record in the home directory. Of it, the one of the host and the one in the LUKS header, if any, the newest
/// wins.
#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
pub fn home_load_embedded_identity(
    h: &UserRecord,
    root_fd: BorrowedFd<'_>,
    header_home: Option<&UserRecord>,
    mut mode: UserReconcileMode,
    cache: &mut PasswordCache,
) -> Result<LoadedIdentity> {
    let v = read_identity_file(root_fd)?;
    let embedded_home = UserRecord::load(&v, L::LOAD_EMBEDDED | L::PERMISSIVE)?;
    if !h.compatible(&embedded_home) {
        return Err(log_error_synthetic!(
            Errno::EREMCHG,
            "Embedded home record not compatible with host record, refusing."
        ));
    }

    // The credentials have to unlock the embedded records too.
    let authenticated = user_record_authenticate(&embedded_home, h, cache, true)?;
    assert!(authenticated, "strict verification insists on a password");

    let intermediate_home;
    let mut h = h;
    if let Some(header_home) = header_home {
        // Here it is fine if the record of the host is just as new. Then the embedded one has to be older, so that at least
        // one of the two is updated.
        let header_mode = if mode == UserReconcileMode::RequireNewer {
            UserReconcileMode::RequireNewerOrEqual
        } else {
            mode
        };
        let (reconciled, record) =
            user_record_reconcile(h, header_home, header_mode).map_err(|e| match e {
                Errno::EREMCHG => {
                    log_full_errno_field!(
                        LOG_ERR,
                        e,
                        "Identity stored on host and in header don't match, refusing."
                    )
                }
                Errno::ESTALE => {
                    log_full_errno_field!(
                        LOG_ERR,
                        e,
                        "Embedded identity record is newer than supplied record, refusing."
                    )
                }
                _ => log_error_errno!(e, "Failed to reconcile host and header identities"),
            })?;
        match reconciled {
            UserReconcile::EmbeddedWon => {
                log_info!("Reconciling header user identity completed (header version was newer).");
            }
            UserReconcile::HostWon => {
                log_info!("Reconciling header user identity completed (host version was newer).");
                // The header will be updated, so the embedded record does not have to be.
                if mode == UserReconcileMode::RequireNewer {
                    mode = UserReconcileMode::RequireNewerOrEqual;
                }
            }
            UserReconcile::Identical => log_info!(
                "Reconciling user identities completed (host and header version were identical)."
            ),
        }
        intermediate_home = record;
        h = &intermediate_home;
    }

    let (reconciled, new_home) =
        user_record_reconcile(h, &embedded_home, mode).map_err(|e| match e {
            Errno::EREMCHG => log_full_errno_field!(
                LOG_ERR,
                e,
                "Identity stored on host and in home don't match, refusing."
            ),
            Errno::ESTALE => log_full_errno_field!(
                LOG_ERR,
                e,
                "Embedded identity record is equally new or newer than supplied record, refusing."
            ),
            _ => log_error_errno!(e, "Failed to reconcile host and embedded identities"),
        })?;
    match reconciled {
        UserReconcile::EmbeddedWon => {
            log_info!("Reconciling embedded user identity completed (embedded version was newer).");
        }
        UserReconcile::HostWon => {
            log_info!("Reconciling embedded user identity completed (host version was newer).");
        }
        UserReconcile::Identical => log_info!(
            "Reconciling embedded user identity completed (host and embedded version were identical)."
        ),
    }
    Ok(LoadedIdentity {
        reconciled,
        embedded_home,
        new_home,
    })
}

/// Returns whether anything changed.
pub fn home_store_embedded_identity(
    h: &UserRecord,
    root_fd: BorrowedFd<'_>,
    old_home: Option<&UserRecord>,
) -> Result<bool> {
    let embedded = h
        .clone_with(L::EXTRACT_EMBEDDED | L::PERMISSIVE)
        .map_err(|e| log_error_errno!(e, "Failed to determine new embedded record"))?;
    if old_home.is_some_and(|old| old.equal(&embedded)) {
        log_debug!("Not updating embedded home record.");
        return Ok(false);
    }
    write_identity_file(root_fd, &embedded.json, h.uid)?;
    Ok(true)
}

fn file_system_type_fd(fd: BorrowedFd<'_>) -> Option<&'static str> {
    match xstatfsat(fd, "") {
        Ok(sfs) => fs_type_to_string(sfs.f_type as _),
        Err(e) => {
            log_debug_errno!(e, "Failed to statfs()");
            None
        }
    }
}

pub fn home_extend_embedded_identity(
    h: &mut UserRecord,
    used: &UserRecord,
    setup: &HomeSetup,
) -> Result {
    let cd = setup.crypt_device.as_ref();
    let cipher = cd.and_then(CryptDevice::cipher);
    let cipher_mode = cd.and_then(CryptDevice::cipher_mode);
    let binding = UserBinding {
        storage: Some(used.storage()),
        image_path: used.image_path(),
        partition_uuid: setup.found_partition_uuid,
        luks_uuid: setup.found_luks_uuid,
        fs_uuid: setup.found_fs_uuid,
        luks_cipher: cipher.as_deref(),
        luks_cipher_mode: cipher_mode.as_deref(),
        luks_volume_key_size: cd.map_or(u64::MAX, luks_volume_key_size_convert),
        file_system_type: file_system_type_fd(setup.root_fd()),
        home_directory: Some(used.home_directory()),
        uid: used.uid,
        gid: used.uid,
    };
    user_record_add_binding(h, &binding)
        .map_err(|e| log_error_errno!(e, "Failed to update binding in record"))
}

fn chown_recursive_directory(root_fd: BorrowedFd<'_>, uid: uid_t) -> Result {
    let changed = fd_chown_recursive(root_fd, uid, uid, 0o777)
        .map_err(|e| log_error_errno!(e, "Failed to change ownership of files and directories"))?;
    if changed {
        log_info!("Recursive changing of ownership completed.");
    } else {
        log_info!("Recursive changing of ownership not necessary, skipped.");
    }
    Ok(())
}

/// Maps the UID that the files have to the one of the user, if possible, which spares the chown() later.
pub fn home_maybe_shift_uid(
    h: &UserRecord,
    flags: HomeSetupFlags,
    setup: &mut HomeSetup,
) -> Result {
    if flags.contains(HomeSetupFlags::ALREADY_ACTIVATED) {
        return Ok(());
    }
    let st = fstat(setup.root_fd())
        .map_err(|e| log_error_errno!(e, "Failed to stat() home directory"))?;

    // Also if the UID is right already, since this takes the UIDs of the other users out.
    if let Ok(Some(mount_fd)) = home_shift_uid(setup.root_fd(), None, st.st_uid, h.uid) {
        setup.root_fd = None;
        let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
        let fd = fd_reopen(mount_fd.as_fd(), oflags).map_err(|e| {
            log_error_errno!(e, "Failed to convert mount fd into regular directory fd")
        })?;
        setup.root_fd = Some(fd);
    }
    Ok(())
}

/// The work on the identity when a home is activated: loads the record from the home directory, reconciles it with
/// ours, and gives all files to the user.
pub fn home_refresh(
    h: &UserRecord,
    flags: HomeSetupFlags,
    setup: &mut HomeSetup,
    header_home: Option<&UserRecord>,
    cache: &mut PasswordCache,
) -> Result<(UserRecord, libc::statfs)> {
    let loaded = home_load_embedded_identity(
        h,
        setup.root_fd(),
        header_home,
        UserReconcileMode::Any,
        cache,
    )?;
    let new_home = loaded.new_home;

    home_maybe_shift_uid(h, flags, setup)?;
    home_store_header_identity_luks(&new_home, setup, header_home)?;
    home_store_embedded_identity(&new_home, setup.root_fd(), Some(&loaded.embedded_home))?;
    home_reconcile_blob_dirs(&new_home, setup.root_fd(), loaded.reconciled)?;
    chown_recursive_directory(setup.root_fd(), h.uid)?;
    let sfs = home_sync_and_statfs(setup.root_fd())?;
    Ok((new_home, sfs))
}

fn user_name(h: &UserRecord, message: &str) -> Result<String> {
    h.user_name
        .clone()
        .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "{message}"))
}

fn refuse_storage(h: &UserRecord, what: &str) -> Errno {
    log_error_synthetic!(
        Errno::ENOTTY,
        "{what} home directories of type '{}' currently not supported.",
        h.storage()
    )
}

fn check_storage(h: &UserRecord, what: &str) -> Result {
    if h.storage() == UserStorage::Classic {
        return Err(refuse_storage(h, what));
    }
    Ok(())
}

fn home_activate(h: &UserRecord) -> Result<Option<UserRecord>> {
    let mut cache = PasswordCache::default();
    let mut setup = HomeSetup::default();
    let flags = HomeSetupFlags::empty();

    user_name(h, "User record lacks user name, refusing.")?;
    if !uid_is_valid(h.uid) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "User record lacks UID, refusing."
        ));
    }
    check_storage(h, "Activating")?;

    user_record_authenticate(h, h, &mut cache, false)?;

    if user_record_test_home_directory_and_warn(h)? == UserTest::Mounted {
        return Err(log_error_synthetic!(
            Errno::EALREADY,
            "Home directory {} is already mounted, refusing.",
            h.home_directory()
        ));
    }
    if user_record_test_image_path_and_warn(h)? == UserTest::Absent {
        return Err(log_error_synthetic!(
            Errno::ENETUNREACH,
            "Image path {} is missing, refusing.",
            h.image_path().unwrap_or("(null)")
        ));
    }

    let new_home = match h.storage() {
        UserStorage::Luks => home_activate_luks(h, flags, &mut setup, &mut cache)?,
        UserStorage::Cifs => home_activate_cifs(h, flags, &mut setup, &mut cache)?,
        _ => home_activate_directory(h, flags, &mut setup, &mut cache)?,
    };
    Ok((!h.equal(&new_home)).then_some(new_home))
}

fn home_deactivate(h: &UserRecord, force: bool) -> Result {
    let mut cache = PasswordCache::default();
    let mut setup = HomeSetup::default();
    let mut done = false;

    user_name(h, "User record incomplete, refusing.")?;
    check_storage(h, "Deactivating")?;
    let luks = h.storage() == UserStorage::Luks;
    let hd = h.home_directory();

    if user_record_test_home_directory_and_warn(h)? == UserTest::Mounted {
        let mut umount_flags = MntFlags::UMOUNT_NOFOLLOW;
        if force {
            umount_flags |= MntFlags::MNT_FORCE | MntFlags::MNT_DETACH;
        }

        // First move the mount to where nobody else sees it.
        home_unshare_and_mkdir()?;
        mount_nofollow_verbose(
            LOG_ERR,
            Some(hd),
            HOME_RUNTIME_WORK_DIR,
            None,
            MsFlags::MS_BIND,
            None,
        )?;
        setup.undo_mount = true;
        let oflags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        setup.root_fd = Some(
            open(HOME_RUNTIME_WORK_DIR, oflags, Mode::empty())
                .map_err(|e| log_error_errno!(e, "Failed to open moved home directory"))?,
        );
        umount_verbose(LOG_ERR, hd, umount_flags)?;

        if luks {
            // Shrinking takes the key to the device.
            password_cache_load_keyring(h, &mut cache);
            home_trim_luks(h, &setup);
        }
        // Dropping the caches later only works for what is on disk.
        match syncfs(setup.root_fd()) {
            Ok(()) => log_info!("Syncing completed."),
            Err(e) => {
                log_debug_errno!(e, "Failed to synchronize home directory, ignoring");
            }
        }
        if luks {
            let _ = home_auto_shrink_luks(h, &mut setup, &mut cache);
        }

        setup.root_fd = None;
        umount_verbose(LOG_ERR, HOME_RUNTIME_WORK_DIR, umount_flags)?;
        setup.undo_mount = false;
        if h.drop_caches() {
            setup.do_drop_caches = true;
        }
        log_info!("Unmounting completed.");
        done = true;
    } else {
        log_info!("Directory {hd} is already unmounted.");
    }

    if luks && home_deactivate_luks(h, &mut setup)? {
        done = true;
    }
    keyring_flush(h);

    if !done {
        return Err(log_error_synthetic!(Errno::ENOEXEC, "Home is not active."));
    }
    if setup.do_drop_caches {
        setup.do_drop_caches = false;
        drop_caches_now();
    }
    log_info!("Everything completed.");
    Ok(())
}

fn copy_skel(h: &UserRecord, root_fd: BorrowedFd<'_>, skel: &str) -> Result {
    let r = chase_fd(skel, None, ChaseFlags::MUST_BE_DIRECTORY);
    if matches!(r, Err(Errno::ENOENT)) {
        log_info!("Skeleton directory {skel} missing, ignoring.");
        return Ok(());
    }
    let flags = CopyFlags::MERGE | CopyFlags::REPLACE;
    r.and_then(|skel_fd| {
        copy_tree_at(
            skel_fd.as_fd(),
            "",
            root_fd,
            ".",
            Some(h.uid),
            Some(h.gid()),
            flags,
        )
    })
    .map_err(|e| log_error_errno!(e, "Failed to copy in {skel}"))?;
    log_info!("Copying in {skel} completed.");
    Ok(())
}

fn change_access_mode(root_fd: BorrowedFd<'_>, m: libc::mode_t) -> Result {
    fchmod(root_fd, Mode::from_bits_truncate(m))
        .map_err(|e| log_error_errno!(e, "Failed to change access mode of top-level directory"))?;
    log_info!("Changed top-level directory access mode to 0{m:o}.");
    Ok(())
}

pub fn home_populate(h: &UserRecord, dir_fd: BorrowedFd<'_>) -> Result {
    copy_skel(h, dir_fd, h.skeleton_directory())?;
    home_store_embedded_identity(h, dir_fd, None)?;
    home_reconcile_blob_dirs(h, dir_fd, UserReconcile::HostWon)?;
    chown_recursive_directory(dir_fd, h.uid)?;
    change_access_mode(dir_fd, h.access_mode())
}

/// The passwords to set for LUKS or fscrypt: for each hash in the record we need the password in plain text, or LUKS and
/// the login would accept different ones.
///
/// At least one has to be a classic password, as a fallback that does not need a token, and since changing the password
/// takes the old one then.
fn user_record_compile_effective_passwords(
    h: &UserRecord,
    cache: &mut PasswordCache,
) -> Result<Secrets> {
    let mut effective = Secrets::default();

    if h.hashed_password.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "User record has no hashed passwords, refusing."
        ));
    }
    for i in &h.hashed_password {
        log_debug!("Looking for plaintext password for: {i}");
        let mut found = false;
        for j in &h.password {
            found = test_password_one(i, j)
                .map_err(|e| log_error_errno!(e, "Failed to test plaintext password"))?;
            if found {
                effective.push(j);
                log_debug!("Found literal plaintext password.");
                break;
            }
        }
        if !found {
            return Err(log_error_synthetic!(
                Errno::ENOKEY,
                "Missing plaintext password for defined hashed password"
            ));
        }
    }

    for i in &h.recovery_key {
        let hashed = i.hashed_password.as_deref().ok_or(Errno::EINVAL)?;
        log_debug!("Looking for plaintext recovery key for: {hashed}");
        let mut found = false;
        for j in &h.password {
            let mangled;
            let p = if i.kind.as_deref() == Some("modhex64") {
                mangled = match normalize_recovery_key(j) {
                    // Probably a regular password
                    Err(Errno::EINVAL) => continue,
                    r => r.map_err(|e| log_error_errno!(e, "Failed to normalize recovery key"))?,
                };
                &mangled
            } else {
                j
            };
            found = test_password_one(hashed, p)
                .map_err(|e| log_error_errno!(e, "Failed to test plaintext recovery key"))?;
            if found {
                effective.push(p);
                log_debug!("Found plaintext recovery key.");
                break;
            }
        }
        if !found {
            return Err(log_error_synthetic!(
                Errno::EREMOTEIO,
                "Missing plaintext recovery key for defined recovery key."
            ));
        }
    }

    let check = |hashed: &Option<String>, password: &str, what: &str| {
        let matches = hashed
            .as_deref()
            .ok_or(Errno::EINVAL)
            .and_then(|hashed| test_password_one(hashed, password))
            .map_err(|e| log_error_errno!(e, "Failed to test {what} password"))?;
        if !matches {
            return Err(log_error_synthetic!(
                Errno::EPERM,
                "Decrypted password from token is not correct, refusing."
            ));
        }
        Ok(())
    };
    for i in &h.pkcs11_encrypted_key {
        let password = match pkcs11_decrypt_password(h, i) {
            Err(Errno::EAGAIN) => return Err(Errno::EBADSLT),
            r => r?,
        };
        let password = password_str(&password)?;
        check(&i.hashed_password, password, "PKCS#11")?;
        effective.push(password);
        cache.pkcs11_passwords.push(password);
    }
    for i in &h.fido2_hmac_salt {
        let password = fido2_use_token(h, h, i)?;
        let password = password_str(&password)?;
        check(&i.hashed_password, password, "FIDO2")?;
        effective.push(password);
        cache.fido2_passwords.push(password);
    }
    Ok(effective)
}

/// LUKS, unless we are in a container without loop devices and device mapper, or /home is encrypted anyway.
fn determine_default_storage() -> Result<UserStorage> {
    // homed tells us what is configured.
    if let Some(e) = getenv("SYSTEMD_HOME_DEFAULT_STORAGE") {
        match UserStorage::from_string(&e) {
            None => {
                log_warning!(
                    "$SYSTEMD_HOME_DEFAULT_STORAGE set to invalid storage type, ignoring: {e}"
                );
            }
            Some(storage) => {
                log_info!("Using configured default storage '{storage}'.");
                return Ok(storage);
            }
        }
    }

    let luks = UserStorage::Luks;
    let home_root = get_home_root();
    let container = detect_container()
        .map_err(|e| log_error_errno!(e, "Failed to determine whether we are in a container"))?;
    if container.is_container() {
        log_info!("Running in container, not using '{luks}' storage.");
    } else {
        let encrypted = path_is_encrypted(&home_root).unwrap_or_else(|e| {
            log_warning_errno!(
                e,
                "Failed to determine if {home_root} is encrypted, ignoring"
            );
            false
        });
        if encrypted {
            log_info!(
                "{home_root} is encrypted, not using '{luks}' storage, in order to avoid double encryption."
            );
        } else if dlopen_cryptsetup(LOG_DEBUG).is_err() {
            log_info!("Not using '{luks}' storage, since libcryptsetup could not be loaded.");
        } else {
            log_info!("Using automatic default storage of '{luks}'.");
            return Ok(luks);
        }
    }

    let btrfs = path_is_fs_type(&home_root, BTRFS_SUPER_MAGIC).unwrap_or_else(|e| {
        log_warning_errno!(
            e,
            "Failed to determine file system of {home_root}, ignoring"
        );
        false
    });
    if btrfs {
        log_info!(
            "{home_root} is on btrfs, using '{}' as storage.",
            UserStorage::Subvolume
        );
        Ok(UserStorage::Subvolume)
    } else {
        log_info!(
            "{home_root} is on simple file system, using '{}' as storage.",
            UserStorage::Directory
        );
        Ok(UserStorage::Directory)
    }
}

fn home_create(h: &mut UserRecord, blobs: Option<&BlobFds>) -> Result<Option<UserRecord>> {
    let mut cache = PasswordCache::default();
    let mut setup = HomeSetup::default();

    user_name(h, "User record lacks name, refusing.")?;
    if !uid_is_valid(h.uid) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "User record lacks UID, refusing."
        ));
    }
    let effective_passwords = user_record_compile_effective_passwords(h, &mut cache)?;

    if user_record_test_home_directory_and_warn(h)? != UserTest::Absent {
        return Err(log_error_synthetic!(
            Errno::EEXIST,
            "Home directory {} already exists, refusing.",
            h.home_directory()
        ));
    }

    let new_storage = match h.storage {
        None => Some(determine_default_storage()?),
        Some(_) => None,
    };
    let new_fs =
        if h.storage.or(new_storage) == Some(UserStorage::Luks) && h.file_system_type.is_none() {
            getenv("SYSTEMD_HOME_DEFAULT_FILE_SYSTEM_TYPE")
        } else {
            None
        };
    if new_storage.is_some() || new_fs.is_some() {
        let binding = UserBinding {
            storage: new_storage,
            file_system_type: new_fs.as_deref(),
            ..Default::default()
        };
        user_record_add_binding(h, &binding)
            .map_err(|e| log_error_errno!(e, "Failed to change storage type to LUKS"))?;
    }

    let test = user_record_test_image_path_and_warn(h)?;
    if !matches!(
        test,
        UserTest::Absent | UserTest::Undefined | UserTest::Maybe
    ) {
        return Err(log_error_synthetic!(
            Errno::EEXIST,
            "Image path {} already exists, refusing.",
            h.image_path().unwrap_or("(null)")
        ));
    }

    home_apply_new_blob_dir(h, blobs)?;

    let new_home = match h.storage() {
        UserStorage::Luks => home_create_luks(h, &mut setup, &cache, &effective_passwords)?,
        UserStorage::Directory | UserStorage::Subvolume => {
            home_create_directory_or_subvolume(h, &mut setup)?
        }
        UserStorage::Fscrypt => home_create_fscrypt(h, &mut setup, &effective_passwords)?,
        UserStorage::Cifs => home_create_cifs(h, &mut setup)?,
        UserStorage::Classic => return Err(refuse_storage(h, "Creating")),
    };
    Ok((!h.equal(&new_home)).then_some(new_home))
}

/// Returns whether there was something to delete.
fn remove_luks_image(ip: &str) -> Result<bool> {
    let st = match nix::sys::stat::stat(ip) {
        Err(Errno::ENOENT) => return Ok(false),
        r => r.map_err(|e| log_error_errno!(e, "Failed to stat() {ip}"))?,
    };
    match st.st_mode & libc::S_IFMT {
        libc::S_IFREG => {}
        libc::S_IFBLK => {
            log_info!("Not removing file system on block device {ip}.");
            return Ok(false);
        }
        _ => {
            return Err(log_error_synthetic!(
                Errno::ENOTBLK,
                "Image file {ip} is neither block device, nor regular, refusing removal."
            ));
        }
    }
    match unlink(ip) {
        Err(Errno::ENOENT) => return Ok(false),
        r => r.map_err(|e| log_error_errno!(e, "Failed to remove {ip}"))?,
    }
    match path_extract_directory(ip) {
        Err(e) => {
            log_debug_errno!(e, "Failed to determine parent directory of '{ip}'");
        }
        Ok(parent) => {
            if let Err(e) = fsync_path_at(AT_FDCWD, &parent) {
                log_debug_errno!(
                    e,
                    "Failed to synchronize disk after deleting '{ip}', ignoring"
                );
            }
        }
    }
    Ok(true)
}

fn home_remove(h: &UserRecord) -> Result {
    user_name(h, "User record lacks user name, refusing.")?;
    check_storage(h, "Removing")?;

    let mut hd = Some(h.home_directory());
    if user_record_test_home_directory_and_warn(h)? == UserTest::Mounted {
        return Err(log_error_synthetic!(
            Errno::EBUSY,
            "Directory {} is still mounted, refusing.",
            h.home_directory()
        ));
    }
    user_record_test_image_path_and_warn(h)?;

    let ip = h.image_path();
    let mut deleted = false;
    match h.storage() {
        UserStorage::Luks => deleted = remove_luks_image(ip.ok_or(Errno::EINVAL)?)?,
        UserStorage::Cifs => log_info!("Not removing home directory on remote server."),
        _ => {
            let ip = ip.ok_or(Errno::EINVAL)?;
            let flags = RemoveFlags::ROOT
                | RemoveFlags::PHYSICAL
                | RemoveFlags::SUBVOLUME
                | RemoveFlags::SYNCFS;
            match rm_rf(ip, flags) {
                Ok(()) => deleted = true,
                Err(Errno::ENOENT) => {}
                Err(e) => return Err(log_warning_errno!(e, "Failed to remove {ip}")),
            }
            // They can be the same directory.
            hd = hd.filter(|hd| !path_equal(ip, hd));
        }
    }

    if let Some(hd) = hd {
        match unlinkat(AT_FDCWD, hd, UnlinkatFlags::RemoveDir) {
            Ok(()) => deleted = true,
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to remove {hd}, ignoring")),
        }
    }
    if !deleted {
        return Err(log_full_synthetic!(
            sd_basic::log::LOG_NOTICE,
            Errno::EALREADY,
            "Nothing to remove."
        ));
    }
    if h.drop_caches() {
        drop_caches_now();
    }
    log_info!("Everything completed.");
    Ok(())
}

fn home_basic_validate_update(h: &UserRecord) -> Result {
    user_name(h, "User record lacks user name, refusing.")?;
    if !uid_is_valid(h.uid) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "User record lacks UID, refusing."
        ));
    }
    check_storage(h, "Processing")
}

/// Returns [`HomeSetupFlags::ALREADY_ACTIVATED`] if the home is active.
fn home_validate_update(h: &UserRecord, setup: &mut HomeSetup) -> Result<HomeSetupFlags> {
    home_basic_validate_update(h)?;
    let has_mount = user_record_test_home_directory_and_warn(h)? == UserTest::Mounted;
    if user_record_test_image_path_and_warn(h)? == UserTest::Absent {
        return Err(log_error_synthetic!(
            Errno::ENETUNREACH,
            "Image path {} does not exist",
            h.image_path().unwrap_or("(null)")
        ));
    }
    if h.storage() == UserStorage::Luks && home_get_state_luks(h, setup)? != has_mount {
        return Err(log_error_synthetic!(
            Errno::EBUSY,
            "Home mount incompletely set up."
        ));
    }
    Ok(if has_mount {
        HomeSetupFlags::ALREADY_ACTIVATED
    } else {
        HomeSetupFlags::empty()
    })
}

#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
fn home_update(h: &UserRecord, blobs: Option<&BlobFds>) -> Result<UserRecord> {
    let mut cache = PasswordCache::default();
    let mut setup = HomeSetup::default();
    let mut flags = HomeSetupFlags::LUKS_DONT_FALLOCATE;

    let offline = getenv_bool("SYSTEMD_HOMEWORK_UPDATE_OFFLINE") == Ok(true);
    if offline {
        // Nothing goes into the home directory, and the authentication in the new record is checked when the user logs
        // in the next time. So there is nothing to authenticate for.
        home_basic_validate_update(h)?;
    } else {
        password_cache_load_keyring(h, &mut cache);
        let authenticated = user_record_authenticate(h, h, &mut cache, true)?;
        assert!(authenticated, "strict verification insists on a password");
        flags |= home_validate_update(h, &mut setup)?;
    }
    home_apply_new_blob_dir(h, blobs)?;
    if offline {
        log_info!("Offline update requested. Not touching embedded records.");
        return h.clone_with(L::LOAD_MASK_SECRET | L::PERMISSIVE);
    }

    let header_home = home_setup(h, flags, &mut setup, &mut cache, true)?;
    let mode = UserReconcileMode::RequireNewer;
    let loaded =
        home_load_embedded_identity(h, setup.root_fd(), header_home.as_ref(), mode, &mut cache)?;
    let mut new_home = loaded.new_home;

    home_maybe_shift_uid(h, flags, &mut setup)?;
    home_store_header_identity_luks(&new_home, &setup, header_home.as_ref())?;
    home_store_embedded_identity(&new_home, setup.root_fd(), Some(&loaded.embedded_home))?;
    home_reconcile_blob_dirs(&new_home, setup.root_fd(), UserReconcile::HostWon)?;
    home_extend_embedded_identity(&mut new_home, h, &setup)?;
    home_sync_and_statfs(setup.root_fd())?;
    home_setup_done(&mut setup)?;

    log_info!("Everything completed.");
    Ok(new_home)
}

#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
fn home_resize(h: &UserRecord) -> Result<Option<UserRecord>> {
    let mut cache = PasswordCache::default();
    let mut setup = HomeSetup::default();

    if h.disk_size == u64::MAX {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "No target size specified, refusing."
        ));
    }
    password_cache_load_keyring(h, &mut cache);
    let authenticated = user_record_authenticate(h, h, &mut cache, true)?;
    assert!(authenticated, "strict verification insists on a password");

    let flags = home_validate_update(h, &mut setup)?;
    match h.storage() {
        UserStorage::Luks => home_resize_luks(h, flags, &mut setup, &mut cache),
        UserStorage::Cifs | UserStorage::Classic => Err(log_error_synthetic!(
            Errno::ENOTTY,
            "Resizing home directories of type '{}' currently not supported.",
            h.storage()
        )),
        _ => home_resize_directory(h, flags, &mut setup, &mut cache).map(Some),
    }
}

fn home_passwd(h: &UserRecord) -> Result<UserRecord> {
    let mut cache = PasswordCache::default();
    let mut setup = HomeSetup::default();

    if matches!(h.storage(), UserStorage::Cifs | UserStorage::Classic) {
        return Err(log_error_synthetic!(
            Errno::ENOTTY,
            "Changing password of home directories of type '{}' currently not supported.",
            h.storage()
        ));
    }
    let effective_passwords = user_record_compile_effective_passwords(h, &mut cache)?;
    let flags = home_validate_update(h, &mut setup)?;

    let header_home = home_setup(
        h,
        flags | HomeSetupFlags::LUKS_DONT_FALLOCATE,
        &mut setup,
        &mut cache,
        true,
    )?;
    let mode = UserReconcileMode::RequireNewerOrEqual;
    let loaded =
        home_load_embedded_identity(h, setup.root_fd(), header_home.as_ref(), mode, &mut cache)?;
    let mut new_home = loaded.new_home;

    home_maybe_shift_uid(h, flags, &mut setup)?;
    match h.storage() {
        UserStorage::Luks => home_passwd_luks(h, &setup, &cache, &effective_passwords)?,
        UserStorage::Fscrypt => home_passwd_fscrypt(h, &setup, &cache, &effective_passwords)?,
        _ => {}
    }
    home_store_header_identity_luks(&new_home, &setup, header_home.as_ref())?;
    home_store_embedded_identity(&new_home, setup.root_fd(), Some(&loaded.embedded_home))?;
    home_reconcile_blob_dirs(&new_home, setup.root_fd(), loaded.reconciled)?;
    home_extend_embedded_identity(&mut new_home, h, &setup)?;
    home_sync_and_statfs(setup.root_fd())?;
    home_setup_done(&mut setup)?;

    log_info!("Everything completed.");
    Ok(new_home)
}

fn home_inspect(h: &UserRecord) -> Result<UserRecord> {
    let mut cache = PasswordCache::default();
    let mut setup = HomeSetup::default();

    user_record_authenticate(h, h, &mut cache, false)?;
    let flags = home_validate_update(h, &mut setup)? | HomeSetupFlags::LUKS_DONT_FALLOCATE;
    let header_home = home_setup(h, flags, &mut setup, &mut cache, true)?;
    let mode = UserReconcileMode::Any;
    let loaded =
        home_load_embedded_identity(h, setup.root_fd(), header_home.as_ref(), mode, &mut cache)?;
    let mut new_home = loaded.new_home;
    home_extend_embedded_identity(&mut new_home, h, &setup)?;
    home_setup_done(&mut setup)?;

    log_info!("Everything completed.");
    Ok(new_home)
}

/// `None` if the session is not to be frozen.
fn user_session_freezer_new(uid: uid_t) -> Result<Option<UnitFreezer>> {
    match getenv_bool("SYSTEMD_HOME_LOCK_FREEZE_SESSION") {
        Ok(false) => return Ok(None),
        Ok(true) | Err(Errno::ENXIO) => {}
        Err(e) => {
            log_warning_errno!(
                e,
                "Cannot parse value of $SYSTEMD_HOME_LOCK_FREEZE_SESSION, ignoring"
            );
        }
    }
    unit_freezer_new(&format!("user-{uid}.slice")).map(Some)
}

fn home_lock(h: &UserRecord) -> Result {
    let mut setup = HomeSetup::default();

    let user_name = user_name(h, "User record incomplete, refusing.")?;
    if h.storage() != UserStorage::Luks {
        return Err(log_error_synthetic!(
            Errno::ENOTTY,
            "Locking home directories of type '{}' currently not supported.",
            h.storage()
        ));
    }
    if user_record_test_home_directory_and_warn(h)? != UserTest::Mounted {
        return Err(log_error_synthetic!(
            Errno::ENOEXEC,
            "Home directory of {user_name} is not mounted, can't lock."
        ));
    }

    let freezer = user_session_freezer_new(h.uid)?;
    match &freezer {
        Some(f) => {
            unit_freezer_freeze(f)?;
        }
        None => log_notice!(
            "Session remains unfrozen on explicit request ($SYSTEMD_HOME_LOCK_FREEZE_SESSION=0).\nThis is not recommended, and might result in unexpected behavior including data loss!"
        ),
    }
    home_lock_luks(h, &mut setup).inspect_err(|_| {
        if let Some(f) = &freezer {
            let _ = unit_freezer_thaw(f);
        }
    })?;
    keyring_flush(h);

    log_info!("Everything completed.");
    Ok(())
}

fn home_unlock(h: &UserRecord) -> Result {
    let mut cache = PasswordCache::default();
    let mut setup = HomeSetup::default();

    user_name(h, "User record incomplete, refusing.")?;
    if h.storage() != UserStorage::Luks {
        return Err(log_error_synthetic!(
            Errno::ENOTTY,
            "Unlocking home directories of type '{}' currently not supported.",
            h.storage()
        ));
    }
    // Whether the home is mounted is not checked: any access to it blocks as long as the device is suspended.
    user_record_authenticate(h, h, &mut cache, false)?;
    home_unlock_luks(h, &mut setup, &cache)?;

    let freezer = user_session_freezer_new(h.uid)?;
    if let Some(f) = &freezer {
        unit_freezer_thaw(f)?;
    }
    log_info!("Everything completed.");
    Ok(())
}

/// Takes the descriptors of the blobs that homed passed, and the field that says which is which out of the record.
fn take_blobs(v: &mut Value) -> Result<Option<BlobFds>> {
    let Some(fdmap) = v.get(HOMEWORK_BLOB_FDMAP_FIELD) else {
        return Ok(None);
    };
    let mut blobs = BlobFds::new();
    for (filename, n) in fdmap.as_object().into_iter().flatten() {
        let fd = json::integer(n)
            .and_then(|n| i32::try_from(n).ok())
            .filter(|n| *n >= 0)
            .and_then(|n| n.checked_add(SD_LISTEN_FDS_START))
            .ok_or(Errno::EINVAL)?;
        // SAFETY: the descriptor was passed to us for this, and nobody else owns it.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if log_enabled(LOG_DEBUG) {
            log_debug!(
                "Got blob from daemon: {filename} ({}) → {}",
                fd.as_raw_fd(),
                fd_get_path(fd.as_fd()).unwrap_or_else(strerror)
            );
        }
        fd_cloexec(fd.as_fd(), true)
            .map_err(|e| log_error_errno!(e, "Failed to enable O_CLOEXEC on blob {filename}"))?;
        blobs.insert(filename.clone(), fd);
    }
    json::filter(v, &[HOMEWORK_BLOB_FDMAP_FIELD])
        .map_err(|e| log_error_errno!(e, "Failed to strip internal fdmap from JSON"))?;
    Ok(Some(blobs))
}

/// Waits until a multiple of the delay has passed since `start`, so that nobody learns how long it really took.
fn bad_password_delay(start: Usec) {
    let n = now(libc::CLOCK_MONOTONIC);
    let d = usec_sub_unsigned(n, start);
    let end = start + d.div_ceil(BAD_PASSWORD_DELAY_USEC).max(1) * BAD_PASSWORD_DELAY_USEC;
    if n < end {
        let _ = usleep_safe(end - n);
    }
}

/// systemd-homed knows these errors and turns them into errors of its own:
///
/// | | |
/// |-|-|
/// | EMSGSIZE | file systems of this type cannot be shrunk |
/// | ETXTBSY | file systems of this type can only be shrunk offline |
/// | ERANGE | the file system is too small |
/// | ENOLINK | the system does not support this kind of storage |
/// | EPROTONOSUPPORT | the system does not support this file system |
/// | ENOTTY | this storage does not support the operation |
/// | ESOCKTNOSUPPORT | this file system does not support the operation |
/// | ENOKEY | the password is wrong, not sufficient or missing |
/// | EREMOTEIO | the same for the recovery key, if there are no passwords |
/// | EBADSLT | the same, but there is a security token that might help if it was plugged in |
/// | ENOANO | the token is there, but needs a PIN |
/// | ERFKILL | a PKCS#11 token needs an authentication on the device, which was not permitted |
/// | EMEDIUMTYPE, ENOCSI | a FIDO2 token needs presence or verification of the user, which was not permitted |
/// | ENOSTR | the user did not react to the FIDO2 token in time |
/// | EOWNERDEAD | the PIN is locked |
/// | ENOLCK | the PIN is wrong |
/// | ETOOMANYREFS, EUCLEAN | the PIN is wrong, and there are few tries left, or only one |
/// | EBUSY | the home is active |
/// | ENOEXEC | the home is not active |
/// | ENOSPC | not enough space on disk |
/// | EKEYREVOKED | the record has nothing to authenticate with |
/// | EADDRINUSE | the image is used elsewhere |
/// | ENETUNREACH | the image is not there at the moment |
pub fn run(args: &[OsString]) -> Result<i32> {
    let start = now(libc::CLOCK_MONOTONIC);
    log_setup();
    umask(Mode::S_IWGRP | Mode::S_IWOTH);

    let args: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let (verb, json_path) = match &args[..] {
        [_, verb] => (verb.as_str(), None),
        [_, verb, path] => (verb.as_str(), Some(path)),
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "This program takes one or two arguments."
            ));
        }
    };

    let flags = ParseFlags::MUST_BE_OBJECT;
    let r = match json_path {
        Some(path) => {
            let mut f =
                File::open(path).map_err(|e| log_error_errno!(e, "Failed to open {path}"))?;
            json::parse_file(&mut f, Some(path), flags)
        }
        None => json::parse_file(&mut std::io::stdin().lock(), Some("<stdin>"), flags),
    };
    let mut v = r.map_err(|e| {
        let path = json_path.map_or("<stdin>", String::as_str);
        log_error_errno!(
            e.errno,
            "[{path}:{}:{}] Failed to parse JSON data",
            e.line,
            e.column
        )
    })?;

    let blobs = take_blobs(&mut v)?;
    let blobs = blobs.as_ref();
    let home = UserRecord::load(&v, L::LOAD_FULL | L::LOG | L::PERMISSIVE);
    erase_json(&mut v);
    let mut home = SecretRecord::from(home?);

    let r = match verb {
        "activate" => home_activate(&home),
        "deactivate" => home_deactivate(&home, false).map(|()| None),
        "deactivate-force" => home_deactivate(&home, true).map(|()| None),
        "create" => home_create(&mut home, blobs),
        "remove" => home_remove(&home).map(|()| None),
        "update" => home_update(&home, blobs).map(Some),
        "resize" => home_resize(&home),
        "passwd" => home_passwd(&home).map(Some),
        "inspect" => home_inspect(&home).map(Some),
        "lock" => home_lock(&home).map(|()| None),
        "unlock" => home_unlock(&home).map(|()| None),
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Unknown verb '{verb}'."
            ));
        }
    };
    if matches!(r, Err(Errno::ENOKEY | Errno::EREMOTEIO)) && !home.password.is_empty() {
        bad_password_delay(start);
    }

    // Our caller only uses the record if everything worked, so it does not have to keep a copy.
    if let Some(new_home) = r? {
        json::dump_stdout(Some(&new_home.json), FormatFlags::NEWLINE)?;
    }
    Ok(0)
}

#[cfg(test)]
#[path = "tests/homework.rs"]
mod tests;
