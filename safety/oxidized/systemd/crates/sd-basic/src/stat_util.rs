use crate::chase::ChaseFlags;
use crate::fd_util::{AT_FDCWD, XAT_FDROOT, is_fdcwd, is_fdroot, resolve_xat_fdroot};
use crate::filesystems::{FilesystemGroup, FsType, PROC_SUPER_MAGIC, fs_in_group};
use crate::fs_util::{access_fd, at_flags_normalize_follow, xopenat};
use crate::log::{LOG_DEBUG, log_enabled};
use crate::mountpoint_util::{
    MountId, is_name_to_handle_at_fatal_error, name_to_handle_at_try_fid,
};
use crate::path_util::{
    dot_or_dot_dot, empty_or_root, hidden_or_backup_file, path_equal, path_startswith,
};
use crate::string_util::empty_to_na;
use crate::time::{Nsec, Usec, timespec_load, timespec_load_nsec};
use crate::{Errno, Result};
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::{Mode, fstatat};
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

pub use nix::sys::stat::FileStat;

pub const MODE_INVALID: libc::mode_t = libc::mode_t::MAX;

fn is_special_fd(fd: BorrowedFd) -> bool {
    is_fdcwd(fd) || is_fdroot(fd)
}

fn file_type(mode: libc::mode_t) -> libc::mode_t {
    mode & libc::S_IFMT
}

/// Refuses directories and symlinks with an error each, and other types with the one given.
fn mode_verify(mode: libc::mode_t, types: &[libc::mode_t], other: Errno) -> Result {
    match file_type(mode) {
        t if types.contains(&t) => Ok(()),
        libc::S_IFDIR => Err(Errno::EISDIR),
        libc::S_IFLNK => Err(Errno::ELOOP),
        _ => Err(other),
    }
}

fn mode_verify_directory(mode: libc::mode_t) -> Result {
    match file_type(mode) {
        libc::S_IFLNK => Err(Errno::ELOOP),
        libc::S_IFDIR => Ok(()),
        _ => Err(Errno::ENOTDIR),
    }
}

pub fn stat_verify_regular(st: &FileStat) -> Result {
    mode_verify(st.st_mode, &[libc::S_IFREG], Errno::EBADFD)
}

pub fn stat_verify_directory(st: &FileStat) -> Result {
    mode_verify_directory(st.st_mode)
}

pub fn stat_verify_symlink(st: &FileStat) -> Result {
    match file_type(st.st_mode) {
        libc::S_IFDIR => Err(Errno::EISDIR),
        libc::S_IFLNK => Ok(()),
        _ => Err(Errno::ENOLINK),
    }
}

pub fn stat_verify_socket(st: &FileStat) -> Result {
    mode_verify(st.st_mode, &[libc::S_IFSOCK], Errno::ENOTSOCK)
}

pub fn stat_verify_block(st: &FileStat) -> Result {
    mode_verify(st.st_mode, &[libc::S_IFBLK], Errno::ENOTBLK)
}

pub fn stat_verify_char(st: &FileStat) -> Result {
    mode_verify(st.st_mode, &[libc::S_IFCHR], Errno::EBADFD)
}

pub fn stat_verify_device_node(st: &FileStat) -> Result {
    mode_verify(st.st_mode, &[libc::S_IFBLK, libc::S_IFCHR], Errno::ENOTTY)
}

pub fn stat_verify_regular_or_block(st: &FileStat) -> Result {
    mode_verify(st.st_mode, &[libc::S_IFREG, libc::S_IFBLK], Errno::EBADFD)
}

/// `EIDRM` if the inode has no name anymore.
pub fn stat_verify_linked(st: &FileStat) -> Result {
    if st.st_nlink > 0 {
        Ok(())
    } else {
        Err(Errno::EIDRM)
    }
}

fn statx_mode(stx: &libc::statx) -> Result<libc::mode_t> {
    if stx.stx_mask & libc::STATX_TYPE == 0 {
        Err(Errno::ENODATA)
    } else {
        Ok(stx.stx_mode.into())
    }
}

