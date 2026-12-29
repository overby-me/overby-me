//! `src/home/homework-luks.c`: an image file or a block device with a GPT, LUKS2 in the partition, and a file system in
//! that.

use std::cmp::Ordering;
use std::ffi::{CStr, CString};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::mount::MsFlags;
use nix::sys::stat::{FileStat, Mode, fstat, stat};
use nix::sys::statfs::FsType;
use nix::unistd::{AccessFlags, access, fsync, ftruncate, syncfs};
use sd_basic::blockdev_util::block_get_whole_disk;
use sd_basic::btrfs_util::btrfs_subvol_make_fallback;
use sd_basic::chattr_util::{ChattrApplyFlags, FS_NOCOMP_FL, FS_NOCOW_FL, chattr_full};
use sd_basic::devnum_util::format_devnum;
use sd_basic::env_util::getenv_bool;
use sd_basic::errno::{
    errno_is_device_absent, errno_is_disk_space, errno_is_ioctl_not_supported,
    errno_is_not_supported, errno_is_transient, errno_is_xattr_absent, errno_of,
};
use sd_basic::fd_util::{AT_FDCWD, fd_reopen};
use sd_basic::fileio::read_one_line_file;
use sd_basic::filesystems::{
    BTRFS_SUPER_MAGIC, EXT4_SUPER_MAGIC, XFS_SUPER_MAGIC, fs_type_to_string,
};
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::access_nofollow;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::hexdecoct::{base64mem, unbase64mem};
use sd_basic::id128::{Id128, sd_id128_from_string, sd_id128_randomize};
use sd_basic::inotify_util::{inotify_add_watch, inotify_init1};
use sd_basic::io_util::{fd_wait_for_event, flush_fd};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE, LOG_WARNING, log_open};
use sd_basic::memory_util::Erased;
use sd_basic::mkdir::mkdir_parents;
use sd_basic::parse_util::safe_atou64;
use sd_basic::path_util::{
    fsck_exists_for_fstype, path_extract_directory, path_join, path_startswith,
};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, execvp_safe, pidref_safe_fork,
    pidref_wait_for_terminate_and_check,
};
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::sd_daemon::sd_pid_notify_with_fds;
use sd_basic::stat_util::{
    fd_verify_block, fd_verify_regular, stat_verify_block, stat_verify_regular,
    stat_verify_regular_or_block, xstatfsat,
};
use sd_basic::sync_util::{fsync_directory_of_file, fsync_full, syncfs_path};
use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC, USEC_PER_SEC, Usec, now, usec_add};
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::user_util::UID_NOBODY;
use sd_basic::xattr_util::{xremovexattr, xsetxattr_full};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field,
    log_full_errno, log_full_errno_field, log_info, log_warning, log_warning_errno,
};
use sd_blkid::{PartitionFlags, Probe, SuperblockFlags};
use sd_device::{Device, DeviceAction, DeviceMonitor, device_open_from_devnum};
use sd_dissect::blockdev_util::blockdev_get_device_size;
use sd_dissect::dissect_image::probe_sector_size;
use sd_dissect::fdisk_util::{FDISK_DISKLABEL_GPT, FdiskContext, FdiskPartition, dlopen_fdisk};
use sd_dissect::loop_util::{
    loop_device_get_range, loop_device_make, loop_device_open_from_path, loop_device_refresh_size,
    loop_device_relinquish,
};
use sd_dissect::reread_partition_table::{RereadPartitionTableFlags, reread_partition_table_fd};
use sd_dissect::resize_fs::{
    BTRFS_MINIMAL_SIZE, EXT4_MINIMAL_SIZE, XFS_MINIMAL_SIZE, fs_can_online_shrink_and_grow,
    minimal_size_by_fs_magic, minimal_size_by_fs_name, resize_fs,
};
use sd_home_shared::{
    USER_DISK_SIZE_DEFAULT_PERCENT, USER_DISK_SIZE_MAX, USER_DISK_SIZE_MIN, UserBinding,
    UserReconcileMode, supported_fstype, user_record_add_binding,
};
use sd_shared::crypto_util::{
    dlopen_libcrypto, openssl_cipher_lengths, openssl_decrypt, openssl_encrypt,
};
use sd_shared::cryptsetup_util::{
    CRYPT_ACTIVATE_ALLOW_DISCARDS, CRYPT_ACTIVATE_KEYRING_KEY, CRYPT_ANY_SLOT, CRYPT_ANY_TOKEN,
    CRYPT_DEACTIVATE_DEFERRED, CRYPT_LUKS2, CRYPT_PBKDF_NO_BENCHMARK, CRYPT_SLOT_ACTIVE,
    CRYPT_SLOT_ACTIVE_LAST, CRYPT_SLOT_INACTIVE, CRYPT_SLOT_UNBOUND, CRYPT_TOKEN_EXTERNAL,
    CRYPT_TOKEN_EXTERNAL_UNKNOWN, CRYPT_TOKEN_INACTIVE, CRYPT_TOKEN_INTERNAL,
    CRYPT_TOKEN_INTERNAL_UNKNOWN, CryptDevice, Luks2Format, PbkdfType, crypt_deactivate_by_name,
    dlopen_cryptsetup,
};
use sd_shared::log_error_synthetic;
use sd_shared::mkfs_util::{
    MakeFileSystemFlags, make_filesystem, mkfs_exists, mkfs_options_from_env,
};
use sd_userdb::user_record::AutoResizeMode;
use sd_userdb::{UserRecord, UserRecordLoadFlags as L, UserStorage};
use sd_varlink::json::{self, Builder, FormatFlags, ParseFlags, Value};

use crate::homework::{
    HOME_RUNTIME_WORK_DIR, HomeSetup, HomeSetupFlags, KeySerial, exit_child,
    home_extend_embedded_identity, home_load_embedded_identity, home_maybe_shift_uid,
    home_populate, home_refresh, home_setup_done, home_setup_undo_dm, home_setup_undo_mount,
    home_store_embedded_identity, home_sync_and_statfs, user_record_authenticate,
};
use crate::homework_blob::home_reconcile_blob_dirs;
use crate::homework_directory::mount_flags;
use crate::homework_mount::{
    home_mount_node, home_move_mount, home_shift_uid, home_unshare_and_mount,
};
use crate::homework_password_cache::{PasswordCache, password_cache_contains};
use crate::keyring_util::{KEY_SPEC_SESSION_KEYRING, add_key};

const U64_MB: u64 = 1024 * 1024;

const SD_GPT_USER_HOME: Id128 = Id128::make("773f91ef66d449b5bd83d683bf40ad16");

/// How much larger the image is than the file system in it, because of GPT and LUKS2, as measured with cryptsetup 2.4.1.
const GPT_LUKS2_OVERHEAD: u64 = 18_874_368;

/// What always stays free, so that the user can log in and change the record.
const HOME_MIN_FREE: u64 = 16 * U64_MB;

const FSCK_ERROR_CORRECTED: i32 = 1 << 0;
const FSCK_SYSTEM_SHOULD_REBOOT: i32 = 1 << 1;
const FSCK_ERRORS_LEFT_UNCORRECTED: i32 = 1 << 2;
const FSCK_OPERATIONAL_ERROR: i32 = 1 << 3;

/// `struct fstrim_range`
#[repr(C)]
struct FstrimRange {
    start: u64,
    len: u64,
    minlen: u64,
}

/// `_IOWR('X', 121, struct fstrim_range)`
const FITRIM: libc::Ioctl = 0xc018_5879_u32 as libc::Ioctl;
/// `_IO(0x12, 119)`, with a range of two numbers
const BLKDISCARD: libc::Ioctl = 0x1277;

/// Partitions are aligned to 1 MiB, as most tools have it. In the worst case that wastes 1 MiB.
fn disk_size_round_down(x: u64) -> u64 {
    x & !(U64_MB - 1)
}

/// `u64::MAX` if it gets too large.
fn disk_size_round_up(x: u64) -> u64 {
    x.checked_add(U64_MB - 1)
        .map_or(u64::MAX, disk_size_round_down)
}

fn is_regular(st: &FileStat) -> bool {
    stat_verify_regular(st).is_ok()
}

fn is_block(st: &FileStat) -> bool {
    stat_verify_block(st).is_ok()
}

fn flock(fd: BorrowedFd<'_>, operation: i32) -> Result {
    // SAFETY: takes no pointers.
    Errno::result(unsafe { libc::flock(fd.as_raw_fd(), operation) }).map(drop)
}

/// The name and the realm, which is what the partition, the volume and the directory in it are called.
fn label(h: &UserRecord) -> &str {
    h.user_name_and_realm().unwrap_or_default()
}

/// An extended attribute marks images of homes that are active, or were not unmounted properly. Returns whether it was
/// changed.
pub fn run_mark_dirty(fd: BorrowedFd<'_>, b: bool) -> Result<bool> {
    const NAME: &str = "user.home-dirty";
    fd_verify_regular(fd)?;

    let changed = if b {
        match xsetxattr_full(fd, "", libc::AT_EMPTY_PATH, NAME, b"1", libc::XATTR_CREATE) {
            Err(Errno::EEXIST) => false,
            r => {
                r.map_err(|e| log_debug_errno!(e, "Could not mark home directory as dirty"))?;
                true
            }
        }
    } else {
        fsync_full(fd).map_err(|e| {
            log_debug_errno!(e, "Failed to synchronize image before marking it clean")
        })?;
        match xremovexattr(fd, "", libc::AT_EMPTY_PATH, NAME) {
            Err(e) if errno_is_xattr_absent(e) => false,
            r => {
                r.map_err(|e| log_debug_errno!(e, "Could not mark home directory as clean"))?;
                true
            }
        }
    };
    fsync_full(fd).map_err(|e| log_debug_errno!(e, "Failed to synchronize dirty flag to disk"))?;
    Ok(changed)
}