pub fn statx_verify_regular(stx: &libc::statx) -> Result {
    mode_verify(statx_mode(stx)?, &[libc::S_IFREG], Errno::EBADFD)
}

pub fn statx_verify_directory(stx: &libc::statx) -> Result {
    mode_verify_directory(statx_mode(stx)?)
}

pub fn statx_verify_socket(stx: &libc::statx) -> Result {
    mode_verify(stx.stx_mode.into(), &[libc::S_IFSOCK], Errno::ENOTSOCK)
}

/// `fstatat()` that takes `XAT_FDROOT`, and without a path is about the descriptor itself.
pub fn xfstatat(fd: BorrowedFd, path: &str, follow: bool) -> Result<FileStat> {
    let (fd, path) = resolve_xat_fdroot(fd, path);
    let mut flags = AtFlags::empty();
    flags.set(AtFlags::AT_EMPTY_PATH, path.is_empty());
    flags.set(AtFlags::AT_SYMLINK_NOFOLLOW, !follow);
    fstatat(fd, path.as_str(), flags)
}

fn fd_verify(fd: BorrowedFd, verify: fn(&FileStat) -> Result) -> Result {
    if is_special_fd(fd) {
        return Err(Errno::EISDIR);
    }
    verify(&xfstatat(fd, "", false)?)
}

pub fn verify_regular_at(fd: BorrowedFd, path: &str, follow: bool) -> Result {
    stat_verify_regular(&xfstatat(fd, path, follow)?)
}

pub fn fd_verify_regular(fd: BorrowedFd) -> Result {
    fd_verify(fd, stat_verify_regular)
}

pub fn fd_verify_directory(fd: BorrowedFd) -> Result {
    if is_special_fd(fd) {
        Ok(())
    } else {
        stat_verify_directory(&xfstatat(fd, "", false)?)
    }
}

pub fn fd_verify_symlink(fd: BorrowedFd) -> Result {
    fd_verify(fd, stat_verify_symlink)
}

pub fn fd_verify_socket(fd: BorrowedFd) -> Result {
    fd_verify(fd, stat_verify_socket)
}

pub fn fd_verify_block(fd: BorrowedFd) -> Result {
    fd_verify(fd, stat_verify_block)
}

pub fn fd_verify_regular_or_block(fd: BorrowedFd) -> Result {
    fd_verify(fd, stat_verify_regular_or_block)
}

pub fn fd_verify_linked(fd: BorrowedFd) -> Result {
    if is_fdroot(fd) {
        Ok(())
    } else {
        stat_verify_linked(&xfstatat(fd, "", false)?)
    }
}

pub fn is_dir_at(fd: BorrowedFd, path: &str, follow: bool) -> Result<bool> {
    Ok(stat_verify_directory(&xfstatat(fd, path, follow)?).is_ok())
}

pub fn is_dir(path: &str, follow: bool) -> Result<bool> {
    is_dir_at(AT_FDCWD, path, follow)
}

pub fn is_symlink(path: &str) -> Result<bool> {
    Ok(stat_verify_symlink(&xfstatat(AT_FDCWD, path, false)?).is_ok())
}

pub fn is_socket(path: &str) -> Result<bool> {
    Ok(stat_verify_socket(&xfstatat(AT_FDCWD, path, true)?).is_ok())
}

pub fn is_device_node(path: &str) -> Result<bool> {
    Ok(stat_verify_device_node(&xfstatat(AT_FDCWD, path, false)?).is_ok())
}