fn run_mark_dirty_by_path(path: &str, b: bool) -> Result<bool> {
    let fd = open(
        path,
        OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
        Mode::empty(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open {path} to mark dirty or clean"))?;
    run_mark_dirty(fd.as_fd(), b)
}

/// `ENOPKG` if there is no file system with a UUID, or more than one.
fn probe_file_system_by_path(path: &str) -> Result<(String, Id128)> {
    let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NONBLOCK;
    let fd = open(path, oflags, Mode::empty())?;
    let mut b = Probe::new(fd.as_fd(), 0, 0)?;
    b.set_superblock_flags(SuperblockFlags::TYPE | SuperblockFlags::UUID);
    found_or_enopkg(b.do_safeprobe())?;
    let fstype = b.lookup_text("TYPE").ok_or(Errno::ENOPKG)?;
    let id = b
        .lookup_id128("UUID")
        .map_err(|e| if e == Errno::ENXIO { Errno::ENOPKG } else { e })?;
    Ok((fstype, id))
}

/// Nothing and more than one thing are the same here.
fn found_or_enopkg(result: Result<bool>) -> Result {
    match result {
        Ok(true) => Ok(()),
        Ok(false) | Err(Errno::EUCLEAN) => Err(Errno::ENOPKG),
        Err(e) => Err(e),
    }
}

fn block_get_size_by_fd(fd: BorrowedFd<'_>) -> Result<u64> {
    fd_verify_block(fd)?;
    blockdev_get_device_size(fd)
}

fn block_get_size_by_path(path: &str) -> Result<u64> {
    let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NONBLOCK;
    block_get_size_by_fd(open(path, oflags, Mode::empty())?.as_fd())
}

const FSCK_FORK_FLAGS: ForkFlags = ForkFlags::RESET_SIGNALS
    .union(ForkFlags::RLIMIT_NOFILE_SAFE)
    .union(ForkFlags::DEATHSIG_SIGTERM)
    .union(ForkFlags::LOG)
    .union(ForkFlags::STDOUT_TO_STDERR)
    .union(ForkFlags::CLOSE_ALL_FDS);

/// For the child: does not return.
fn exec_program(argv: &[&str], failure: i32) -> ! {
    let l: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
    let e = execvp_safe(argv[0], &l);
    let _ = log_open();
    log_error_errno!(e, "Failed to execute {}", argv[0]);
    exit_child(failure)
}

fn run_checker(process_name: &str, argv: &[&str], failure: i32) -> Result {
    let name = argv[0];
    let pidref = match pidref_safe_fork(process_name, FSCK_FORK_FLAGS)? {
        ForkResult::Child(_) => exec_program(argv, failure),
        ForkResult::Parent(pidref) => pidref,
    };
    let exit_status =
        pidref_wait_for_terminate_and_check(Some(name), &pidref, WaitFlags::LOG_ABNORMAL)?;
    if exit_status & !FSCK_ERROR_CORRECTED != 0 {
        log_warning!("{name} failed with exit status {exit_status}.");
        if exit_status & (FSCK_SYSTEM_SHOULD_REBOOT | FSCK_ERRORS_LEFT_UNCORRECTED) != 0 {
            return Err(log_error_synthetic!(
                Errno::EIO,
                "File system is corrupted, refusing."
            ));
        }
        log_warning!("Ignoring fsck error.");
    }
    Ok(())
}

fn run_fsck(node: &str, fstype: &str) -> Result {
    let exists = fsck_exists_for_fstype(fstype).map_err(|e| {
        log_error_errno!(e, "Failed to check if fsck for file system {fstype} exists")
    })?;
    if !exists {
        log_warning!("No fsck for file system {fstype} installed, ignoring.");
        return Ok(());
    }
    run_checker("(fsck)", &["fsck", "-aTl", node], FSCK_OPERATIONAL_ERROR)?;
    log_info!("File system check completed.");
    Ok(())
}

/// Puts the volume key into the session keyring. That is a private one of systemd-homed (KeyringMode=private is the
/// default), so that the key is still there when we are started again.
fn upload_to_keyring(h: &UserRecord, vk: &[u8]) -> Result<KeySerial> {
    let name = format!(
        "homework-user-{}",
        h.user_name.as_deref().unwrap_or_default()
    );
    add_key("user", &name, vk, KEY_SPEC_SESSION_KEYRING).map(KeySerial::new)
}

/// Gets the volume key with one of the passwords we have, or directly from the cache. `ENOKEY` if none is right.
fn luks_get_volume_key(h: &UserRecord, cd: &CryptDevice, cache: &PasswordCache) -> Result<Erased> {
    if let Some(volume_key) = &cache.volume_key {
        let size = cd.volume_key_size()?;
        if volume_key.len() > size {
            return Err(log_error_synthetic!(
                Errno::ENOBUFS,
                "LUKS volume key from kernel keyring too big for buffer (need {} bytes, have {size}).",
                volume_key.len()
            ));
        }
        return Ok(Erased::from(volume_key.to_vec()));
    }
    for list in [
        &*cache.pkcs11_passwords,
        &*cache.fido2_passwords,
        &h.password[..],
    ] {
        for (i, pp) in list.iter().enumerate() {
            match cd.volume_key_get(CRYPT_ANY_SLOT, pp.as_bytes()) {
                Ok((_, vk)) => return Ok(vk),
                Err(e) => {
                    log_debug_errno!(e, "Password {i} didn't work for unlocking LUKS superblock");
                }
            }
        }
    }
    Err(Errno::ENOKEY)
}

/// Also puts the key into the keyring, unless it came from there.
fn luks_get_volume_key_and_upload(
    h: &UserRecord,
    cd: &CryptDevice,
    cache: &PasswordCache,
) -> Result<(Erased, KeySerial)> {
    let vk = luks_get_volume_key(h, cd, cache)?;
    if cache.volume_key.is_some() {
        return Ok((vk, KeySerial::default()));
    }
    let serial = upload_to_keyring(h, &vk).unwrap_or_else(|e| {
        log_warning_errno!(
            e,
            "Failed to upload LUKS volume key to kernel keyring, ignoring"
        );
        KeySerial::default()
    });
    Ok((vk, serial))
}

fn log_unlock_failure(e: Errno) -> Errno {
    if e == Errno::ENOKEY {
        log_full_errno_field!(LOG_ERR, e, "No valid password for LUKS superblock.")
    } else {
        log_error_errno!(e, "Failed to unlock LUKS superblock")
    }
}

fn volume_key_size(cd: &CryptDevice) -> Result<usize> {
    cd.volume_key_size().map_err(|_e| {
        log_error_synthetic!(Errno::EINVAL, "Failed to determine LUKS volume key size.")
    })
}

fn luks_uuid(cd: &CryptDevice) -> Result<Id128> {
    let Some(s) = cd.uuid() else {
        return Err(log_error_synthetic!(
            Errno::EMEDIUMTYPE,
            "LUKS superblock has no UUID."
        ));
    };
    sd_id128_from_string(&s)
        .map_err(|_e| log_error_synthetic!(Errno::EMEDIUMTYPE, "LUKS superblock has invalid UUID."))
}

struct LuksSetup {
    cd: CryptDevice,
    uuid: Id128,
    volume_key: Erased,
    key_serial: KeySerial,
}

/// Activates the volume on `node`, after checking that it is what the record says.
fn luks_setup(
    h: &UserRecord,
    node: &str,
    dm_name: &str,
    cache: &PasswordCache,
    discard: bool,
) -> Result<LuksSetup> {
    let cd = CryptDevice::init(node)
        .map_err(|e| log_error_errno!(e, "Failed to allocate libcryptsetup context"))?;
    cd.load(CRYPT_LUKS2)
        .map_err(|e| log_error_errno!(e, "Failed to load LUKS superblock"))?;
    let vks = volume_key_size(&cd)?;

    let wrong = |message: &str| log_error_synthetic!(Errno::EMEDIUMTYPE, "{message}");
    let uuid = luks_uuid(&cd)?;
    if !h.luks_uuid.is_null() && h.luks_uuid != uuid {
        return Err(wrong("LUKS superblock has wrong UUID."));
    }
    if h.luks_cipher.is_some() && h.luks_cipher.as_deref() != cd.cipher().as_deref() {
        return Err(wrong("LUKS superblock declares wrong cipher."));
    }
    if h.luks_cipher_mode.is_some() && h.luks_cipher_mode.as_deref() != cd.cipher_mode().as_deref()
    {
        return Err(wrong("LUKS superblock declares wrong cipher mode."));
    }
    if h.luks_volume_key_size != u64::MAX && h.luks_volume_key_size != vks as u64 {
        return Err(wrong("LUKS superblock declares wrong volume key size."));
    }

    let (volume_key, key_serial) =
        luks_get_volume_key_and_upload(h, &cd, cache).map_err(log_unlock_failure)?;
    let flags = if discard {
        CRYPT_ACTIVATE_ALLOW_DISCARDS
    } else {
        0
    };
    cd.activate_by_volume_key(Some(dm_name), &volume_key, flags)
        .map_err(|e| log_error_errno!(e, "Failed to unlock LUKS superblock"))?;
    log_info!("Setting up LUKS device /dev/mapper/{dm_name} completed.");
    Ok(LuksSetup {
        cd,
        uuid,
        volume_key,
        key_serial,
    })
}

fn make_dm_names(h: &UserRecord, setup: &mut HomeSetup) {
    let name = format!("home-{}", h.user_name.as_deref().unwrap_or_default());
    let dm_name = setup.dm_name.get_or_insert(name);
    setup
        .dm_node
        .get_or_insert_with(|| path_join(&["/dev/mapper/", dm_name]));
}

fn errno_is_detached(e: Errno) -> bool {
    errno_is_device_absent(e) || e == Errno::EINVAL
}

/// Opens the volume that is active. With `graceful` false is returned if there is none.
#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
fn acquire_open_luks_device(h: &UserRecord, setup: &mut HomeSetup, graceful: bool) -> Result<bool> {
    assert!(
        setup.crypt_device.is_none(),
        "the LUKS device is open already"
    );
    dlopen_cryptsetup(LOG_DEBUG)?;
    make_dm_names(h, setup);
    match CryptDevice::init_by_name(setup.dm_name()) {
        Ok(cd) => {
            setup.crypt_device = Some(cd);
            Ok(true)
        }
        Err(e) if graceful && errno_is_detached(e) => Ok(false),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to initialize cryptsetup context for {}",
            setup.dm_name()
        )),
    }
}

/// Opens a volume that is active, and gets its key, which checks the password again.
fn luks_open(
    h: &UserRecord,
    setup: &mut HomeSetup,
    cache: &PasswordCache,
) -> Result<(Id128, Erased)> {
    acquire_open_luks_device(h, setup, false)?;
    let cd = setup.crypt_device();
    cd.load(CRYPT_LUKS2)
        .map_err(|e| log_error_errno!(e, "Failed to load LUKS superblock"))?;
    volume_key_size(cd)?;
    let uuid = luks_uuid(cd)?;
    let vk = luks_get_volume_key(h, cd, cache).map_err(log_unlock_failure)?;
    log_info!(
        "Discovered used LUKS device /dev/mapper/{}, and validated password.",
        setup.dm_name()
    );

    // crypt_resize() of a volume that somebody else activated needs the key in the keyring.
    cd.activate_by_volume_key(None, &vk, CRYPT_ACTIVATE_KEYRING_KEY)
        .map_err(|e| log_error_errno!(e, "Failed to upload volume key again"))?;
    log_info!("Successfully re-activated LUKS device.");
    Ok((uuid, vk))
}

/// Returns the type and the UUID of the file system on the volume.
fn fs_validate(dm_node: &str, uuid: Id128) -> Result<(String, Id128)> {
    let (fstype, u) = probe_file_system_by_path(dm_node)
        .map_err(|e| log_error_errno!(e, "Failed to probe file system"))?;
    if !supported_fstype(&fstype) {
        return Err(log_error_synthetic!(
            Errno::EPROTONOSUPPORT,
            "Image contains unsupported file system: {fstype}"
        ));
    }
    if !uuid.is_null() && uuid != u {
        return Err(log_error_synthetic!(
            Errno::EMEDIUMTYPE,
            "File system has wrong UUID."
        ));
    }
    log_info!("Probing file system completed (found {fstype}).");
    Ok((fstype, u))
}

/// Where the LUKS volume is: UUID, offset and size of the partition. Without a partition table it is all of the device,
/// and the size is `u64::MAX`. `ENOPKG` if there is no such thing, or something else.
fn luks_validate(
    fd: BorrowedFd<'_>,
    label: &str,
    partition_uuid: Id128,
    sector_size: Option<u32>,
) -> Result<(Id128, u64, u64)> {
    let mut b = Probe::new(fd, 0, 0)?;
    if let Some(sector_size) = sector_size {
        b.set_sector_size(sector_size);
    }
    b.set_superblock_flags(SuperblockFlags::TYPE);
    b.enable_partitions(true);
    b.set_partition_flags(PartitionFlags::ENTRY_DETAILS);
    found_or_enopkg(b.do_safeprobe())?;
    match b.lookup_value("TYPE") {
        Some(b"crypto_LUKS") => return Ok((Id128::NULL, 0, u64::MAX)),
        Some(_) => return Err(Errno::ENOPKG),
        None => {}
    }
    if b.lookup_value("PTTYPE") != Some(b"gpt") {
        return Err(Errno::ENOPKG);
    }
    let table = b.partitions()?.ok_or(Errno::ENOMEM)?;

    let mut result = None;
    for p in &table.partitions {
        if p.type_uuid() != Ok(SD_GPT_USER_HOME) || p.name().as_deref() != Some(label) {
            continue;
        }
        let id = match p.uuid() {
            Ok(id) if !partition_uuid.is_null() && id != partition_uuid => continue,
            Ok(id) => id,
            Err(e) => {
                log_debug_errno!(e, "Failed to read partition UUID, ignoring");
                Id128::NULL
            }
        };
        if result.is_some() {
            return Err(Errno::ENOPKG);
        }
        result = Some((id, p.start, p.size));
    }
    let (id, start, size) = result.ok_or(Errno::ENOPKG)?;

    // These are in units of 512 bytes, whatever the sector size.
    let bytes = |n: u64| n.checked_mul(512).ok_or(Errno::EINVAL);
    if size == 0 {
        return Err(Errno::EINVAL);
    }
    Ok((id, bytes(start)?, bytes(size)?))
}

/// The cipher for libcrypto that does what the volume does, and the size of its IV.
fn crypt_device_to_evp_cipher(cd: &CryptDevice) -> Result<(String, usize)> {
    dlopen_libcrypto(LOG_ERR)?;
    let invalid = |message: &str| log_error_synthetic!(Errno::EINVAL, "{message}");
    let cipher = cd
        .cipher()
        .ok_or_else(|| invalid("Cannot get cipher from LUKS device."))?;
    let mode = cd
        .cipher_mode()
        .ok_or_else(|| invalid("Cannot get cipher mode from LUKS device."))?;
    let key_size = cd
        .volume_key_size()
        .map_err(|_e| invalid("Cannot get volume key size from LUKS device."))?;

    let name = evp_cipher_name(&cipher, &mode, key_size);
    let (key_length, iv_length) = openssl_cipher_lengths(&name).map_err(|_e| {
        log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Selected cipher mode '{name}' not supported, can't encrypt JSON record."
        )
    })?;
    if key_length != key_size {
        return Err(invalid(
            "Key size of selected cipher doesn't meet our expectations.",
        ));
    }
    Ok((name, iv_length))
}

fn evp_cipher_name(cipher: &str, mode: &str, key_size: usize) -> String {
    // What comes after the hyphen is how the IV is made.
    let mode = mode.split('-').next().unwrap_or(mode);
    // XTS takes two keys.
    let bits = key_size * 8 / if mode == "xts" { 2 } else { 1 };
    format!("{cipher}-{bits}-{mode}")
}

enum TokenKind {
    /// There are no more.
    Last,
    Ours,
    Other,
}

fn classify_token(cd: &CryptDevice, token: i32) -> Result<TokenKind> {
    let (state, kind) = cd.token_status(token);
    match state {
        CRYPT_TOKEN_INACTIVE => Ok(TokenKind::Last),
        CRYPT_TOKEN_INTERNAL | CRYPT_TOKEN_INTERNAL_UNKNOWN | CRYPT_TOKEN_EXTERNAL => {
            Ok(TokenKind::Other)
        }
        CRYPT_TOKEN_EXTERNAL_UNKNOWN if kind.as_deref() == Some("systemd-homed") => {
            Ok(TokenKind::Ours)
        }
        CRYPT_TOKEN_EXTERNAL_UNKNOWN => Ok(TokenKind::Other),
        _ => Err(log_error_synthetic!(
            Errno::EINVAL,
            "Unexpected token state of token {token}: {state}"
        )),
    }
}

/// Decrypts the record in a token.
fn decrypt_luks_token(
    cipher: &str,
    iv_length: usize,
    volume_key: &[u8],
    v: &Value,
) -> Result<Value> {
    let invalid = |message: &str| log_error_synthetic!(Errno::EINVAL, "{message}");
    let field = |name: &str| {
        v.get(name)
            .ok_or_else(|| invalid(&format!("LUKS token lacks '{name}' field.")))
    };
    let (record, iv) = (field("record")?, field("iv")?);
    let decode = |v: &Value| v.as_str().ok_or(Errno::EINVAL).and_then(unbase64mem);
    let encrypted =
        decode(record).map_err(|e| log_error_errno!(e, "Failed to base64 decode record"))?;
    let iv = decode(iv).map_err(|e| log_error_errno!(e, "Failed to base64 decode IV"))?;
    if iv.len() != iv_length {
        return Err(invalid("IV size doesn't match."));
    }

    let decrypted = openssl_decrypt(cipher, volume_key, &iv, &encrypted)
        .map_err(|_e| invalid("Failed to decrypt JSON record."))?;
    if decrypted.contains(&0) {
        return Err(invalid("Inner NUL byte in JSON record, refusing."));
    }
    json::parse(&*decrypted, ParseFlags::MUST_BE_OBJECT).map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e.errno,
            "Failed to parse decrypted JSON record, refusing."
        )
    })
}

/// Loads the record from the LUKS header, and checks that it is for the same user and that the password is right.
#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
fn luks_validate_home_record(
    cd: &CryptDevice,
    h: &UserRecord,
    volume_key: &[u8],
    cache: &mut PasswordCache,
) -> Result<UserRecord> {
    for token in 0..cd.token_max(CRYPT_LUKS2) {
        match classify_token(cd, token)? {
            TokenKind::Last => break,
            TokenKind::Other => continue,
            TokenKind::Ours => {}
        }
        let text = cd
            .token_json_get(token)
            .map_err(|e| log_error_errno!(e, "Failed to read LUKS token {token}"))?;
        let v = json::parse(&text, ParseFlags::MUST_BE_OBJECT).map_err(|e| {
            log_error_errno!(
                e.errno,
                "Failed to parse LUKS token JSON data {}:{}",
                e.line,
                e.column
            )
        })?;
        let (cipher, iv_length) = crypt_device_to_evp_cipher(cd)?;
        let rr = decrypt_luks_token(&cipher, iv_length, volume_key, &v)?;

        let lhr = UserRecord::load(&rr, L::LOAD_EMBEDDED | L::PERMISSIVE)
            .map_err(|e| log_error_errno!(e, "Failed to parse user record"))?;
        if !h.compatible(&lhr) {
            return Err(log_error_synthetic!(
                Errno::EREMCHG,
                "LUKS home record not compatible with host record, refusing."
            ));
        }
        let authenticated = user_record_authenticate(&lhr, h, cache, true)?;
        assert!(authenticated, "strict verification insists on a password");
        return Ok(lhr);
    }
    Err(log_error_synthetic!(
        Errno::EBADMSG,
        "Couldn't find home record in LUKS2 header, refusing."
    ))
}

fn encrypt_luks_token(
    cipher: &str,
    iv_length: usize,
    volume_key: &[u8],
    hr: &UserRecord,
) -> Result<String> {
    let mut iv = vec![0; iv_length];
    crypto_random_bytes(&mut iv).map_err(|e| log_error_errno!(e, "Failed to generate IV"))?;
    let text = json::format(&hr.json, FormatFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to format user record for LUKS"))?;
    let encrypted = openssl_encrypt(cipher, volume_key, &iv, text.as_bytes())
        .map_err(|_e| log_error_synthetic!(Errno::EINVAL, "Failed to encrypt JSON record."))?;
    let v = Builder::new()
        .string("type", "systemd-homed")
        .pair("keyslots", json::json!([]))
        .string("record", base64mem(encrypted).as_str())
        .string("iv", base64mem(iv).as_str())
        .build();
    json::format(&v, FormatFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to format encrypted user record for LUKS"))
}

fn format_luks_token_text(cd: &CryptDevice, hr: &UserRecord, volume_key: &[u8]) -> Result<String> {
    let (cipher, iv_length) = crypt_device_to_evp_cipher(cd)?;
    encrypt_luks_token(&cipher, iv_length, volume_key, hr)
}

/// Stores the record in the LUKS2 header, encrypted like the volume. The file systems of the kernel are not made for
/// media that nobody trusts. So we want to check the record before we mount, for which it must not be in the file
/// system.
pub fn home_store_header_identity_luks(
    h: &UserRecord,
    setup: &HomeSetup,
    old_home: Option<&UserRecord>,
) -> Result {
    let Some(cd) = &setup.crypt_device else {
        return Ok(());
    };
    let volume_key = setup.volume_key();

    let header_home = h
        .clone_with(L::EXTRACT_EMBEDDED | L::PERMISSIVE)
        .map_err(|e| log_error_errno!(e, "Failed to determine new header record"))?;
    if old_home.is_some_and(|old| old.equal(&header_home)) {
        log_debug!("Not updating header home record.");
        return Ok(());
    }

    let mut text = Some(format_luks_token_text(cd, &header_home, volume_key)?);
    for token in 0..cd.token_max(CRYPT_LUKS2) {
        match classify_token(cd, token)? {
            TokenKind::Last => break,
            TokenKind::Other => continue,
            TokenKind::Ours => {}
        }
        // If there are more of ours these are removed.
        cd.token_json_set(token, text.take().as_deref())
            .map_err(|e| log_error_errno!(e, "Failed to set JSON token for slot {token}"))?;
    }
    if text.is_some() {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "Didn't find any record token to update."
        ));
    }
    log_info!("Wrote LUKS header user record.");
    Ok(())
}

/// Tells the device about all blocks that are free.
pub fn run_fitrim(root_fd: BorrowedFd<'_>) -> Result {
    let mut range = FstrimRange {
        start: 0,
        len: u64::MAX,
        minlen: 0,
    };
    // SAFETY: the structure is the one that belongs to the request.
    match Errno::result(unsafe { libc::ioctl(root_fd.as_raw_fd(), FITRIM, &raw mut range) }) {
        Err(e) if errno_is_not_supported(e) || e == Errno::EBADF => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "File system does not support FITRIM, not trimming."
            );
            return Ok(());
        }
        r => r.map_err(|e| log_warning_errno!(e, "Failed to invoke FITRIM, ignoring"))?,
    };
    log_info!("Discarded unused {}.", format_bytes(range.len));
    Ok(())
}

fn blocks(size: i64) -> i64 {
    (size as u64).div_ceil(512) as i64
}

/// Allocates all blocks of the image file that are missing. `ENOSPC` if there is no space for them.
pub fn run_fallocate(backing_fd: BorrowedFd<'_>, st: Option<&FileStat>) -> Result {
    let stbuf;
    let st = match st {
        Some(st) => st,
        None => {
            stbuf = fstat(backing_fd).map_err(|e| log_error_errno!(e, "Failed to fstat()"))?;
            &stbuf
        }
    };
    if !is_regular(st) {
        return Ok(());
    }
    if st.st_blocks >= blocks(st.st_size) {
        log_info!("Backing file is fully allocated already.");
        return Ok(());
    }
    if let Err(e) = fallocate(backing_fd, libc::FALLOC_FL_KEEP_SIZE, st.st_size as u64) {
        if errno_is_not_supported(e) {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "fallocate() not supported on file system, ignoring."
            );
            return Ok(());
        }
        if errno_is_disk_space(e) {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "Not enough disk space to fully allocate home."
            );
            return Err(Errno::ENOSPC);
        }
        return Err(log_error_errno!(
            e,
            "Failed to allocate backing file blocks"
        ));
    }
    log_info!(
        "Allocated additional {}.",
        format_bytes((blocks(st.st_size) - st.st_blocks) as u64 * 512)
    );
    Ok(())
}

fn fallocate(fd: BorrowedFd<'_>, mode: i32, size: u64) -> Result {
    let size = libc::off_t::try_from(size).map_err(|_e| Errno::EFBIG)?;
    // SAFETY: takes no pointers.
    Errno::result(unsafe { libc::fallocate(fd.as_raw_fd(), mode, 0, size) }).map(drop)
}

fn run_fallocate_by_path(backing_path: &str) -> Result {
    let oflags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NONBLOCK;
    let backing_fd = open(backing_path, oflags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open '{backing_path}' for fallocate()"))?;
    run_fallocate(backing_fd.as_fd(), None)
}

/// With $SYSTEMD_LUKS_LOCK the image is locked, and the descriptor sent to homed, which keeps it open as long as the home
/// is active. So nobody else mounts it, also not across the network.
fn lock_image_fd(image_fd: BorrowedFd<'_>, ip: &str) -> Result {
    match getenv_bool("SYSTEMD_LUKS_LOCK") {
        Ok(true) => {}
        Ok(false) | Err(Errno::ENXIO) => return Ok(()),
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to parse $SYSTEMD_LUKS_LOCK environment variable"
            ));
        }
    }
    flock(image_fd, libc::LOCK_EX | libc::LOCK_NB).map_err(|e| {
        if e == Errno::EAGAIN {
            log_full_errno_field!(LOG_ERR, e, "Image file '{ip}' already locked, can't use.");
            Errno::EADDRINUSE
        } else {
            log_error_errno!(e, "Failed to lock image file '{ip}'")
        }
    })?;
    log_info!("Successfully locked image file '{ip}'.");
    if let Err(e) = sd_pid_notify_with_fds(0, false, "SYSTEMD_LUKS_LOCK_FD=1", &[image_fd]) {
        log_warning_errno!(e, "Failed to send LUKS lock fd to parent, ignoring");
    }
    Ok(())
}

fn open_image_file(ip: &str) -> Result<(OwnedFd, FileStat)> {
    let oflags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NONBLOCK;
    let image_fd = open(ip, oflags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open image file {ip}"))?;
    let st = fstat(&image_fd).map_err(|e| log_error_errno!(e, "Failed to fstat() image file"))?;
    stat_verify_regular_or_block(&st).map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e,
            "Image file '{ip}' is not a regular file or block device."
        )
    })?;
    // Locks on block devices would interfere with udev, and they do not work across the network anyway.
    if is_regular(&st) {
        lock_image_fd(image_fd.as_fd(), ip)?;
    }
    Ok((image_fd, st))
}

/// The sector size of the record. `None` means that it is not set, and has to be probed.
fn record_sector_size(h: &UserRecord) -> Option<u32> {
    (h.luks_sector_size != u64::MAX).then(|| h.luks_sector_size() as u32)
}

/// Offset and size of what the volume of an active home is on.
fn active_partition_range(setup: &HomeSetup, n: &str) -> Result<(u64, u64)> {
    let d = setup.loop_device();
    match loop_device_get_range(d) {
        Ok(range) => return Ok(range),
        Err(Errno::ENOTTY | Errno::EINVAL) => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to get block device metrics of {n}"
            ));
        }
    }

    let st = fstat(d.fd()).map_err(|e| log_error_errno!(e, "Failed to stat block device {n}"))?;
    let sysfs = format!("/sys/dev/block/{}", format_devnum(st.st_rdev));
    let offset = match access(format!("{sysfs}/partition").as_str(), AccessFlags::F_OK) {
        Err(Errno::ENOENT) => 0,
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to determine whether {sysfs}/partition exists"
            ));
        }
        Ok(()) => {
            let buffer = read_one_line_file(&format!("{sysfs}/start"))
                .map_err(|e| log_error_errno!(e, "Failed to read partition start offset"))?;
            let start = safe_atou64(&buffer)
                .map_err(|e| log_error_errno!(e, "Failed to parse partition start offset"))?;
            start.checked_mul(512).ok_or_else(|| {
                log_error_synthetic!(
                    Errno::E2BIG,
                    "Offset too large for 64 byte range, refusing."
                )
            })?
        }
    };
    Ok((offset, d.device_size))
}

/// What came out of setting up the layers.
struct Found {
    partition_uuid: Id128,
    luks_uuid: Id128,
    fs_uuid: Id128,
    volume_key: Option<Erased>,
    offset: u64,
    size: u64,
    luks_home: Option<UserRecord>,
}

fn open_activated_luks(
    h: &UserRecord,
    setup: &mut HomeSetup,
    cache: &mut PasswordCache,
    want_luks_home: bool,
) -> Result<Found> {
    let mut found_luks_uuid = Id128::NULL;
    let mut volume_key = None;
    if setup.crypt_device.is_none() {
        let (uuid, vk) = luks_open(h, setup, cache)?;
        found_luks_uuid = uuid;
        volume_key = Some(vk);
    }
    let luks_home = if want_luks_home {
        let vk = volume_key
            .as_ref()
            .or(setup.volume_key.as_ref())
            .ok_or(Errno::EINVAL)?;
        Some(luks_validate_home_record(
            setup.crypt_device(),
            h,
            vk,
            cache,
        )?)
    } else {
        None
    };

    let Some(n) = setup.crypt_device().device_name() else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Failed to determine backing device for DM {}.",
            setup.dm_name()
        ));
    };
    if setup.loop_device.is_none() {
        let d = loop_device_open_from_path(&n, OFlag::O_RDWR, libc::LOCK_UN)
            .map_err(|e| log_error_errno!(e, "Failed to open loopback device {n}"))?;
        setup.loop_device = Some(d);
    }
    let (offset, size) = active_partition_range(setup, &n)?;
    log_info!(
        "Discovered used loopback device {}.",
        setup.loop_device().node
    );

    if setup.root_fd.is_none() {
        let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
        let fd = open(h.home_directory(), oflags, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open home directory"))?;
        setup.root_fd = Some(fd);
    }
    Ok(Found {
        partition_uuid: Id128::NULL,
        luks_uuid: found_luks_uuid,
        fs_uuid: Id128::NULL,
        volume_key,
        offset,
        size,
        luks_home,
    })
}

/// Without /dev/loop-control, for example in a container. homed knows the error that this becomes, `ENOLINK`.
const NO_LOOP_DEVICES: &str = "Loopback block device support is not available on this system.";