pub fn dir_is_empty_at(
    dir_fd: BorrowedFd,
    path: &str,
    ignore_hidden_or_backup: bool,
) -> Result<bool> {
    let fd = xopenat(dir_fd, path, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)?;
    for entry in nix::dir::Dir::from_fd(fd)?.iter() {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if !(if ignore_hidden_or_backup {
            hidden_or_backup_file(&name)
        } else {
            dot_or_dot_dot(&name)
        }) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn dir_is_empty(path: &str, ignore_hidden_or_backup: bool) -> Result<bool> {
    dir_is_empty_at(AT_FDCWD, path, ignore_hidden_or_backup)
}

/// Any character device, since the numbers of /dev/null should not be hardcoded.
pub fn stat_may_be_dev_null(st: &FileStat) -> bool {
    file_type(st.st_mode) == libc::S_IFCHR
}

pub fn stat_is_empty(st: &FileStat) -> bool {
    file_type(st.st_mode) == libc::S_IFREG && st.st_size <= 0
}

pub fn null_or_empty(st: &FileStat) -> bool {
    stat_may_be_dev_null(st) || stat_is_empty(st)
}

/// The path includes the root prefix.
pub fn null_or_empty_path_with_root(path: &str, root: Option<&str>) -> Result<bool> {
    let is_dev_null = |p: &str| {
        path_startswith(p, root.unwrap_or("/")).is_some_and(|rest| path_equal(rest, "dev/null"))
    };
    if is_dev_null(path) {
        return Ok(true);
    }
    if empty_or_root(root) {
        return Ok(null_or_empty(&xfstatat(AT_FDCWD, path, true)?));
    }

    // Below a root directory there is usually no /dev/null, so that symlinks to it dangle.
    let c = crate::chase::chase(path, root, ChaseFlags::NONEXISTENT)?;
    if is_dev_null(&c.path) {
        return Ok(true);
    }
    let fd = c.fd.ok_or(Errno::ENOENT)?;
    Ok(null_or_empty(&nix::sys::stat::fstat(fd)?))
}

pub fn null_or_empty_path(path: &str) -> Result<bool> {
    null_or_empty_path_with_root(path, None)
}

const STATX_NAMES: &[(u32, &str)] = &[
    (libc::STATX_TYPE, "STATX_TYPE"),
    (libc::STATX_MODE, "STATX_MODE"),
    (libc::STATX_NLINK, "STATX_NLINK"),
    (libc::STATX_UID, "STATX_UID"),
    (libc::STATX_GID, "STATX_GID"),
    (libc::STATX_ATIME, "STATX_ATIME"),
    (libc::STATX_MTIME, "STATX_MTIME"),
    (libc::STATX_CTIME, "STATX_CTIME"),
    (libc::STATX_INO, "STATX_INO"),
    (libc::STATX_SIZE, "STATX_SIZE"),
    (libc::STATX_BLOCKS, "STATX_BLOCKS"),
    (libc::STATX_BTIME, "STATX_BTIME"),
    (libc::STATX_MNT_ID, "STATX_MNT_ID"),
    (libc::STATX_DIOALIGN, "STATX_DIOALIGN"),
    (STATX_MNT_ID_UNIQUE, "STATX_MNT_ID_UNIQUE"),
];

pub const STATX_MNT_ID_UNIQUE: u32 = 0x4000;
pub const STATX_ATTR_MOUNT_ROOT: u64 = 0x2000;

fn statx_mask_to_string(mut v: u32) -> String {
    let mut l = Vec::new();
    for (bit, name) in STATX_NAMES {
        if v & bit != 0 {
            l.push((*name).to_owned());
            v &= !bit;
        }
    }
    if v != 0 {
        l.push(format!("0x{v:x}"));
    }
    l.join("|")
}

/// What [`xstatx_full`] is asked for.
#[derive(Clone, Copy, Default)]
pub struct StatxRequest {
    /// `EUNATCH` if the kernel does not provide all of these.
    pub mandatory_mask: u32,
    pub optional_mask: u32,
    /// `EUNATCH` if the kernel does not know about all of these.
    pub mandatory_attributes: u64,
    /// `STATX_MNT_ID_UNIQUE` if available, `STATX_MNT_ID` otherwise.
    pub mnt_id_best: bool,
}

/// `statx()` that takes `XAT_FDROOT`, and without a path is about the descriptor itself. Also
/// returns whether all optional fields are there.
pub fn xstatx_full(
    fd: BorrowedFd,
    path: &str,
    statx_flags: i32,
    request: StatxRequest,
) -> Result<(libc::statx, bool)> {
    let (fd, path) = resolve_xat_fdroot(fd, path);
    let mut mask = request.mandatory_mask | request.optional_mask;
    if request.mnt_id_best {
        mask |= libc::STATX_MNT_ID | STATX_MNT_ID_UNIQUE;
    }
    let flags = statx_flags
        | if path.is_empty() {
            libc::AT_EMPTY_PATH
        } else {
            0
        };
    let path = CString::new(path).map_err(|_e| Errno::EINVAL)?;
    // SAFETY: the structure consists of numbers only, which may be zero.
    let mut sx: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: the path and the buffer outlive the call.
    Errno::result(unsafe { libc::statx(fd.as_raw_fd(), path.as_ptr(), flags, mask, &raw mut sx) })?;

    if request.mnt_id_best && sx.stx_mask & (libc::STATX_MNT_ID | STATX_MNT_ID_UNIQUE) == 0 {
        log_debug!("statx() did not return either STATX_MNT_ID or STATX_MNT_ID_UNIQUE.");
        return Err(Errno::EUNATCH);
    }
    let missing = request.mandatory_mask & !sx.stx_mask;
    if missing != 0 {
        if log_enabled(LOG_DEBUG) {
            let mask = statx_mask_to_string(missing);
            log_debug!("statx() does not support '{mask}' mask (running on an old kernel?)");
        }
        return Err(Errno::EUNATCH);
    }
    let missing = request.mandatory_attributes & !sx.stx_attributes_mask;
    if missing != 0 {
        log_debug!(
            "statx() does not support '0x{missing:x}' attribute (running on an old kernel?)"
        );
        return Err(Errno::EUNATCH);
    }
    let complete = sx.stx_mask & request.optional_mask == request.optional_mask;
    Ok((sx, complete))
}

pub fn xstatx(
    fd: BorrowedFd,
    path: &str,
    statx_flags: i32,
    mandatory_mask: u32,
) -> Result<libc::statx> {
    let request = StatxRequest {
        mandatory_mask,
        ..Default::default()
    };
    Ok(xstatx_full(fd, path, statx_flags, request)?.0)
}

/// `statfs()` that takes `XAT_FDROOT`, and without a path is about the descriptor itself.
pub fn xstatfsat(dir_fd: BorrowedFd, path: &str) -> Result<libc::statfs> {
    let opened;
    let mut fd = dir_fd;
    if !path.is_empty() {
        opened = xopenat(dir_fd, path, OFlag::O_PATH | OFlag::O_CLOEXEC)?;
        fd = opened.as_fd();
    }
    if is_fdcwd(fd) {
        return statfs(".");
    }
    if is_fdroot(fd) {
        return statfs("/");
    }
    let mut s = empty_statfs();
    // SAFETY: the buffer outlives the call.
    Errno::result(unsafe { libc::fstatfs(fd.as_raw_fd(), &raw mut s) })?;
    Ok(s)
}

fn empty_statfs() -> libc::statfs {
    // SAFETY: the structure consists of numbers only, which may be zero.
    unsafe { std::mem::zeroed() }
}

fn statfs(path: &str) -> Result<libc::statfs> {
    let path = CString::new(path).map_err(|_e| Errno::EINVAL)?;
    let mut s = empty_statfs();
    // SAFETY: the path and the buffer outlive the call.
    Errno::result(unsafe { libc::statfs(path.as_ptr(), &raw mut s) })?;
    Ok(s)
}

pub fn fd_is_read_only_fs(fd: BorrowedFd) -> Result<bool> {
    let vfs = if is_fdcwd(fd) {
        nix::sys::statvfs::statvfs(".")
    } else if is_fdroot(fd) {
        nix::sys::statvfs::statvfs("/")
    } else {
        nix::sys::statvfs::fstatvfs(fd)
    }?;
    if vfs.flags().contains(nix::sys::statvfs::FsFlags::ST_RDONLY) {
        return Ok(true);
    }
    // NFS might not tell whether we can actually write to the remote share.
    Ok(is_network_fs(&xstatfsat(fd, "")?) && access_fd(fd, libc::W_OK) == Err(Errno::EROFS))
}

pub fn path_is_read_only_fs(path: &str) -> Result<bool> {
    let fd = nix::fcntl::open(path, OFlag::O_CLOEXEC | OFlag::O_PATH, Mode::empty())?;
    fd_is_read_only_fs(fd.as_fd())
}

/// Whether both are the same inode, checked with file handles where possible, since device and
/// inode numbers are not reliable on all file systems.
pub fn inode_same_at(
    fda: BorrowedFd,
    mut filea: &str,
    fdb: BorrowedFd,
    mut fileb: &str,
    mut flags: i32,
) -> Result<bool> {
    if (filea.is_empty() || fileb.is_empty()) && flags & libc::AT_EMPTY_PATH == 0 {
        return Err(Errno::EINVAL);
    }
    let nofollow = flags & libc::AT_SYMLINK_NOFOLLOW != 0;
    if fda.as_raw_fd() >= 0
        && fda.as_raw_fd() == fdb.as_raw_fd()
        && filea.is_empty()
        && fileb.is_empty()
        && nofollow
    {
        return Ok(true);
    }

    let (pin_a, pin_b);
    let (mut fda, mut fdb) = (fda, fdb);
    if flags & libc::AT_NO_AUTOMOUNT == 0 {
        // The inodes are pinned in case the handles are not enough and we have to look again below.
        let mut oflags = OFlag::O_PATH | OFlag::O_CLOEXEC;
        oflags.set(OFlag::O_NOFOLLOW, nofollow);
        if !filea.is_empty() {
            pin_a = nix::fcntl::openat(fda, std::mem::take(&mut filea), oflags, Mode::empty())?;
            fda = pin_a.as_fd();
            flags |= libc::AT_EMPTY_PATH;
        }
        if !fileb.is_empty() {
            pin_b = nix::fcntl::openat(fdb, std::mem::take(&mut fileb), oflags, Mode::empty())?;
            fdb = pin_b.as_fd();
            flags |= libc::AT_EMPTY_PATH;
        }

        let ntha_flags =
            at_flags_normalize_follow(flags) & (libc::AT_EMPTY_PATH | libc::AT_SYMLINK_FOLLOW);
        let handles = name_to_handle_at_try_fid(fda, "", MountId::PreferUnique, ntha_flags)
            .and_then(|a| {
                // If there is a unique mount ID for one, insist on it for the other.
                let kind = if a.unique_mnt_id.is_some() {
                    MountId::Unique
                } else {
                    MountId::Old
                };
                Ok((a, name_to_handle_at_try_fid(fdb, "", kind, ntha_flags)?))
            });
        match handles {
            Ok((a, b)) => {
                if a.handle != b.handle {
                    return Ok(false);
                }
                if a.unique_mnt_id == b.unique_mnt_id && a.mnt_id == b.mnt_id {
                    return Ok(true);
                }
                // The same handle on different mounts: bind mounts of one file system, or two
                // file systems made from the same image. The device number tells them apart.
            }
            Err(e) if is_name_to_handle_at_fatal_error(e) => return Err(e),
            Err(_) => {}
        }
    }

    let stat = |fd, file: &str| {
        fstatat(fd, file, AtFlags::from_bits_retain(flags))
            .map_err(|e| log_debug_errno!(e, "Cannot stat {}", empty_to_na(Some(file))))
    };
    Ok(stat_inode_same(&stat(fda, filea)?, &stat(fdb, fileb)?))
}

pub fn inode_same(filea: &str, fileb: &str, flags: i32) -> Result<bool> {
    inode_same_at(AT_FDCWD, filea, AT_FDCWD, fileb, flags)
}

pub fn fd_inode_same(fda: BorrowedFd, fdb: BorrowedFd) -> Result<bool> {
    inode_same_at(fda, "", fdb, "", libc::AT_EMPTY_PATH)
}

pub fn is_fs_type(s: &libc::statfs, magic: FsType) -> bool {
    s.f_type == magic
}

pub fn is_fs_type_at(dir_fd: BorrowedFd, path: &str, magic: FsType) -> Result<bool> {
    Ok(is_fs_type(&xstatfsat(dir_fd, path)?, magic))
}

pub fn fd_is_fs_type(fd: BorrowedFd, magic: FsType) -> Result<bool> {
    is_fs_type_at(fd, "", magic)
}

pub fn path_is_fs_type(path: &str, magic: FsType) -> Result<bool> {
    is_fs_type_at(AT_FDCWD, path, magic)
}

pub fn is_temporary_fs(s: &libc::statfs) -> bool {
    fs_in_group(s, FilesystemGroup::Temporary)
}

pub fn is_network_fs(s: &libc::statfs) -> bool {
    fs_in_group(s, FilesystemGroup::Network)
}

pub fn fd_is_temporary_fs(fd: BorrowedFd) -> Result<bool> {
    Ok(is_temporary_fs(&xstatfsat(fd, "")?))
}

pub fn fd_is_network_fs(fd: BorrowedFd) -> Result<bool> {
    Ok(is_network_fs(&xstatfsat(fd, "")?))
}

pub fn path_is_temporary_fs(path: &str) -> Result<bool> {
    Ok(is_temporary_fs(&statfs(path)?))
}

pub fn path_is_network_fs(path: &str) -> Result<bool> {
    Ok(is_network_fs(&statfs(path)?))
}

pub fn proc_mounted() -> Result<bool> {
    match path_is_fs_type("/proc/", PROC_SUPER_MAGIC) {
        Err(Errno::ENOENT) => Ok(false),
        r => r,
    }
}

/// Whether the structure was filled in by the kernel.
pub fn stat_is_set(st: &FileStat) -> bool {
    st.st_dev != 0 && st.st_mode != MODE_INVALID
}

pub fn statx_is_set(sx: &libc::statx) -> bool {
    sx.stx_mask != 0
}

/// The same inode, though possibly modified.
pub fn stat_inode_same(a: &FileStat, b: &FileStat) -> bool {
    stat_is_set(a) && stat_is_set(b) && InodeKey::from(a) == InodeKey::from(b)
}

/// The same inode with the same contents. Changes of ownership or access mode do not count.
pub fn stat_inode_unmodified(a: &FileStat, b: &FileStat) -> bool {
    stat_is_set(a) && stat_is_set(b) && InodeUnmodifiedKey::from(a) == InodeUnmodifiedKey::from(b)
}

pub fn statx_inode_same(a: &libc::statx, b: &libc::statx) -> bool {
    statx_is_set(a)
        && statx_is_set(b)
        && file_type(a.stx_mode.into()) == file_type(b.stx_mode.into())
        && (a.stx_dev_major, a.stx_dev_minor, a.stx_ino)
            == (b.stx_dev_major, b.stx_dev_minor, b.stx_ino)
}

/// `ENODATA` if the mount IDs are not of the same kind.
pub fn statx_mount_same(a: &libc::statx, b: &libc::statx) -> Result<bool> {
    if !statx_is_set(a) || !statx_is_set(b) {
        return Ok(false);
    }
    if a.stx_mask & b.stx_mask & (libc::STATX_MNT_ID | STATX_MNT_ID_UNIQUE) != 0 {
        return Ok(a.stx_mnt_id == b.stx_mnt_id);
    }
    Err(Errno::ENODATA)
}

fn statx_timespec(ts: &libc::statx_timestamp) -> libc::timespec {
    libc::timespec {
        tv_sec: ts.tv_sec,
        tv_nsec: ts.tv_nsec.into(),
    }
}

pub fn statx_timestamp_load(ts: &libc::statx_timestamp) -> Usec {
    timespec_load(&statx_timespec(ts))
}

pub fn statx_timestamp_load_nsec(ts: &libc::statx_timestamp) -> Nsec {
    timespec_load_nsec(&statx_timespec(ts))
}

/// Upstream's `inode_hash_ops`: inode, device and type, but no modification information.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InodeKey {
    pub dev: libc::dev_t,
    pub ino: libc::ino_t,
    pub kind: libc::mode_t,
}

impl From<&FileStat> for InodeKey {
    fn from(st: &FileStat) -> Self {
        Self {
            dev: st.st_dev,
            ino: st.st_ino,
            kind: file_type(st.st_mode),
        }
    }
}

/// Upstream's `inode_unmodified_hash_ops`: with modification time, the size of regular files and
/// the number of device nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InodeUnmodifiedKey {
    pub inode: InodeKey,
    pub mtime: (i64, i64),
    pub size: Option<libc::off_t>,
    pub rdev: Option<libc::dev_t>,
}