#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream has the same assertions"
)]
fn set_up_luks(
    h: &UserRecord,
    flags: HomeSetupFlags,
    ip: &str,
    st: &FileStat,
    setup: &mut HomeSetup,
    cache: &mut PasswordCache,
    want_luks_home: bool,
) -> Result<Found> {
    assert!(
        setup.root_fd.is_none() && setup.crypt_device.is_none() && setup.loop_device.is_none(),
        "the home is set up already"
    );

    let sector_size = record_sector_size(h);
    let (partition_uuid, offset, size) =
        luks_validate(setup.image_fd(), label(h), h.partition_uuid, sector_size)
            .map_err(|e| log_error_errno!(e, "Failed to validate disk label"))?;

    // Up to here nothing was changed.
    if run_mark_dirty(setup.image_fd(), true) == Ok(true) {
        setup.do_mark_clean = true;
    }
    if !flags.contains(HomeSetupFlags::LUKS_DONT_FALLOCATE) && !h.luks_discard() {
        run_fallocate(setup.image_fd(), Some(st))?;
    }

    // Otherwise there would be a loop device on top of the block device.
    if is_block(st) {
        assert!(
            offset == 0 && size == u64::MAX,
            "otherwise there would be a loop device on top of the block device"
        );
    }
    let d = loop_device_make(
        setup.image_fd(),
        Some(OFlag::O_RDWR),
        offset,
        size,
        sector_size.unwrap_or(u32::MAX),
        0,
        libc::LOCK_UN,
    )
    .map_err(|e| match e {
        Errno::ENOENT => {
            log_error_errno_field!(e, "{NO_LOOP_DEVICES}");
            Errno::ENOLINK
        }
        e => log_error_errno!(e, "Failed to allocate loopback context"),
    })?;
    let node = d.node.clone();
    setup.loop_device = Some(d);
    log_info!(
        "Setting up loopback device {} completed.",
        if node.is_empty() { ip } else { &node }
    );

    let discard = h.luks_discard() || h.luks_offline_discard();
    let luks = luks_setup(h, &node, setup.dm_name(), cache, discard)?;
    setup.crypt_device = Some(luks.cd);
    setup.key_serial = luks.key_serial;
    setup.undo_dm = true;

    let luks_home = if want_luks_home {
        Some(luks_validate_home_record(
            setup.crypt_device(),
            h,
            &luks.volume_key,
            cache,
        )?)
    } else {
        None
    };
    let (fstype, fs_uuid) = fs_validate(setup.dm_node(), h.file_system_uuid)?;
    run_fsck(setup.dm_node(), &fstype)?;
    home_unshare_and_mount(
        setup.dm_node(),
        &fstype,
        h.luks_discard(),
        mount_flags(h),
        h.luks_extra_mount_options.as_deref(),
    )?;
    setup.undo_mount = true;

    let subdir = path_join(&[HOME_RUNTIME_WORK_DIR, label(h)]);
    let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    let fd = open(subdir.as_str(), oflags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open home directory"))?;
    setup.root_fd = Some(fd);

    if h.luks_discard() {
        let _ = run_fitrim(setup.root_fd());
    }
    setup.do_offline_fitrim = h.luks_offline_discard();
    setup.do_offline_fallocate = !setup.do_offline_fitrim;
    setup.tolerate_offline_fallocate_enospc = flags.contains(HomeSetupFlags::LUKS_DONT_FALLOCATE);

    Ok(Found {
        partition_uuid,
        luks_uuid: luks.uuid,
        fs_uuid,
        volume_key: Some(luks.volume_key),
        offset,
        size,
        luks_home,
    })
}

pub fn home_setup_luks(
    h: &UserRecord,
    flags: HomeSetupFlags,
    force_image_path: Option<&str>,
    setup: &mut HomeSetup,
    cache: &mut PasswordCache,
    want_luks_home: bool,
) -> Result<Option<UserRecord>> {
    dlopen_cryptsetup(LOG_DEBUG)?;
    make_dm_names(h, setup);

    let ip = force_image_path.or(h.image_path()).ok_or(Errno::EINVAL)?;
    let st = match &setup.image_fd {
        Some(fd) => fstat(fd).map_err(|e| log_error_errno!(e, "Failed to stat image"))?,
        None => {
            let (fd, st) = open_image_file(ip)?;
            setup.image_fd = Some(fd);
            st
        }
    };

    let found = if flags.contains(HomeSetupFlags::ALREADY_ACTIVATED) {
        open_activated_luks(h, setup, cache, want_luks_home)?
    } else {
        set_up_luks(h, flags, ip, &st, setup, cache, want_luks_home)?
    };
    for (field, id) in [
        (&mut setup.found_partition_uuid, found.partition_uuid),
        (&mut setup.found_luks_uuid, found.luks_uuid),
        (&mut setup.found_fs_uuid, found.fs_uuid),
    ] {
        if !id.is_null() {
            *field = id;
        }
    }
    setup.partition_offset = found.offset;
    setup.partition_size = found.size;
    if found.volume_key.is_some() {
        setup.volume_key = found.volume_key;
    }
    Ok(found.luks_home)
}

fn print_size_summary(host_size: u64, encrypted_size: u64, sfs: &libc::statfs) {
    let frsize = sfs.f_frsize as u64;
    log_info!(
        "Image size is {}, file system size is {}, file system payload size is {}, file system free is {}.",
        format_bytes(host_size),
        format_bytes(encrypted_size),
        format_bytes(sfs.f_blocks.wrapping_mul(frsize)),
        format_bytes(sfs.f_bfree.wrapping_mul(frsize))
    );
}

fn home_auto_grow_luks(h: &UserRecord, setup: &mut HomeSetup, cache: &mut PasswordCache) -> Result {
    if h.auto_resize_mode() == AutoResizeMode::Off {
        return Ok(());
    }
    let sfs = xstatfsat(setup.root_fd(), "")
        .map_err(|e| log_error_errno!(e, "Failed to statfs home directory"))?;
    if !fs_can_online_shrink_and_grow(FsType(sfs.f_type)) {
        log_debug!(
            "Not auto-grow file system, since selected file system cannot do both online shrink and grow."
        );
        return Ok(());
    }
    log_debug!("Initiating auto-grow...");
    let flags = HomeSetupFlags::ALREADY_ACTIVATED
        | HomeSetupFlags::RESIZE_DONT_SYNC_IDENTITIES
        | HomeSetupFlags::RESIZE_DONT_SHRINK
        | HomeSetupFlags::RESIZE_DONT_UNDO;
    home_resize_luks(h, flags, setup, cache).map(drop)
}

pub fn home_activate_luks(
    h: &UserRecord,
    flags: HomeSetupFlags,
    setup: &mut HomeSetup,
    cache: &mut PasswordCache,
) -> Result<UserRecord> {
    dlopen_cryptsetup(LOG_DEBUG)?;
    let hd = h.home_directory().to_owned();
    if home_get_state_luks(h, setup)? {
        return Err(log_error_synthetic!(
            Errno::EEXIST,
            "Device mapper device {} already exists, refusing.",
            setup.dm_node()
        ));
    }

    let luks_home_record = home_setup_luks(h, flags, None, setup, cache, true)?;
    home_auto_grow_luks(h, setup, cache)?;

    let host_size = block_get_size_by_fd(setup.loop_device().fd())
        .map_err(|e| log_error_errno!(e, "Failed to get loopback block device size"))?;
    let encrypted_size = block_get_size_by_path(setup.dm_node())
        .map_err(|e| log_error_errno!(e, "Failed to get LUKS block device size"))?;

    let (mut new_home, sfs) = home_refresh(h, flags, setup, luks_home_record.as_ref(), cache)?;
    home_extend_embedded_identity(&mut new_home, h, setup)?;

    setup.root_fd = None;
    home_move_mount(Some(label(h)), &hd)?;
    setup.undo_mount = false;
    setup.do_offline_fitrim = false;

    // From now on both devices go away by themselves once the home is unmounted.
    if let Some(d) = &setup.loop_device {
        loop_device_relinquish(d);
    }
    if let Err(e) = crypt_deactivate_by_name(setup.dm_name(), CRYPT_DEACTIVATE_DEFERRED) {
        log_warning_errno!(e, "Failed to relinquish DM device, ignoring");
    }
    setup.undo_dm = false;
    setup.do_offline_fallocate = false;
    setup.do_mark_clean = false;
    setup.do_drop_caches = false;
    setup.key_serial.leak();

    log_info!("Activation completed.");
    print_size_summary(host_size, encrypted_size, &sfs);
    Ok(new_home)
}

/// The devices go away by themselves, but we want to know when that has happened. The loop device does not matter, as it
/// has no fixed name. Returns whether it was us who detached the volume.
pub fn home_deactivate_luks(h: &UserRecord, setup: &mut HomeSetup) -> Result<bool> {
    let mut we_detached = false;

    if setup.crypt_device.is_none() {
        let acquired = acquire_open_luks_device(h, setup, true).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to initialize cryptsetup context for {}",
                setup.dm_name.as_deref().unwrap_or("(null)")
            )
        })?;
        if !acquired {
            log_debug!("LUKS device {} has already been detached.", setup.dm_name());
        }
    }
    if let Some(cd) = &setup.crypt_device {
        let dm_node = setup.dm_node();
        log_info!("Discovered used LUKS device {dm_node}.");
        match cd.deactivate_by_name(setup.dm_name(), 0) {
            Ok(()) => {
                log_info!("LUKS device detaching completed.");
                we_detached = true;
            }
            Err(e) if errno_is_detached(e) => {
                log_full_errno_field!(LOG_DEBUG, e, "LUKS device {dm_node} is already detached.");
            }
            Err(e) => {
                return Err(log_full_errno!(
                    LOG_INFO,
                    e,
                    "LUKS device {dm_node} couldn't be deactivated"
                ));
            }
        }
    }
    let _ = wait_for_block_device_gone(setup, 30 * USEC_PER_SEC);
    setup.undo_dm = false;

    let ip = h.image_path().ok_or(Errno::EINVAL)?;
    if h.luks_offline_discard() {
        log_debug!("Not allocating on logout.");
    } else {
        let _ = run_fallocate_by_path(ip);
    }
    let _ = run_mark_dirty_by_path(ip, false);
    Ok(we_detached)
}

pub fn home_trim_luks(h: &UserRecord, setup: &HomeSetup) {
    if h.luks_offline_discard() {
        let _ = run_fitrim(setup.root_fd());
    } else {
        log_debug!("Not trimming on logout.");
    }
}

fn cstring(s: &str) -> CString {
    CString::new(s).unwrap_or_default()
}

fn build_good_pbkdf(hr: &UserRecord) -> PbkdfType {
    let iterations = hr.luks_pbkdf_force_iterations();
    let benchmark = iterations == u64::MAX;
    PbkdfType {
        kind: cstring(hr.luks_pbkdf_type()),
        hash: cstring(hr.luks_pbkdf_hash_algorithm()),
        time_ms: if benchmark {
            (hr.luks_pbkdf_time_cost_usec() / USEC_PER_MSEC) as u32
        } else {
            0
        },
        iterations: if benchmark { 0 } else { iterations as u32 },
        max_memory_kb: (hr.luks_pbkdf_memory_cost() / 1024) as u32,
        parallel_threads: hr.luks_pbkdf_parallel_threads() as u32,
        flags: if benchmark {
            0
        } else {
            CRYPT_PBKDF_NO_BENCHMARK
        },
    }
}

/// For keys from security tokens, which are random already.
fn build_minimal_pbkdf(hr: &UserRecord) -> PbkdfType {
    PbkdfType {
        kind: c"pbkdf2".to_owned(),
        hash: cstring(hr.luks_pbkdf_hash_algorithm()),
        time_ms: 0,
        // The minimum of NIST SP 800-132, section 5.2
        iterations: 1000,
        max_memory_kb: 0,
        parallel_threads: 0,
        flags: CRYPT_PBKDF_NO_BENCHMARK,
    }
}

struct FormatParameters<'a> {
    node: &'a str,
    dm_name: &'a str,
    uuid: Id128,
    discard: bool,
    sector_size: u32,
}

/// Makes a LUKS2 volume and activates it.
fn luks_format(
    p: &FormatParameters<'_>,
    cache: &PasswordCache,
    effective_passwords: &[String],
    hr: &UserRecord,
) -> Result<CryptDevice> {
    let cd = CryptDevice::init(p.node)
        .map_err(|e| log_error_errno!(e, "Failed to allocate libcryptsetup context"))?;

    // libcryptsetup would make a key too, but not tell us, and we need it to encrypt the record.
    let mut volume_key = Erased::from(vec![0; hr.luks_volume_key_size() as usize]);
    crypto_random_bytes(&mut volume_key)
        .map_err(|e| log_error_errno!(e, "Failed to generate volume key"))?;
    // The most that LUKS2 can have
    cd.set_metadata_size(4096 * 1024, 0)
        .map_err(|e| log_error_errno!(e, "Failed to change LUKS2 metadata size"))?;

    let good_pbkdf = build_good_pbkdf(hr);
    let minimal_pbkdf = build_minimal_pbkdf(hr);
    cd.format_luks2(&Luks2Format {
        cipher: hr.luks_cipher(),
        cipher_mode: hr.luks_cipher_mode(),
        uuid: Some(&p.uuid.to_uuid_string()),
        volume_key: &volume_key,
        pbkdf: Some(&good_pbkdf),
        sector_size: p.sector_size,
        label: Some(label(hr)),
        subsystem: Some("systemd-home"),
    })
    .map_err(|e| log_error_errno!(e, "Failed to format LUKS image"))?;
    log_info!("LUKS formatting completed.");

    for (slot, pp) in effective_passwords.iter().enumerate() {
        let slot = slot as i32;
        let pbkdf = if password_cache_contains(cache, pp) {
            log_debug!("Using minimal PBKDF for slot {slot}");
            &minimal_pbkdf
        } else {
            log_debug!("Using good PBKDF for slot {slot}");
            &good_pbkdf
        };
        cd.set_pbkdf_type(pbkdf)
            .map_err(|e| log_error_errno!(e, "Failed to tweak PBKDF for slot {slot}"))?;
        cd.keyslot_add_by_volume_key(slot, &volume_key, pp.as_bytes())
            .map_err(|e| log_error_errno!(e, "Failed to set up LUKS password for slot {slot}"))?;
        log_info!("Writing password to LUKS keyslot {slot} completed.");
    }

    let flags = if p.discard {
        CRYPT_ACTIVATE_ALLOW_DISCARDS
    } else {
        0
    };
    cd.activate_by_volume_key(Some(p.dm_name), &volume_key, flags)
        .map_err(|e| log_error_errno!(e, "Failed to activate LUKS superblock"))?;
    log_info!("LUKS activation by volume key succeeded.");

    let reduced = hr
        .clone_with(L::EXTRACT_EMBEDDED | L::PERMISSIVE)
        .map_err(|e| log_error_errno!(e, "Failed to prepare home record for LUKS"))?;
    let text = format_luks_token_text(&cd, &reduced, &volume_key)?;
    cd.token_json_set(CRYPT_ANY_TOKEN, Some(&text))
        .map_err(|e| log_error_errno!(e, "Failed to set LUKS JSON token"))?;
    log_info!("Writing user record as LUKS token completed.");
    Ok(cd)
}

/// Writes a GPT with one partition that takes all the space, and returns its offset and size.
#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream has the same assertions"
)]
fn make_partition_table(
    fd: BorrowedFd<'_>,
    sector_size: Option<u32>,
    label: &str,
    uuid: Id128,
) -> Result<(u64, u64)> {
    let overflow = |message: &str| log_error_synthetic!(Errno::ERANGE, "{message}");

    let c = FdiskContext::new_at(fd, None, false, sector_size)
        .map_err(|e| log_error_errno!(e, "Failed to open device"))?;
    c.create_disklabel("gpt")
        .map_err(|e| log_error_errno!(e, "Failed to create GPT disk label"))?;

    let p = FdiskPartition::new()?;
    p.set_type(SD_GPT_USER_HOME)
        .map_err(|e| log_error_errno!(e, "Failed to set partition type"))?;
    p.partno_follow_default(true).map_err(|e| {
        log_error_errno!(e, "Failed to place partition at first free partition index")
    })?;

    let fdisk_sector_size = c.get_sector_size();
    let start = disk_size_round_up(c.get_first_lba() * fdisk_sector_size);
    log_debug!("Starting partition at offset {start}");
    if start == u64::MAX {
        return Err(overflow("Overflow while rounding up start LBA."));
    }
    let end = disk_size_round_down((c.get_last_lba() + 1) * fdisk_sector_size);
    if end <= start {
        return Err(overflow("Resulting partition size zero or negative."));
    }

    p.set_start(start / fdisk_sector_size)
        .map_err(|e| log_error_errno!(e, "Failed to place partition at offset {start}"))?;
    p.set_size((end - start) / fdisk_sector_size)
        .map_err(|e| log_error_errno!(e, "Failed to end partition at offset {end}"))?;
    p.set_name(label)
        .map_err(|e| log_error_errno!(e, "Failed to set partition name"))?;
    p.set_uuid(uuid)
        .map_err(|e| log_error_errno!(e, "Failed to set partition UUID"))?;
    c.add_partition(&p)
        .map_err(|e| log_error_errno!(e, "Failed to add partition"))?;
    c.write_disklabel()
        .map_err(|e| log_error_errno!(e, "Failed to write disk label"))?;

    let q = c
        .get_partition(0)
        .map_err(|e| log_error_errno!(e, "Failed to read created partition metadata"))?;
    assert!(
        q.has_start() && q.has_size(),
        "libfdisk has placed the partition"
    );
    let bytes = |sectors: u64, message: &str| {
        sectors
            .checked_mul(fdisk_sector_size)
            .ok_or_else(|| overflow(message))
    };
    Ok((
        bytes(q.get_start(), "Partition offset too large.")?,
        bytes(q.get_size(), "Partition size too large.")?,
    ))
}

fn supported_fs_size(fstype: &str, host_size: u64) -> bool {
    minimal_size_by_fs_name(fstype).is_some_and(|m| host_size >= m)
}

/// Waits until udev has made the symlink, since our caller probably wants to use it at once.
fn wait_for_devlink(path: &str) -> Result {
    let until = usec_add(now(libc::CLOCK_MONOTONIC), 45 * USEC_PER_SEC);
    let mut inotify_fd: Option<OwnedFd> = None;
    loop {
        match access_nofollow(path, libc::F_OK) {
            Ok(()) => return Ok(()),
            Err(Errno::ENOENT) => {}
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to determine whether {path} exists"
                ));
            }
        }
        let fd = match &inotify_fd {
            Some(fd) => fd,
            None => inotify_fd.insert(
                inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)
                    .map_err(|e| log_error_errno!(e, "Failed to allocate inotify fd"))?,
            ),
        };

        let extract = |path: &str| {
            path_extract_directory(path).map_err(|e| {
                if e == Errno::EADDRNOTAVAIL {
                    return e;
                }
                log_error_errno!(
                    e,
                    "Failed to extract directory from device node path '{path}'"
                )
            })
        };
        let mut dn = extract(path)?;
        loop {
            log_info!("Watching {dn}");
            let mask = libc::IN_CREATE
                | libc::IN_MOVED_TO
                | libc::IN_ONLYDIR
                | libc::IN_DELETE_SELF
                | libc::IN_MOVE_SELF;
            match inotify_add_watch(fd.as_fd(), &dn, mask) {
                Ok(_) => break,
                Err(Errno::ENOENT) => {}
                Err(e) => return Err(log_error_errno!(e, "Failed to add watch on {dn}")),
            }
            dn = match extract(&dn) {
                // Arrived at the top
                Err(Errno::EADDRNOTAVAIL) => break,
                r => r?,
            };
        }

        let w = now(libc::CLOCK_MONOTONIC);
        if w >= until {
            return Err(log_error_synthetic!(
                Errno::ETIMEDOUT,
                "Device link {path} still hasn't shown up, giving up."
            ));
        }
        match fd_wait_for_event(fd.as_fd(), libc::POLLIN, until - w) {
            Err(e) if errno_is_transient(e) => continue,
            r => r.map_err(|e| log_error_errno!(e, "Failed to watch inotify"))?,
        };
        let _ = flush_fd(fd.as_fd());
    }
}

/// What is asked for in the record, but not more than there is, and enough for the file system.
fn initial_image_size(h: &UserRecord, available: u64, fstype: &str) -> Result<u64> {
    let upper_boundary = disk_size_round_down(available);
    let size = if h.disk_size != u64::MAX {
        disk_size_round_down(h.disk_size).min(upper_boundary)
    } else if h.disk_size_relative == u64::MAX {
        if upper_boundary > u64::MAX / USER_DISK_SIZE_DEFAULT_PERCENT {
            return Err(log_error_synthetic!(
                Errno::EOVERFLOW,
                "Disk size too large."
            ));
        }
        let size = disk_size_round_down(upper_boundary * USER_DISK_SIZE_DEFAULT_PERCENT / 100);
        log_info!(
            "Sizing home to {USER_DISK_SIZE_DEFAULT_PERCENT}% of available disk space, which is {}.",
            format_bytes(size)
        );
        size
    } else {
        const MAX: u64 = u32::MAX as u64;
        let relative = h.disk_size_relative;
        #[expect(
            clippy::cast_precision_loss,
            reason = "upstream calculates with double, and the size has to be the same"
        )]
        let size = (upper_boundary as f64 * relative.min(MAX) as f64 / f64::from(u32::MAX)) as u64;
        let size = disk_size_round_down(size);
        log_info!(
            "Sizing home to {}.{}% of available disk space, which is {}.",
            relative.wrapping_mul(100) / MAX,
            relative.wrapping_mul(1000) / MAX % 10,
            format_bytes(size)
        );
        size
    };
    let lower_boundary = minimal_size_by_fs_name(fstype)
        .map_or(0, |m| m + GPT_LUKS2_OVERHEAD)
        .max(USER_DISK_SIZE_MIN);
    Ok(size.max(lower_boundary))
}

fn calculate_initial_image_size(
    h: &UserRecord,
    image_fd: BorrowedFd<'_>,
    fstype: &str,
) -> Result<u64> {
    let sfs =
        xstatfsat(image_fd, "").map_err(|e| log_error_errno!(e, "statfs() on image failed"))?;
    initial_image_size(h, (sfs.f_bsize as u64).wrapping_mul(sfs.f_bavail), fstype)
}

/// Returns whether the blocks are allocated. `ENOSPC` if there is no space for them.
fn home_truncate(h: &UserRecord, fd: BorrowedFd<'_>, size: u64) -> Result<bool> {
    let failed = |e: Errno| {
        if errno_is_disk_space(e) {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "Not enough disk space to allocate home of size {}.",
                format_bytes(size)
            );
            return Errno::ENOSPC;
        }
        log_error_errno!(e, "Failed to truncate home image")
    };
    if !h.luks_discard() {
        match fallocate(fd, 0, size) {
            // ZFS for example
            Err(e) if errno_is_not_supported(e) => {
                log_full_errno_field!(
                    LOG_NOTICE,
                    e,
                    "Backing file system does not support fallocate(), falling back to ftruncate(), i.e. implicitly using non-discard mode."
                );
            }
            r => return r.map(|()| true).map_err(failed),
        }
    }
    ftruncate(fd, size as i64).map(|()| false).map_err(failed)
}

fn random_unless_set(id: Id128) -> Id128 {
    if id.is_null() {
        sd_id128_randomize()
    } else {
        id
    }
}

/// Prepares a real device, such as a USB stick, and returns how much of it to use.
fn open_block_device_for_home(
    h: &UserRecord,
    setup: &mut HomeSetup,
    ip: &str,
    fstype: &str,
) -> Result<u64> {
    let (fd, st) = open_image_file(ip)?;
    let image_fd: &OwnedFd = setup.image_fd.insert(fd);
    let image_fd = image_fd.as_fd();
    stat_verify_block(&st).inspect_err(|&e| {
        log_full_errno_field!(LOG_ERR, e, "Device is not a block device, refusing.");
    })?;

    let sysfs = format!("/sys/dev/block/{}/partition", format_devnum(st.st_rdev));
    match access(sysfs.as_str(), AccessFlags::F_OK) {
        Err(Errno::ENOENT) => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check whether {sysfs} exists"
            ));
        }
        Ok(()) => {
            return Err(log_error_synthetic!(
                Errno::ENOTBLK,
                "Operating on partitions is currently not supported, sorry. Please specify a top-level block device."
            ));
        }
    }
    // Keeps udev from reading what is not finished.
    flock(image_fd, libc::LOCK_EX)
        .map_err(|e| log_error_errno!(e, "Failed to lock block device {ip}"))?;
    let block_device_size = blockdev_get_device_size(image_fd)
        .map_err(|e| log_error_errno!(e, "Failed to read block device size"))?;

    const MAX: u64 = u32::MAX as u64;
    let host_size = if h.disk_size == u64::MAX {
        if h.disk_size_relative < MAX {
            disk_size_round_down(block_device_size.wrapping_mul(h.disk_size_relative) / MAX)
                .clamp(USER_DISK_SIZE_MIN, USER_DISK_SIZE_MAX)
        } else {
            block_device_size
        }
    } else if h.disk_size > block_device_size {
        return Err(log_error_synthetic!(
            Errno::EMSGSIZE,
            "Selected disk size larger than backing block device, refusing."
        ));
    } else {
        disk_size_round_down(h.disk_size)
    };
    if !supported_fs_size(fstype, host_size.saturating_sub(GPT_LUKS2_OVERHEAD)) {
        return Err(log_error_synthetic!(
            Errno::ERANGE,
            "Selected file system size too small for {fstype}."
        ));
    }

    if h.luks_discard() || h.luks_offline_discard() {
        let range = [0, block_device_size];
        // SAFETY: the request takes two numbers.
        match Errno::result(unsafe {
            libc::ioctl(image_fd.as_raw_fd(), BLKDISCARD, range.as_ptr())
        }) {
            Ok(_) => log_info!("Full device discard completed."),
            Err(e) => {
                let level = if e == Errno::EOPNOTSUPP {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                };
                log_full_errno!(
                    level,
                    e,
                    "Failed to issue full-device BLKDISCARD on device, ignoring"
                );
            }
        }
    }
    Ok(host_size)
}

/// Makes an image file under a temporary name, and returns its size.
fn create_image_file(h: &UserRecord, setup: &mut HomeSetup, ip: &str, fstype: &str) -> Result<u64> {
    mkdir_parents(ip, 0o755)
        .map_err(|e| log_error_errno!(e, "Failed to create parent directory of {ip}"))?;
    let t = tempfn_random(ip, Some("homework"))
        .map_err(|e| log_error_errno!(e, "Failed to derive temporary file name for {ip}"))?;
    let oflags = OFlag::O_RDWR
        | OFlag::O_CREAT
        | OFlag::O_EXCL
        | OFlag::O_CLOEXEC
        | OFlag::O_NOCTTY
        | OFlag::O_NOFOLLOW;
    let fd = open(t.as_str(), oflags, Mode::S_IRUSR | Mode::S_IWUSR)
        .map_err(|e| log_error_errno!(e, "Failed to create home image {t}"))?;
    setup.image_fd = Some(fd);
    setup.temporary_image_path = Some(t.clone());

    let attributes = FS_NOCOW_FL | FS_NOCOMP_FL;
    let flags = ChattrApplyFlags::FALLBACK_BITWISE;
    match chattr_full(setup.image_fd(), "", attributes, attributes, flags) {
        // ENOANO: some of them did not work, which was logged.
        Ok(_) | Err(Errno::ENOANO) => {}
        Err(e) => {
            let level = if errno_is_ioctl_not_supported(e) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to set file attributes on {t}, ignoring");
        }
    }

    let host_size = calculate_initial_image_size(h, setup.image_fd(), fstype)?;
    let host_size = resize_image_loop(h, setup, 0, host_size)?;
    log_info!("Allocating image file completed.");
    Ok(host_size)
}