impl From<&FileStat> for InodeUnmodifiedKey {
    fn from(st: &FileStat) -> Self {
        let kind = file_type(st.st_mode);
        Self {
            inode: st.into(),
            mtime: (st.st_mtime, st.st_mtime_nsec),
            size: (kind == libc::S_IFREG).then_some(st.st_size),
            rdev: matches!(kind, libc::S_IFCHR | libc::S_IFBLK).then_some(st.st_rdev),
        }
    }
}

const INODE_TYPES: [(libc::mode_t, &str); 7] = [
    (libc::S_IFREG, "reg"),
    (libc::S_IFDIR, "dir"),
    (libc::S_IFLNK, "lnk"),
    (libc::S_IFCHR, "chr"),
    (libc::S_IFBLK, "blk"),
    (libc::S_IFIFO, "fifo"),
    (libc::S_IFSOCK, "sock"),
];

/// `None` for anonymous inodes, e.g. of an eventfd.
pub fn inode_type_to_string(m: libc::mode_t) -> Option<&'static str> {
    INODE_TYPES
        .iter()
        .find(|(t, _)| *t == file_type(m))
        .map(|(_, s)| *s)
}

pub fn inode_type_from_string(s: &str) -> Option<libc::mode_t> {
    INODE_TYPES.iter().find(|(_, n)| *n == s).map(|(t, _)| *t)
}