#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
#[expect(
    clippy::too_many_lines,
    reason = "the steps in the order of upstream's function"
)]
pub fn home_create_luks(
    h: &UserRecord,
    setup: &mut HomeSetup,
    cache: &PasswordCache,
    effective_passwords: &[String],
) -> Result<UserRecord> {
    assert!(
        setup.temporary_image_path.is_none() && setup.image_fd.is_none(),
        "no image is open yet"
    );
    dlopen_fdisk(LOG_DEBUG)?;
    dlopen_cryptsetup(LOG_DEBUG)?;
    let ip = h.image_path().ok_or(Errno::EINVAL)?;

    let unsupported = Errno::EPROTONOSUPPORT;
    let mut fstype = h.file_system_type();
    if !supported_fstype(fstype) {
        return Err(log_error_synthetic!(
            unsupported,
            "Unsupported file system type: {fstype}"
        ));
    }
    let exists = mkfs_exists(fstype)
        .map_err(|e| log_error_errno!(e, "Failed to check if mkfs binary for {fstype} exists"))?;
    if !exists {
        if h.file_system_type.is_some() || fstype == "ext4" {
            return Err(log_error_synthetic!(
                unsupported,
                "mkfs binary for file system type {fstype} does not exist."
            ));
        }
        // Only the default is replaced, for minimal environments, and only by the most common one.
        log_info!(
            "Formatting tool for compiled-in default file system {fstype} not available, falling back to ext4 instead."
        );
        fstype = "ext4";
    }

    let partition_uuid = random_unless_set(h.partition_uuid);
    let luks_uuid = random_unless_set(h.luks_uuid);
    let fs_uuid = random_unless_set(h.file_system_uuid);

    if home_get_state_luks(h, setup)? {
        return Err(log_error_synthetic!(
            Errno::EEXIST,
            "Device mapper device {} already exists, refusing.",
            setup.dm_node()
        ));
    }

    let block_device = path_startswith(ip, "/dev/").is_some();
    let host_size = if block_device {
        open_block_device_for_home(h, setup, ip, fstype)?
    } else {
        create_image_file(h, setup, ip, fstype)?
    };

    let record_size = record_sector_size(h);
    // The kernel only finds the partition if the table is in units of what the device has.
    let image_sector_size = if block_device { None } else { record_size };
    let (partition_offset, partition_size) = make_partition_table(
        setup.image_fd(),
        image_sector_size,
        label(h),
        partition_uuid,
    )?;
    log_info!("Writing of partition table completed.");

    let d = if block_device {
        // A loop device on top would make discarding slow. Closing the device releases the lock, and udev gets to see
        // the partition.
        let partition_path = format!("/dev/disk/by-partuuid/{}", partition_uuid.to_uuid_string());
        setup.image_fd = None;
        let _ = wait_for_devlink(&partition_path);
        setup.image_fd = Some(open_image_file(ip)?.0);
        loop_device_open_from_path(&partition_path, OFlag::O_RDWR, libc::LOCK_EX).map_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                e,
                "Failed to open newly written partition device: {partition_path}"
            )
        })?
    } else {
        loop_device_make(
            setup.image_fd(),
            Some(OFlag::O_RDWR),
            partition_offset,
            partition_size,
            image_sector_size.unwrap_or(u32::MAX),
            0,
            libc::LOCK_EX,
        )
        .map_err(|e| {
            let t = setup.temporary_image_path.as_deref().unwrap_or_default();
            if e == Errno::ENOENT {
                log_error_synthetic!(Errno::ENOLINK, "{NO_LOOP_DEVICES}")
            } else {
                log_error_errno!(e, "Failed to set up loopback device for {t}")
            }
        })?
    };
    let node = d.node.clone();
    setup.loop_device = Some(d);
    log_info!(
        "Setting up loopback device {} completed.",
        if node.is_empty() { ip } else { &node }
    );

    let parameters = FormatParameters {
        node: &node,
        dm_name: setup.dm_name(),
        uuid: luks_uuid,
        discard: h.luks_discard() || h.luks_offline_discard(),
        // 0 leaves it to libcryptsetup.
        sector_size: record_size.unwrap_or(0),
    };
    let cd = luks_format(&parameters, cache, effective_passwords, h)?;
    setup.crypt_device = Some(cd);
    setup.undo_dm = true;

    let encrypted_size = block_get_size_by_path(setup.dm_node())
        .map_err(|e| log_error_errno!(e, "Failed to get encrypted block device size"))?;
    log_info!("Setting up LUKS device {} completed.", setup.dm_node());

    let extra_mkfs_options = mkfs_options_from_env("HOME", fstype);
    let mut flags = MakeFileSystemFlags::QUIET;
    flags.set(MakeFileSystemFlags::DISCARD, h.luks_discard());
    make_filesystem(
        setup.dm_node(),
        fstype,
        label(h),
        None,
        fs_uuid,
        flags,
        0,
        None,
        None,
        &extra_mkfs_options,
    )?;
    log_info!("Formatting file system completed.");

    home_unshare_and_mount(
        setup.dm_node(),
        fstype,
        h.luks_discard(),
        mount_flags(h),
        h.luks_extra_mount_options.as_deref(),
    )?;
    setup.undo_mount = true;

    let subdir = path_join(&[HOME_RUNTIME_WORK_DIR, label(h)]);
    btrfs_subvol_make_fallback(AT_FDCWD, &subdir, 0o700).map_err(|e| {
        log_error_errno!(e, "Failed to create user directory in mounted image file")
    })?;
    let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let root_fd = open(subdir.as_str(), oflags | OFlag::O_NOFOLLOW, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open user directory in mounted image file"))?;
    let r = home_shift_uid(root_fd.as_fd(), None, UID_NOBODY, h.uid);
    setup.root_fd = Some(root_fd);
    if let Ok(Some(mount_fd)) = r {
        // Assigning closes the old one, which would keep the volume busy.
        setup.root_fd = Some(fd_reopen(mount_fd.as_fd(), oflags).map_err(|e| {
            log_error_errno!(e, "Unable to convert mount fd into proper directory fd")
        })?);
    }

    home_populate(h, setup.root_fd())?;
    let sfs = home_sync_and_statfs(setup.root_fd())?;

    // After creation the device is referred to by a UUID, as /dev/sdb may be something else the next time.
    let disk_uuid_path =
        block_device.then(|| format!("/dev/disk/by-uuid/{}", luks_uuid.to_uuid_string()));
    let mut new_home = h
        .clone_with(L::LOAD_MASK_SECRET | L::LOG | L::PERMISSIVE)
        .map_err(|e| log_error_errno!(e, "Failed to clone record"))?;
    let cd = setup.crypt_device();
    let (cipher, cipher_mode) = (cd.cipher(), cd.cipher_mode());
    let binding = UserBinding {
        storage: Some(UserStorage::Luks),
        image_path: Some(disk_uuid_path.as_deref().unwrap_or(ip)),
        partition_uuid,
        luks_uuid,
        fs_uuid,
        luks_cipher: cipher.as_deref(),
        luks_cipher_mode: cipher_mode.as_deref(),
        luks_volume_key_size: luks_volume_key_size_convert(cd),
        file_system_type: Some(fstype),
        home_directory: None,
        uid: h.uid,
        gid: h.uid,
    };
    user_record_add_binding(&mut new_home, &binding)
        .map_err(|e| log_error_errno!(e, "Failed to add binding to record"))?;

    if h.luks_offline_discard() {
        run_fitrim(setup.root_fd())?;
    }
    setup.root_fd = None;
    home_setup_undo_mount(setup, LOG_ERR)?;
    home_setup_undo_dm(setup, LOG_ERR)?;
    setup.loop_device = None;
    if !h.luks_offline_discard() {
        run_fallocate(setup.image_fd(), None)?;
    }

    // All has to be on disk before the image gets its name.
    fsync(setup.image_fd())
        .map_err(|e| log_error_errno!(e, "Failed to synchronize image to disk"))?;
    if block_device {
        let _ = reread_partition_table_fd(setup.image_fd(), RereadPartitionTableFlags::empty());
    } else {
        let t = setup.temporary_image_path.as_deref().ok_or(Errno::EINVAL)?;
        std::fs::rename(t, ip)
            .map_err(|e| log_error_errno!(errno_of(&e), "Failed to rename image file"))?;
        setup.temporary_image_path = None;
        fsync_directory_of_file(setup.image_fd()).map_err(|e| {
            log_error_errno!(e, "Failed to synchronize directory of image file to disk")
        })?;
        log_info!("Moved image file into place.");
    }
    // This releases the lock on the device, and udev may look at it.
    setup.image_fd = None;
    if let Some(path) = &disk_uuid_path {
        let _ = wait_for_devlink(path);
    }

    log_info!("Creation completed.");
    print_size_summary(host_size, encrypted_size, &sfs);
    log_debug!(
        "GPT + LUKS2 overhead is {} (expected {GPT_LUKS2_OVERHEAD})",
        host_size.wrapping_sub(encrypted_size)
    );
    Ok(new_home)
}

/// Whether the volume is there.
pub fn home_get_state_luks(h: &UserRecord, setup: &mut HomeSetup) -> Result<bool> {
    make_dm_names(h, setup);
    match access(setup.dm_node(), AccessFlags::F_OK) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to determine whether {} exists",
            setup.dm_node()
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResizeType {
    Online,
    Offline,
}

fn resize_type(
    magic: sd_basic::filesystems::FsType,
    old_size: u64,
    new_size: u64,
) -> Result<ResizeType> {
    let refuse = |e: Errno, message: &str| Err(log_error_synthetic!(e, "{message}"));

    if [old_size, new_size]
        .iter()
        .any(|s| *s == 0 || *s == u64::MAX)
    {
        return refuse(Errno::EINVAL, "Invalid resize parameters.");
    }
    if (old_size | new_size) & 511 != 0 {
        return refuse(Errno::EINVAL, "Resize parameters not multiple of 512.");
    }
    // btrfs can grow and shrink online, XFS can only grow, and ext4 grows online but shrinks offline.
    match magic {
        BTRFS_SUPER_MAGIC if new_size < BTRFS_MINIMAL_SIZE => refuse(
            Errno::ERANGE,
            "New file system size too small for btrfs (needs to be 256M at least.",
        ),
        XFS_SUPER_MAGIC if new_size < XFS_MINIMAL_SIZE => refuse(
            Errno::ERANGE,
            "New file system size too small for xfs (needs to be 14M at least).",
        ),
        XFS_SUPER_MAGIC if new_size < old_size => refuse(
            Errno::EMSGSIZE,
            "Shrinking this type of file system is not supported.",
        ),
        EXT4_SUPER_MAGIC if new_size < EXT4_MINIMAL_SIZE => refuse(
            Errno::ERANGE,
            "New file system size too small for ext4 (needs to be 1M at least).",
        ),
        EXT4_SUPER_MAGIC if new_size < old_size => Ok(ResizeType::Offline),
        BTRFS_SUPER_MAGIC | XFS_SUPER_MAGIC | EXT4_SUPER_MAGIC => Ok(ResizeType::Online),
        _ => refuse(
            Errno::ESOCKTNOSUPPORT,
            "Resizing this type of file system is not supported.",
        ),
    }
}

fn can_resize_fs(fd: BorrowedFd<'_>, old_size: u64, new_size: u64) -> Result<ResizeType> {
    let sfs =
        xstatfsat(fd, "").map_err(|e| log_error_errno!(e, "Failed to fstatfs() file system"))?;
    resize_type(sfs.f_type, old_size, new_size)
}

fn ext4_offline_resize_fs(
    setup: &mut HomeSetup,
    new_size: u64,
    discard: bool,
    flags: MsFlags,
    extra_mount_options: Option<&str>,
) -> Result {
    let re_open = setup.root_fd.take().is_some();
    let re_mount = home_setup_undo_mount(setup, LOG_ERR)?;
    log_info!("Temporary unmounting of file system completed.");

    // resize2fs insists on that.
    run_checker(
        "(e2fsck)",
        &["e2fsck", "-fp", setup.dm_node()],
        libc::EXIT_FAILURE,
    )?;
    log_info!("Forced file system check completed.");

    // It does not take a size in bytes.
    let size_str = format!("{}s", new_size / 512);
    if let ForkResult::Child(_) = pidref_safe_fork("(e2resize)", FSCK_FORK_FLAGS | ForkFlags::WAIT)?
    {
        exec_program(
            &["resize2fs", setup.dm_node(), &size_str],
            libc::EXIT_FAILURE,
        );
    }
    log_info!("Offline file system resize completed.");

    if re_mount {
        home_mount_node(setup.dm_node(), "ext4", discard, flags, extra_mount_options)?;
        setup.undo_mount = true;
    }
    if re_open {
        let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
        let fd = open(HOME_RUNTIME_WORK_DIR, oflags, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to reopen file system"))?;
        setup.root_fd = Some(fd);
    }
    log_info!("File system mounted again.");
    Ok(())
}

/// The partition table before the change.
struct ResizePartition {
    disk_uuid: Id128,
    partitions: Vec<FdiskPartition>,
    /// Which one is ours.
    index: usize,
}

/// `None` if there is no partition table.
#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
fn prepare_resize_partition(
    fd: BorrowedFd<'_>,
    partition_offset: u64,
    old_partition_size: u64,
) -> Result<Option<ResizePartition>> {
    assert!(
        (partition_offset | old_partition_size) & 511 == 0,
        "partitions consist of whole sectors"
    );
    if partition_offset == 0 {
        log_debug!("Not rewriting partition table, operating on naked device.");
        return Ok(None);
    }

    let c = FdiskContext::new_at(fd, None, false, None)
        .map_err(|e| log_error_errno!(e, "Failed to open device"))?;
    if !c.is_labeltype(FDISK_DISKLABEL_GPT) {
        return Err(log_error_synthetic!(
            Errno::ENOMEDIUM,
            "Disk has no GPT partition table."
        ));
    }
    let disk_uuid = c
        .get_disklabel_id()
        .map_err(|e| log_error_errno!(e, "Failed to acquire disk UUID"))?;
    let partitions = c
        .get_partitions()
        .map_err(|e| log_error_errno!(e, "Failed to acquire partition table"))?
        .into_iter()
        .collect::<Result<Vec<_>>>()
        .map_err(|_e| log_error_synthetic!(Errno::EIO, "Failed to read partition metadata."))?;

    let sector_size = c.get_sector_size();
    let mut found = None;
    for (i, p) in partitions.iter().enumerate() {
        if !p.is_used() {
            continue;
        }
        if !p.has_start() || !p.has_size() || !p.has_end() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Found partition without a size."
            ));
        }
        if p.get_start() == partition_offset / sector_size
            && p.get_size() == old_partition_size / sector_size
        {
            if found.is_some() {
                return Err(log_error_synthetic!(
                    Errno::ENOTUNIQ,
                    "Partition found twice, refusing."
                ));
            }
            found = Some(i);
        } else if p.get_end() > partition_offset / sector_size {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Can't extend, not last partition in image."
            ));
        }
    }
    let index = found.ok_or_else(|| {
        log_error_synthetic!(
            Errno::ENOPKG,
            "Failed to find matching partition to resize."
        )
    })?;
    Ok(Some(ResizePartition {
        disk_uuid,
        partitions,
        index,
    }))
}

fn get_maximum_partition_size(fd: BorrowedFd<'_>, p: &FdiskPartition) -> Result<u64> {
    let c = FdiskContext::new_at(fd, None, true, None)
        .map_err(|e| log_error_errno!(e, "Failed to create fdisk context"))?;
    let sector_size = c.get_sector_size();
    let start = p.get_start() * sector_size;
    let end = disk_size_round_down((c.get_last_lba() + 1) * sector_size);
    if start > end {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "Last LBA is before partition start."
        ));
    }
    Ok(disk_size_round_down(end - start))
}

/// Writes the partition table with the new size. Returns false if there is none.
fn apply_resize_partition(
    fd: BorrowedFd<'_>,
    table: Option<&ResizePartition>,
    new_partition_size: u64,
) -> Result<bool> {
    let Some(table) = table else { return Ok(false) };
    let (ssz, _) = probe_sector_size(fd)
        .map_err(|e| log_error_errno!(e, "Failed to determine current sector size"))?;
    let c = FdiskContext::new_at(fd, None, false, Some(ssz))
        .map_err(|e| log_error_errno!(e, "Failed to open device"))?;

    let p = &table.partitions[table.index];
    p.size_explicit(true)
        .map_err(|e| log_error_errno!(e, "Failed to enable explicit partition size"))?;
    p.set_size(new_partition_size / u64::from(ssz))
        .map_err(|e| log_error_errno!(e, "Failed to change partition size"))?;
    c.create_disklabel("gpt")
        .map_err(|e| log_error_errno!(e, "Failed to create GPT disk label"))?;
    // fdisk_apply_table() does the same.
    for p in table.partitions.iter().filter(|p| p.has_start()) {
        c.add_partition(p)
            .map_err(|e| log_error_errno!(e, "Failed to apply partition table"))?;
    }
    c.set_disklabel_id(table.disk_uuid)
        .map_err(|e| log_error_errno!(e, "Failed to change disklabel ID"))?;
    c.write_disklabel()
        .map_err(|e| log_error_errno!(e, "Failed to write disk label"))?;
    Ok(true)
}

/// How far the file system can probably be shrunk.
fn get_smallest_fs_size(fd: BorrowedFd<'_>) -> Result<u64> {
    // Without that the numbers are not right.
    syncfs(fd).map_err(|e| log_error_errno!(e, "Failed to synchronize home file system"))?;
    let sfs = xstatfsat(fd, "")
        .map_err(|e| log_error_errno!(e, "Failed to statfs() home file system"))?;
    smallest_fs_size(&sfs)
}

fn smallest_fs_size(sfs: &libc::statfs) -> Result<u64> {
    let Some(minsz) = minimal_size_by_fs_magic(FsType(sfs.f_type)) else {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Don't know minimum file system size of file system type '{}' of home directory.",
            fs_type_to_string(sfs.f_type).unwrap_or("(null)")
        ));
    };
    let used = sfs.f_blocks.checked_sub(sfs.f_bfree).ok_or_else(|| {
        log_error_synthetic!(
            Errno::EINVAL,
            "Detected amount of free blocks is greater than the total amount of file system blocks. Refusing."
        )
    })?;
    let needed = used
        .checked_mul(sfs.f_bsize as u64)
        .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "File system size out of range."))?;
    Ok(disk_size_round_up(
        needed
            .saturating_add(HOME_MIN_FREE)
            .max(minsz.max(USER_DISK_SIZE_MIN)),
    ))
}

/// How large the image file can get.
fn get_largest_image_size(fd: BorrowedFd<'_>, st: &FileStat) -> Result<u64> {
    stat_verify_regular(st)
        .map_err(|e| log_error_errno!(e, "Image file is not a regular file, refusing"))?;
    syncfs(fd)
        .map_err(|e| log_error_errno!(e, "Failed to synchronize file system backing image file"))?;
    let sfs =
        xstatfsat(fd, "").map_err(|e| log_error_errno!(e, "Failed to statfs() image file"))?;
    let used = st.st_blocks as u64 * 512;
    let avail = (sfs.f_bsize as u64).wrapping_mul(sfs.f_bavail);
    Ok(disk_size_round_down(
        avail.saturating_add(used).min(USER_DISK_SIZE_MAX),
    ))
}

/// Between two sizes, of which one works and the other does not, the one in the middle to try next. `None` if there is
/// nothing to gain anymore.
fn bisect(lower_boundary: u64, upper_boundary: u64, verb: &str) -> Option<u64> {
    if lower_boundary >= upper_boundary {
        log_debug!("Image can't be {verb} further (range to try is empty).");
        return None;
    }
    let size = disk_size_round_down(lower_boundary + (upper_boundary - lower_boundary) / 2);
    if size <= lower_boundary || size >= upper_boundary {
        log_debug!("Image can't be {verb} further (remaining range to try too small).");
        return None;
    }
    Some(size)
}

/// Resizes the file system. When shrinking the result may be larger than wanted, as near to that as possible.
fn resize_fs_loop(
    h: &UserRecord,
    setup: &mut HomeSetup,
    resize_type: ResizeType,
    old_fs_size: u64,
    new_fs_size: u64,
) -> Result<u64> {
    let mut current_fs_size = old_fs_size;
    let (mut lower_boundary, mut upper_boundary) = (new_fs_size, old_fs_size);
    let mut try_fs_size = new_fs_size;
    let mut n_iterations = 0;
    loop {
        n_iterations += 1;
        let worked = if resize_type == ResizeType::Online {
            match resize_fs(setup.root_fd(), try_fs_size) {
                Err(e) if !errno_is_disk_space(e) || new_fs_size > old_fs_size => {
                    return Err(log_error_errno!(e, "Failed to resize file system"));
                }
                Err(e) => {
                    log_full_errno_field!(
                        LOG_DEBUG,
                        e,
                        "Shrinking from {} to {} didn't work, not enough space for contained data.",
                        format_bytes(current_fs_size),
                        format_bytes(try_fs_size)
                    );
                    false
                }
                Ok(_) => {
                    log_debug!(
                        "Successfully resized from {} to {}.",
                        format_bytes(current_fs_size),
                        format_bytes(try_fs_size)
                    );
                    true
                }
            }
        } else {
            // There is only one attempt, as each would run several programs.
            let extra = h.luks_extra_mount_options.as_deref();
            ext4_offline_resize_fs(setup, try_fs_size, h.luks_discard(), mount_flags(h), extra)?;
            true
        };
        if worked {
            current_fs_size = try_fs_size;
        }
        if new_fs_size > old_fs_size {
            break;
        }
        if worked {
            upper_boundary = upper_boundary.min(try_fs_size);
        } else {
            lower_boundary = lower_boundary.max(try_fs_size);
        }
        match bisect(lower_boundary, upper_boundary, "shrunk") {
            Some(size) => try_fs_size = size,
            None => break,
        }
    }
    log_debug!("Bisection loop completed after {n_iterations} iterations.");
    Ok(current_fs_size)
}

/// Resizes the image file. When growing the result may be smaller than wanted, as near to that as possible.
fn resize_image_loop(
    h: &UserRecord,
    setup: &HomeSetup,
    old_image_size: u64,
    new_image_size: u64,
) -> Result<u64> {
    let mut current_image_size = old_image_size;
    let (mut lower_boundary, mut upper_boundary) = (old_image_size, new_image_size);
    let mut try_image_size = new_image_size;
    let mut n_iterations = 0;
    loop {
        n_iterations += 1;
        let worked = match home_truncate(h, setup.image_fd(), try_image_size) {
            Err(e) if !errno_is_disk_space(e) || new_image_size < old_image_size => return Err(e),
            Err(e) => {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "Growing from {} to {} didn't work, not enough space on backing disk.",
                    format_bytes(current_image_size),
                    format_bytes(try_image_size)
                );
                false
            }
            Ok(true) => {
                log_debug!(
                    "Resizing from {} to {} via allocation worked successfully.",
                    format_bytes(current_image_size),
                    format_bytes(try_image_size)
                );
                current_image_size = try_image_size;
                true
            }
            Ok(false) => {
                log_debug!(
                    "Resizing from {} to {} via truncation worked successfully.",
                    format_bytes(old_image_size),
                    format_bytes(try_image_size)
                );
                current_image_size = try_image_size;
                break;
            }
        };
        if new_image_size < old_image_size {
            break;
        }
        if worked {
            lower_boundary = lower_boundary.max(try_image_size);
        } else {
            upper_boundary = upper_boundary.min(try_image_size);
        }
        match bisect(lower_boundary, upper_boundary, "grown") {
            Some(size) => try_image_size = size,
            None => break,
        }
    }
    log_debug!("Bisection loop completed after {n_iterations} iterations.");
    Ok(current_image_size)
}

fn refresh_loop_size(setup: &HomeSetup, new_partition_size: u64) -> Result {
    let d = setup.loop_device();
    match loop_device_refresh_size(d, u64::MAX, new_partition_size) {
        Ok(()) => log_info!("Refreshing loop device size completed."),
        Err(e @ Errno::ENOTTY) => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "Device is not a loopback device, not refreshing size."
            );
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to refresh loopback device size"
            ));
        }
    }
    Ok(())
}

/// The disk that the partition is on, if `ip` is one.
fn open_whole_disk(st: &FileStat, ip: &str) -> Result<Option<(OwnedFd, String)>> {
    let parent = block_get_whole_disk(st.st_rdev)
        .map_err(|e| log_error_errno!(e, "Failed to acquire whole block device for {ip}"))?;
    if parent == st.st_rdev {
        log_info!("Operating on whole block device {ip}.");
        return Ok(None);
    }
    log_info!("Operating on partition device {ip}, using parent device.");
    let oflags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NONBLOCK;
    device_open_from_devnum(libc::S_IFBLK, parent, oflags)
        .map(Some)
        .map_err(|e| log_error_errno!(e, "Failed to open whole block device for {ip}"))
}

/// Resizes image, partition, volume and file system, from the outside in when growing, and the other way round when
/// shrinking. `None` if there is nothing to do.
#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
#[expect(
    clippy::too_many_lines,
    reason = "the steps in the order of upstream's function"
)]
pub fn home_resize_luks(
    h: &UserRecord,
    flags: HomeSetupFlags,
    setup: &mut HomeSetup,
    cache: &mut PasswordCache,
) -> Result<Option<UserRecord>> {
    use HomeSetupFlags as F;

    dlopen_fdisk(LOG_DEBUG)?;
    dlopen_cryptsetup(LOG_DEBUG)?;
    let sync_identities = !flags.contains(F::RESIZE_DONT_SYNC_IDENTITIES);
    let minimize = flags.contains(F::RESIZE_MINIMIZE);
    let ip = h.image_path().ok_or(Errno::EINVAL)?.to_owned();

    let mut st = match &setup.image_fd {
        Some(fd) => fstat(fd).map_err(|e| log_error_errno!(e, "Failed to stat image file {ip}"))?,
        None => {
            let (fd, st) = open_image_file(&ip)?;
            setup.image_fd = Some(fd);
            st
        }
    };

    // What is resized is the image file as a whole, but on a block device the partition.
    let regular = is_regular(&st);
    let mut whole_disk = None;
    let mut intention = Ordering::Equal;
    let (old_image_size, mut new_image_size);
    if is_block(&st) {
        whole_disk = open_whole_disk(&st, &ip)?;
        let image_fd = whole_disk
            .as_ref()
            .map_or(setup.image_fd(), |(fd, _)| fd.as_fd());
        if let Some((fd, path)) = &whole_disk {
            st = fstat(fd)
                .map_err(|e| log_error_errno!(e, "Failed to stat whole block device {path}"))?;
        }
        old_image_size = blockdev_get_device_size(image_fd).map_err(|e| {
            log_error_errno!(e, "Failed to determine size of original block device")
        })?;
        // Keeps udev from reading what is not finished.
        flock(image_fd, libc::LOCK_EX)
            .map_err(|e| log_error_errno!(e, "Failed to lock block device {ip}"))?;
        new_image_size = old_image_size;
    } else {
        stat_verify_regular(&st).map_err(|e| {
            log_error_errno!(e, "Image {ip} is not a block device nor regular file")
        })?;
        old_image_size = st.st_size as u64;
        if minimize {
            new_image_size = 0;
            intention = Ordering::Less;
        } else {
            new_image_size = disk_size_round_down(h.disk_size);
            if old_image_size >= new_image_size && old_image_size <= h.disk_size {
                log_info!("Image size already matching, skipping operation.");
                return Ok(None);
            }
            intention = new_image_size.cmp(&old_image_size);
        }
    }

    let force_image_path = whole_disk.as_ref().map(|(_, path)| path.as_str());
    let header_home = home_setup_luks(h, flags, force_image_path, setup, cache, sync_identities)?;
    let mut loaded = if sync_identities {
        let mode = UserReconcileMode::RequireNewerOrEqual;
        Some(home_load_embedded_identity(
            h,
            setup.root_fd(),
            header_home.as_ref(),
            mode,
            cache,
        )?)
    } else {
        None
    };
    home_maybe_shift_uid(h, flags, setup)?;

    let (partition_offset, partition_size) = (setup.partition_offset, setup.partition_size);
    log_info!("offset = {partition_offset}, size = {partition_size}, image = {old_image_size}");
    if partition_offset
        .checked_add(partition_size)
        .is_none_or(|end| end > old_image_size)
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Old partition doesn't fit in backing storage, refusing."
        ));
    }

    let whole_disk = whole_disk.map(|(fd, _)| fd);
    let image_fd = |setup: &HomeSetup| -> Result<OwnedFd> {
        // The descriptors share the lock.
        let fd = whole_disk
            .as_ref()
            .map_or(setup.image_fd(), |fd| fd.as_fd());
        fd.try_clone_to_owned().map_err(|e| errno_of(&e))
    };
    let table =
        prepare_resize_partition(image_fd(setup)?.as_fd(), partition_offset, partition_size)?;

    let mut new_partition_size;
    if regular {
        let partition_table_extra = old_image_size - partition_size;
        let largest_size = get_largest_image_size(setup.image_fd(), &st)?;
        new_image_size = new_image_size.min(largest_size).max(partition_table_extra);
        new_partition_size = disk_size_round_down(new_image_size - partition_table_extra);
    } else if minimize {
        new_partition_size = 0;
        intention = Ordering::Less;
    } else {
        new_partition_size = match &table {
            Some(t) if h.disk_size == u64::MAX => {
                get_maximum_partition_size(image_fd(setup)?.as_fd(), &t.partitions[t.index])?
            }
            _ => disk_size_round_down(h.disk_size),
        };
        if partition_size >= new_partition_size && partition_size <= h.disk_size {
            log_info!("Partition size already matching, skipping operation.");
            return Ok(None);
        }
        intention = new_partition_size.cmp(&partition_size);
    }
    if partition_offset
        .checked_add(new_partition_size)
        .is_none_or(|end| end > new_image_size)
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "New partition doesn't fit into backing storage, refusing."
        ));
    }

    let Some(crypto_offset_bytes) = setup.crypt_device().data_offset().checked_mul(512) else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "LUKS2 data offset out of range, refusing."
        ));
    };
    if partition_size <= crypto_offset_bytes {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Weird, old crypto payload offset doesn't actually fit in partition size?"
        ));
    }
    // At least the LUKS header has to fit in, and what is in the file system.
    if new_partition_size <= crypto_offset_bytes {
        let add = disk_size_round_up(crypto_offset_bytes) - new_partition_size;
        new_partition_size += add;
        if regular {
            new_image_size += add;
        }
    }
    let old_fs_size = partition_size - crypto_offset_bytes;
    let mut new_fs_size = disk_size_round_down(new_partition_size - crypto_offset_bytes);
    let smallest_fs_size = get_smallest_fs_size(setup.root_fd())?;
    if new_fs_size < smallest_fs_size {
        let add = disk_size_round_up(smallest_fs_size) - new_fs_size;
        new_fs_size += add;
        new_partition_size += add;
        if regular {
            new_image_size += add;
        }
    }

    let skip = |message: &str| {
        log_info!("{message}, skipping operation.");
        Ok(None)
    };
    if new_fs_size == old_fs_size {
        return skip("New file system size identical to old file system size");
    }
    if flags.contains(F::RESIZE_DONT_GROW) && new_fs_size > old_fs_size {
        return skip("New file system size would be larger than old, but shrinking requested");
    }
    if flags.contains(F::RESIZE_DONT_SHRINK) && new_fs_size < old_fs_size {
        return skip("New file system size would be smaller than old, but growing requested");
    }
    if new_fs_size.cmp(&old_fs_size) != intention {
        return skip(if intention == Ordering::Less {
            "Shrink operation would enlarge file system"
        } else {
            "Grow operation would shrink file system"
        });
    }

    let resize_type = can_resize_fs(setup.root_fd(), old_fs_size, new_fs_size)?;
    if resize_type == ResizeType::Offline && flags.contains(F::ALREADY_ACTIVATED) {
        return Err(log_error_synthetic!(
            Errno::ETXTBSY,
            "File systems of this type can only be resized offline, but is currently online."
        ));
    }
    let arrow = glyph(Glyph::ArrowRight);
    log_info!(
        "Ready to resize image size {} {arrow} {}, partition size {} {arrow} {}, file system size {} {arrow} {}.",
        format_bytes(old_image_size),
        format_bytes(new_image_size),
        format_bytes(partition_size),
        format_bytes(new_partition_size),
        format_bytes(old_fs_size),
        format_bytes(new_fs_size)
    );

    let store_identity = |setup: &HomeSetup| -> Result {
        if let Some(l) = &loaded {
            home_store_embedded_identity(&l.new_home, setup.root_fd(), Some(&l.embedded_home))?;
            home_reconcile_blob_dirs(&l.new_home, setup.root_fd(), l.reconciled)?;
        }
        Ok(())
    };
    if new_fs_size > old_fs_size {
        if regular {
            let resized_image_size = resize_image_loop(h, setup, old_image_size, new_image_size)?;
            if resized_image_size == old_image_size {
                log_info!("Couldn't change image size.");
                return Ok(None);
            }
            assert!(
                resized_image_size > old_image_size,
                "an image that is to grow does not shrink"
            );
            log_info!(
                "Growing of image file from {} to {} completed.",
                format_bytes(old_image_size),
                format_bytes(resized_image_size)
            );
            // If it did not get as large as wanted, neither do the others.
            let sub = new_image_size.saturating_sub(resized_image_size);
            new_partition_size -= sub;
            new_fs_size -= sub;
            new_image_size = resized_image_size;
        }
        refresh_loop_size(setup, new_partition_size)?;
        let image_fd = image_fd(setup)?;
        if apply_resize_partition(image_fd.as_fd(), table.as_ref(), new_partition_size)? {
            log_info!("Growing of partition completed.");
        }
        if !regular {
            let _ = reread_partition_table_fd(image_fd.as_fd(), RereadPartitionTableFlags::empty());
        }
        setup
            .crypt_device()
            .resize(setup.dm_name(), new_fs_size / 512)
            .map_err(|e| log_error_errno!(e, "Failed to grow LUKS device"))?;
        log_info!("LUKS device growing completed.");
    } else {
        store_identity(setup)?;
        if regular {
            if h.luks_discard() {
                // Shrinking takes less space on disk then.
                let _ = run_fitrim(setup.root_fd());
            } else {
                // Otherwise there might be no space left in the middle of it.
                run_fallocate(setup.image_fd(), Some(&st))?;
            }
        }
    }

    let resized_fs_size = resize_fs_loop(h, setup, resize_type, old_fs_size, new_fs_size)?;
    if resized_fs_size == old_fs_size {
        log_info!("Couldn't change file system size.");
        return Ok(None);
    }
    log_info!(
        "File system resizing from {} to {} completed.",
        format_bytes(old_fs_size),
        format_bytes(resized_fs_size)
    );
    if resized_fs_size > new_fs_size {
        let add = resized_fs_size - new_fs_size;
        new_partition_size += add;
        if regular {
            new_image_size += add;
        }
    }
    let new_fs_size = resized_fs_size;
    home_sync_and_statfs(setup.root_fd())?;

    if new_fs_size < old_fs_size {
        setup
            .crypt_device()
            .resize(setup.dm_name(), new_fs_size / 512)
            .map_err(|e| log_error_errno!(e, "Failed to shrink LUKS device"))?;
        log_info!("LUKS device shrinking completed.");
        refresh_loop_size(setup, new_partition_size)?;
        let image_fd = image_fd(setup)?;
        if regular {
            ftruncate(&image_fd, new_image_size as i64)
                .map_err(|e| log_error_errno!(e, "Failed to shrink image file {ip}"))?;
            log_info!("Shrinking of image file completed.");
        }
        if apply_resize_partition(image_fd.as_fd(), table.as_ref(), new_partition_size)? {
            log_info!("Shrinking of partition completed.");
        }
        if !regular {
            let _ = reread_partition_table_fd(image_fd.as_fd(), RereadPartitionTableFlags::empty());
        }
    } else {
        store_identity(setup)?;
    }

    if let Some(l) = &mut loaded {
        home_store_header_identity_luks(&l.new_home, setup, header_home.as_ref())?;
        home_extend_embedded_identity(&mut l.new_home, h, setup)?;
    }
    if h.luks_discard() {
        let _ = run_fitrim(setup.root_fd());
    }
    let sfs = home_sync_and_statfs(setup.root_fd())?;
    if !flags.contains(F::RESIZE_DONT_UNDO) {
        home_setup_done(setup)?;
    }

    log_info!("Resizing completed.");
    print_size_summary(new_image_size, new_fs_size, &sfs);
    Ok(loaded.map(|l| l.new_home))
}