pub fn inode_type_can_hardlink(m: libc::mode_t) -> bool {
    file_type(m) != libc::S_IFDIR && inode_type_to_string(m).is_some()
}

/// Including what is reserved for root.
pub fn vfs_free_bytes(fd: BorrowedFd) -> Result<u64> {
    let sv = nix::sys::statvfs::fstatvfs(fd)?;
    sv.fragment_size()
        .checked_mul(sv.blocks_free())
        .ok_or(Errno::ERANGE)
}

/// Whether both descriptors refer to the same inode on the same mount.
pub fn fds_inode_and_mount_same(fd1: BorrowedFd, fd2: BorrowedFd) -> Result<bool> {
    let mask = libc::STATX_TYPE | libc::STATX_INO | libc::STATX_MNT_ID;
    let a = xstatx(fd1, "", 0, mask)?;
    if fd1.as_raw_fd() == fd2.as_raw_fd() {
        return Ok(true);
    }
    let b = xstatx(fd2, "", 0, mask)?;
    Ok(statx_mount_same(&a, &b)? && statx_inode_same(&a, &b))
}

/// Whether it is our root directory, on the mount that is our root.
pub fn path_is_root_at(dir_fd: BorrowedFd, path: &str) -> Result<bool> {
    if path.is_empty() {
        return if is_fdroot(dir_fd) {
            Ok(true)
        } else {
            fds_inode_and_mount_same(dir_fd, XAT_FDROOT)
        };
    }
    if is_special_fd(dir_fd) && path.bytes().all(|b| b == b'/') {
        return Ok(true);
    }
    match xopenat(
        dir_fd,
        path,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
    ) {
        Err(Errno::ENOTDIR) => Ok(false),
        fd => fds_inode_and_mount_same(fd?.as_fd(), XAT_FDROOT),
    }
}

pub fn path_is_root(path: &str) -> Result<bool> {
    path_is_root_at(AT_FDCWD, path)
}

pub fn dir_fd_is_root(dir_fd: BorrowedFd) -> Result<bool> {
    path_is_root_at(dir_fd, "")
}

pub fn dir_fd_is_root_or_cwd(dir_fd: BorrowedFd) -> Result<bool> {
    if is_fdcwd(dir_fd) {
        Ok(true)
    } else {
        path_is_root_at(dir_fd, "")
    }
}

#[cfg(test)]
#[path = "tests/stat_util.rs"]
mod tests;