pub fn home_passwd_luks(
    h: &UserRecord,
    setup: &HomeSetup,
    cache: &PasswordCache,
    effective_passwords: &[String],
) -> Result {
    dlopen_cryptsetup(LOG_DEBUG)?;
    let cd = setup.crypt_device();
    let invalid = |message: &str| log_error_synthetic!(Errno::EINVAL, "{message}");
    let kind: &CStr = cd
        .header_type()
        .ok_or_else(|| invalid("Failed to determine crypto device type."))?;
    let max_key_slots = cd.keyslot_max(kind);
    if max_key_slots <= 0 {
        return Err(invalid("Failed to determine number of key slots."));
    }
    cd.volume_key_size()
        .map_err(|_e| invalid("Failed to determine volume key size."))?;
    let volume_key = luks_get_volume_key(h, cd, cache).map_err(|e| match e {
        Errno::ENOKEY => {
            log_error_synthetic!(
                e,
                "Failed to unlock LUKS superblock with supplied passwords."
            )
        }
        _ => log_error_errno!(e, "Failed to unlock LUKS superblock"),
    })?;

    let mut n_occupied = 0;
    for i in 0..max_key_slots {
        match cd.keyslot_status(i) {
            CRYPT_SLOT_INACTIVE => {}
            CRYPT_SLOT_ACTIVE | CRYPT_SLOT_ACTIVE_LAST | CRYPT_SLOT_UNBOUND => n_occupied += 1,
            _ => {
                return Err(log_error_synthetic!(
                    Errno::EIO,
                    "Failed to determine state of LUKS key slot {i}."
                ));
            }
        }
    }
    let n_available = (max_key_slots - n_occupied) as usize;
    if effective_passwords.len() > n_available {
        return Err(log_error_synthetic!(
            Errno::ENOSPC,
            "Not enough free LUKS key slots ({} required, {n_available} available).",
            effective_passwords.len()
        ));
    }

    // All new passwords go into free slots first, and only then the old slots are destroyed. The other way round the user
    // would be locked out for good if adding fails, for example because argon2 needs more memory than there is.
    let mut new_slots = Vec::new();
    let mut add = || {
        for p in effective_passwords {
            let pbkdf = if password_cache_contains(cache, p) {
                log_debug!("Using minimal PBKDF for new key slot.");
                build_minimal_pbkdf(h)
            } else {
                log_debug!("Using good PBKDF for new key slot.");
                build_good_pbkdf(h)
            };
            cd.set_pbkdf_type(&pbkdf)
                .map_err(|e| log_error_errno!(e, "Failed to tweak PBKDF for new key slot"))?;
            let slot = cd
                .keyslot_add_by_volume_key(CRYPT_ANY_SLOT, &volume_key, p.as_bytes())
                .map_err(|e| log_error_errno!(e, "Failed to set up LUKS password"))?;
            new_slots.push(slot);
            log_info!("Added LUKS key slot {slot}.");
        }
        Ok(())
    };
    let r: Result = add();
    if r.is_err() {
        for slot in new_slots {
            let _ = cd.keyslot_destroy(slot);
        }
        return r;
    }

    for i in (0..max_key_slots).filter(|i| !new_slots.contains(i)) {
        match cd.keyslot_destroy(i) {
            Ok(()) => log_info!("Destroyed LUKS key slot {i}."),
            // It is empty.
            Err(Errno::ENOENT | Errno::EINVAL) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to destroy LUKS password")),
        }
    }
    Ok(())
}

pub fn home_lock_luks(h: &UserRecord, setup: &mut HomeSetup) -> Result {
    acquire_open_luks_device(h, setup, false)?;
    log_info!("Discovered used LUKS device {}.", setup.dm_node());

    let p = h.home_directory();
    syncfs_path(AT_FDCWD, p)
        .map_err(|e| log_error_errno!(e, "Failed to synchronize file system {p}"))?;
    log_info!("File system synchronized.");

    // The device mapper freezes the file system by itself.
    setup.crypt_device().suspend(setup.dm_name()).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to suspend cryptsetup device: {}",
            setup.dm_node()
        )
    })?;
    log_info!("LUKS device suspended.");
    Ok(())
}

pub fn home_unlock_luks(h: &UserRecord, setup: &mut HomeSetup, cache: &PasswordCache) -> Result {
    acquire_open_luks_device(h, setup, false)?;
    log_info!("Discovered used LUKS device {}.", setup.dm_node());

    let cd = setup.crypt_device();
    volume_key_size(cd)?;
    let (vk, mut key_serial) =
        luks_get_volume_key_and_upload(h, cd, cache).map_err(log_unlock_failure)?;
    cd.resume_by_volume_key(setup.dm_name(), &vk)
        .map_err(|e| log_error_errno!(e, "Failed to resume LUKS superblock"))?;
    key_serial.leak();
    log_info!("LUKS device resumed.");
    Ok(())
}

fn device_is_gone(setup: &HomeSetup) -> Result<bool> {
    let Some(dm_node) = &setup.dm_node else {
        return Ok(true);
    };
    let st = match stat(dm_node.as_str()) {
        Err(Errno::ENOENT) => return Ok(true),
        r => r.map_err(|e| log_error_errno!(e, "Failed to stat block device node {dm_node}"))?,
    };
    match Device::new_from_stat_rdev(&st) {
        Err(Errno::ENODEV) => Ok(true),
        r => r.map(|_| false).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to allocate device object from block device node {dm_node}"
            )
        }),
    }
}

/// Our volumes are removed by the kernel as soon as nobody uses them. If that happens before we ask for it, or meanwhile,
/// there is no call that waits until it is done. So we wait for the uevent, and only go on once the device is really gone.
/// Then "homectl deactivate foo && homectl activate foo" works, and all data is on disk.
pub fn wait_for_block_device_gone(setup: &HomeSetup, timeout_usec: Usec) -> Result {
    if setup.dm_name.is_none() {
        return Ok(());
    }
    let dm_node = setup.dm_node();
    log_debug!("Waiting until {dm_node} disappears.");

    let mut m = DeviceMonitor::new()
        .map_err(|e| log_error_errno!(e, "Failed to allocate device monitor"))?;
    m.filter_add_match_subsystem_devtype("block", Some("disk"));
    m.start()
        .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))?;

    if device_is_gone(setup)? {
        log_debug!("{dm_node} has already disappeared before entering wait loop.");
        return Ok(());
    }
    let until = if timeout_usec == USEC_INFINITY {
        USEC_INFINITY
    } else {
        usec_add(now(libc::CLOCK_MONOTONIC), timeout_usec)
    };
    loop {
        let n = now(libc::CLOCK_MONOTONIC);
        if n >= until {
            break;
        }
        let w = if until == USEC_INFINITY {
            USEC_INFINITY
        } else {
            until - n
        };
        match fd_wait_for_event(m.fd(), libc::POLLIN, w) {
            Ok(0) => break,
            Err(e) if errno_is_transient(e) => continue,
            r => r.map_err(|e| log_error_errno!(e, "Failed to run event loop"))?,
        };
        // Which device it is does not matter, the node is what counts.
        if let Ok(Some(device)) = m.receive()
            && device.is_for_action(DeviceAction::Remove)
            && device_is_gone(setup)?
        {
            break;
        }
    }
    if !device_is_gone(setup)? {
        return Err(log_error_synthetic!(
            Errno::EBUSY,
            "Device {dm_node} still around."
        ));
    }
    log_debug!("Successfully waited until device {dm_node} disappeared.");
    Ok(())
}

pub fn home_auto_shrink_luks(
    h: &UserRecord,
    setup: &mut HomeSetup,
    cache: &mut PasswordCache,
) -> Result {
    if h.auto_resize_mode() != AutoResizeMode::ShrinkAndGrow {
        return Ok(());
    }
    let sfs = xstatfsat(setup.root_fd(), "")
        .map_err(|e| log_error_errno!(e, "Failed to statfs home directory"))?;
    if !fs_can_online_shrink_and_grow(FsType(sfs.f_type)) {
        log_debug!(
            "Not auto-shrinking file system, since selected file system cannot do both online shrink and grow."
        );
        return Ok(());
    }
    let flags = HomeSetupFlags::ALREADY_ACTIVATED
        | HomeSetupFlags::RESIZE_DONT_SYNC_IDENTITIES
        | HomeSetupFlags::RESIZE_MINIMIZE
        | HomeSetupFlags::RESIZE_DONT_GROW
        | HomeSetupFlags::RESIZE_DONT_UNDO;
    home_resize_luks(h, flags, setup, cache).map(drop)
}

/// The size as records have it, `u64::MAX` if it is not known.
pub fn luks_volume_key_size_convert(cd: &CryptDevice) -> u64 {
    cd.volume_key_size().map_or(u64::MAX, |k| k as u64)
}

#[cfg(test)]
#[path = "tests/homework_luks.rs"]
mod tests;
