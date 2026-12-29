//! In functions that take a directory descriptor and a path, an empty path means the inode the
//! descriptor refers to.

use crate::btrfs_util::btrfs_subvol_make_fallback;
use crate::chattr_util::{FS_NOCOW_FL, chattr_fd, errno_is_ioctl_not_supported};
use crate::dirent_util::read_entries_all;
use crate::env_util::secure_getenv;
use crate::errno::{errno_is_fs_write_refused, errno_is_not_supported, errno_is_privilege};
use crate::fd_util::{
    AT_FDCWD, fd_reopen, format_proc_fd_path, is_fdcwd, is_fdroot, proc_fd_enoent_errno,
};
use crate::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use crate::label_util::{label_ops_post, label_ops_pre};
use crate::lock_util::{LockType, lock_generic};
use crate::log::LOG_DEBUG;
use crate::missing_syscall::{OPEN_TREE_CLOEXEC, fchmodat2, open_tree};
use crate::path_util::{
    PATH_MAX, PathStartsWithFlags, file_in_same_dir, filename_is_valid, path_extract_directory,
    path_extract_filename, path_extract_filename_full, path_find_last_component,
    path_implies_directory, path_is_absolute, path_is_normalized, path_is_safe, path_is_valid,
    path_make_relative_parent, path_simplify, path_startswith_full,
};
use crate::random_util::random_bytes;
use crate::selinux_util::LabelContext;
use crate::stat_util::{
    FileStat, MODE_INVALID, fd_verify_directory, fd_verify_regular, fd_verify_socket, is_dir,
    proc_mounted, stat_inode_same,
};
use crate::time::{RateLimit, USEC_INFINITY, USEC_PER_SEC, Usec, timespec_store};
use crate::tmpfile_util::tempfn_random;
use crate::umask_util::UmaskGuard;
use crate::{Errno, Result};
use nix::fcntl::{AtFlags, FallocateFlags, OFlag, RenameFlags, open, openat, renameat, renameat2};
use nix::sys::stat::{FchmodatFlags, Mode, SFlag, fstat, fstatat, mkdirat, mknodat};
use nix::unistd::{AccessFlags, LinkatFlags, UnlinkatFlags, linkat, mkfifoat, symlinkat, unlinkat};
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

const UID_INVALID: libc::uid_t = libc::uid_t::MAX;
const GID_INVALID: libc::gid_t = libc::gid_t::MAX;

fn mode(m: libc::mode_t) -> Mode {
    Mode::from_bits_truncate(m)
}

/// Removes the parents of the path that are empty, up to but not including the first one that also
/// is a parent of `stop`.
pub fn rmdir_parents(path: &str, stop: &str) -> Result {
    if !path_is_safe(path) || !path_is_safe(stop) {
        return Err(Errno::EINVAL);
    }
    let mut next = None;
    loop {
        if path_find_last_component(path, false, &mut next)?.is_none() {
            return Ok(());
        }
        let p = &path[..next.unwrap_or(0)];
        if p.is_empty()
            || path_startswith_full(stop, p, PathStartsWithFlags::REFUSE_DOT_DOT).is_some()
        {
            return Ok(());
        }
        match std::fs::remove_dir(p).map_err(|e| crate::errno::errno_of(&e)) {
            Err(Errno::ENOENT) | Ok(()) => {}
            Err(e) => return Err(e),
        }
    }
}

pub fn rename_noreplace(
    olddirfd: BorrowedFd,
    oldpath: &str,
    newdirfd: BorrowedFd,
    newpath: &str,
) -> Result {
    match renameat2(
        olddirfd,
        oldpath,
        newdirfd,
        newpath,
        RenameFlags::RENAME_NOREPLACE,
    ) {
        Err(e) if errno_is_not_supported(e) || e == Errno::EINVAL => {}
        r => return r,
    }

    // For a short time there are both names, and it does not work for directories, but nothing
    // gets lost.
    match linkat(olddirfd, oldpath, newdirfd, newpath, LinkatFlags::empty()) {
        Ok(()) => {
            return unlinkat(olddirfd, oldpath, UnlinkatFlags::NoRemoveDir).inspect_err(|_| {
                let _ = unlinkat(newdirfd, newpath, UnlinkatFlags::NoRemoveDir);
            });
        }
        // EPERM is what FAT says.
        Err(e) if errno_is_not_supported(e) || matches!(e, Errno::EINVAL | Errno::EPERM) => {}
        Err(e) => return Err(e),
    }

    // Racy, but there is nothing better left.
    match faccessat(newdirfd, newpath, libc::F_OK, libc::AT_SYMLINK_NOFOLLOW) {
        Ok(()) => Err(Errno::EEXIST),
        Err(Errno::ENOENT) => renameat(olddirfd, oldpath, newdirfd, newpath),
        Err(e) => Err(e),
    }
}

/// `EILSEQ` if the target is not UTF-8.
pub fn readlinkat_malloc(fd: BorrowedFd, p: &str) -> Result<String> {
    String::from_utf8(readlinkat_bytes(fd, p)?).map_err(|_e| Errno::EILSEQ)
}

pub fn readlinkat_bytes(fd: BorrowedFd, p: &str) -> Result<Vec<u8>> {
    if p.is_empty() && (is_fdcwd(fd) || is_fdroot(fd)) {
        return Err(Errno::EISDIR);
    }
    let path = CString::new(p).map_err(|_e| Errno::EINVAL)?;
    let mut l = PATH_MAX;
    loop {
        let mut buf = vec![0u8; l];
        // SAFETY: the kernel writes at most the length given to the buffer.
        let n = Errno::result(unsafe {
            libc::readlinkat(
                fd.as_raw_fd(),
                path.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        })? as usize;
        if n < l {
            buf.truncate(n);
            return Ok(buf);
        }
        l = l
            .checked_mul(2)
            .filter(|l| *l < isize::MAX as usize)
            .ok_or(Errno::EFBIG)?;
    }
}

pub fn readlink_malloc(p: &str) -> Result<String> {
    readlinkat_malloc(AT_FDCWD, p)
}

/// The filename the symlink points to.
pub fn readlink_value(p: &str) -> Result<String> {
    match path_extract_filename_full(&readlink_malloc(p)?)? {
        (_, true) => Err(Errno::EINVAL),
        (name, false) => Ok(name),
    }
}

pub fn readlink_and_make_absolute(p: &str) -> Result<String> {
    file_in_same_dir(p, &readlink_malloc(p)?)
}

pub fn chmod_and_chown_at(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
) -> Result<bool> {
    let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let fd = match path {
        "" if is_fdcwd(dir_fd) => openat(dir_fd, ".", flags | OFlag::O_DIRECTORY, Mode::empty())?,
        "" => return fchmod_and_chown(dir_fd, mode, uid, gid),
        _ => openat(dir_fd, path, flags, Mode::empty())?,
    };
    fchmod_and_chown(fd.as_fd(), mode, uid, gid)
}

pub fn chmod_and_chown(
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
) -> Result<bool> {
    chmod_and_chown_at(AT_FDCWD, path, mode, uid, gid)
}

fn fchownat_empty(fd: BorrowedFd, uid: libc::uid_t, gid: libc::gid_t) -> Result {
    // SAFETY: takes a constant string.
    Errno::result(unsafe {
        libc::fchownat(fd.as_raw_fd(), c"".as_ptr(), uid, gid, libc::AT_EMPTY_PATH)
    })
    .map(drop)
}

/// `fchownat()` for the raw values, so that `UID_INVALID` leaves the owner alone. Does not follow
/// symlinks.
pub fn fchownat_nofollow(
    dir_fd: BorrowedFd,
    path: &str,
    uid: libc::uid_t,
    gid: libc::gid_t,
) -> Result {
    let path = CString::new(path).map_err(|_e| Errno::EINVAL)?;
    // SAFETY: the path outlives the call.
    Errno::result(unsafe {
        libc::fchownat(
            dir_fd.as_raw_fd(),
            path.as_ptr(),
            uid,
            gid,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })
    .map(drop)
}

/// Changes owner and access mode such that at no point in time somebody has access who has it
/// neither before nor after. Unlike with chown(), the suid and sgid bits survive. Works for
/// `O_PATH` descriptors. If there is a path it is used, racy as that is, where /proc/ would be
/// needed but is not mounted. Returns whether something had to be done.
pub fn fchmod_and_chown_with_fallback(
    fd: BorrowedFd,
    path: Option<&str>,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
) -> Result<bool> {
    let st = fstat(fd)?;
    let kind = st.st_mode & libc::S_IFMT;
    let do_chown =
        (uid != UID_INVALID && st.st_uid != uid) || (gid != GID_INVALID && st.st_gid != gid);
    let do_chmod = kind != libc::S_IFLNK
        && ((mode != MODE_INVALID && (st.st_mode ^ mode) & 0o7777 != 0) || do_chown);

    let mode = if mode == MODE_INVALID {
        st.st_mode
    } else if mode & libc::S_IFMT != 0 && mode & libc::S_IFMT != kind {
        return Err(Errno::EINVAL);
    } else {
        mode
    };

    let chmod = |m: libc::mode_t| match (fchmod_opath(fd, m), path) {
        (Err(Errno::ENOSYS), Some(path)) => {
            nix::sys::stat::fchmodat(AT_FDCWD, path, self::mode(m), FchmodatFlags::FollowSymlink)
        }
        (r, _) => r,
    };

    if do_chown && do_chmod {
        let minimal = st.st_mode & mode;
        if (minimal ^ st.st_mode) & 0o7777 != 0 {
            chmod(minimal & 0o7777)?;
        }
    }
    if do_chown {
        fchownat_empty(fd, uid, gid)?;
    }
    if do_chmod {
        chmod(mode & 0o7777)?;
    }
    Ok(do_chown || do_chmod)
}

pub fn fchmod_and_chown(
    fd: BorrowedFd,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
) -> Result<bool> {
    fchmod_and_chown_with_fallback(fd, None, mode, uid, gid)
}

/// Applies the umask, which fchmod() does not.
pub fn fchmod_umask(fd: BorrowedFd, m: libc::mode_t) -> Result {
    // Upstream always sets the umask to read it, which makes files of other threads inaccessible.
    let umask = crate::fileio::get_proc_field("/proc/thread-self/status", "Umask")
        .and_then(|u| crate::parse_util::parse_mode(&u))
        .unwrap_or_else(|_| UmaskGuard::new(0o777).saved());
    nix::sys::stat::fchmod(fd, mode(m & !umask))
}

/// `fchmod()` that works for `O_PATH` descriptors, too.
pub fn fchmod_opath(fd: BorrowedFd, m: libc::mode_t) -> Result {
    match fchmodat2(fd, "", m, libc::AT_EMPTY_PATH) {
        // Some container managers block unknown system calls with EPERM.
        Err(Errno::ENOSYS | Errno::EPERM) => {}
        r => return r,
    }
    let path = format_proc_fd_path(fd);
    nix::sys::stat::fchmodat(
        AT_FDCWD,
        path.as_str(),
        mode(m),
        FchmodatFlags::FollowSymlink,
    )
    .map_err(|e| {
        if e == Errno::ENOENT {
            proc_fd_enoent_errno()
        } else {
            e
        }
    })
}

/// `futimens()` that works for `O_PATH` descriptors, too. Without timestamps it sets the current time.
pub fn futimens_opath(fd: BorrowedFd, ts: Option<&[libc::timespec; 2]>) -> Result {
    let ts = ts.map_or(std::ptr::null(), |ts| ts.as_ptr());
    // SAFETY: either null or two timestamps that outlive the call.
    Errno::result(unsafe { libc::utimensat(fd.as_raw_fd(), c"".as_ptr(), ts, libc::AT_EMPTY_PATH) })
        .map(drop)
}

pub fn stat_warn_permissions(path: &str, st: &FileStat) {
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return;
    }
    if st.st_mode & 0o111 != 0 {
        log_warning!(
            "Configuration file {path} is marked executable. Please remove executable permission bits. Proceeding anyway."
        );
    }
    if st.st_mode & 0o002 != 0 {
        log_warning!(
            "Configuration file {path} is marked world-writable. Please remove world writability permission bits. Proceeding anyway."
        );
    }
    if std::process::id() == 1 && st.st_mode & 0o044 != 0o044 {
        log_warning!(
            "Configuration file {path} is marked world-inaccessible. This has no effect as configuration data is accessible via APIs without restrictions. Proceeding anyway."
        );
    }
}

pub fn fd_warn_permissions(path: &str, fd: BorrowedFd) -> Result {
    stat_warn_permissions(path, &fstat(fd)?);
    Ok(())
}

fn faccessat(dir_fd: BorrowedFd, path: &str, mode: i32, flags: i32) -> Result {
    nix::unistd::faccessat(
        dir_fd,
        path,
        AccessFlags::from_bits_retain(mode),
        AtFlags::from_bits_retain(flags),
    )
}

pub fn access_nofollow_at(dir_fd: BorrowedFd, path: &str, mode: i32) -> Result {
    faccessat(dir_fd, path, mode, libc::AT_SYMLINK_NOFOLLOW)
}

pub fn access_nofollow(path: &str, mode: i32) -> Result {
    faccessat(AT_FDCWD, path, mode, libc::AT_SYMLINK_NOFOLLOW)
}

/// `access()` for an open descriptor, `AT_FDCWD` or `XAT_FDROOT`.
pub fn access_fd(fd: BorrowedFd, mode: i32) -> Result {
    if is_fdcwd(fd) {
        faccessat(AT_FDCWD, ".", mode, 0)
    } else if is_fdroot(fd) {
        faccessat(AT_FDCWD, "/", mode, 0)
    } else {
        faccessat(fd, "", mode, libc::AT_EMPTY_PATH)
    }
}

/// `USEC_INFINITY` stands for the current time.
pub fn touch_fd(fd: BorrowedFd, stamp: Usec) -> Result {
    if stamp == USEC_INFINITY {
        return futimens_opath(fd, None);
    }
    futimens_opath(fd, Some(&[timespec_store(stamp); 2]))
}

/// Updates a symlink itself, not its target. Applies as much as possible and returns the first
/// error.
pub fn touch_file(
    path: &str,
    parents: bool,
    stamp: Usec,
    uid: libc::uid_t,
    gid: libc::gid_t,
    mode: libc::mode_t,
) -> Result {
    if parents {
        let _ = crate::mkdir::mkdir_parents(path, 0o755);
    }
    // With O_PATH this works for device nodes and sockets, without side effects.
    let fd = match open(
        path,
        OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
        Mode::empty(),
    ) {
        Err(Errno::ENOENT) => open(
            path,
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC,
            self::mode(if matches!(mode, 0 | MODE_INVALID) {
                0o644
            } else {
                mode
            }),
        )?,
        r => r?,
    };
    let ret = fchmod_and_chown(fd.as_fd(), mode, uid, gid).map(drop);
    ret.and(touch_fd(fd.as_fd(), stamp))
}

pub fn touch(path: &str) -> Result {
    touch_file(
        path,
        false,
        USEC_INFINITY,
        UID_INVALID,
        GID_INVALID,
        MODE_INVALID,
    )
}

/// `EEXIST` if there is something other than that symlink.
pub fn symlinkat_idempotent(
    target: &str,
    atfd: BorrowedFd,
    linkpath: &str,
    make_relative: bool,
) -> Result {
    let relpath;
    let mut target = target;
    if make_relative {
        relpath = path_make_relative_parent(linkpath, target)?;
        target = &relpath;
    }
    match symlinkat(target, atfd, linkpath) {
        Err(Errno::EEXIST) => {}
        r => return r,
    }
    match readlinkat_malloc(atfd, linkpath) {
        Ok(p) if p == target => Ok(()),
        Ok(_) | Err(Errno::EINVAL) => Err(Errno::EEXIST),
        Err(e) => Err(e),
    }
}

pub fn symlink_idempotent(target: &str, linkpath: &str, make_relative: bool) -> Result {
    symlinkat_idempotent(target, AT_FDCWD, linkpath, make_relative)
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct SymlinkFlags: u32 {
        const MAKE_RELATIVE = 1 << 0;
        const LABEL = 1 << 1;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct UnlinkDeallocateFlags: u32 {
        const REMOVEDIR = 1 << 0;
        const ERASE = 1 << 1;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct XOpenFlags: u32 {
        /// Relabel what is created.
        const LABEL = 1 << 0;
        /// Make a directory that is created a subvolume.
        const SUBVOLUME = 1 << 1;
        const NOCOW = 1 << 2;
        const COW = 1 << 3;
        /// Refuse everything but regular files, before opening them.
        const REGULAR = 1 << 4;
        /// Refuse everything but sockets. Needs `O_PATH`.
        const SOCKET = 1 << 5;
        /// Also for `O_PATH`, which it needs.
        const TRIGGER_AUTOMOUNT = 1 << 6;
        /// `O_RDWR` if possible, else `O_RDONLY`.
        const AUTO_RW_RO = 1 << 7;
    }
}

/// Creates something under a temporary name and moves it in place.
fn create_atomic(atfd: BorrowedFd, path: &str, create: impl FnOnce(&str) -> Result) -> Result {
    let t = tempfn_random(path, None)?;
    create(&t)?;
    renameat(atfd, t.as_str(), atfd, path).inspect_err(|_| {
        let _ = unlinkat(atfd, t.as_str(), UnlinkatFlags::NoRemoveDir);
    })
}

pub fn symlinkat_atomic_full(
    target: &str,
    atfd: BorrowedFd,
    linkpath: &str,
    flags: SymlinkFlags,
) -> Result {
    symlinkat_atomic_full_label(target, atfd, linkpath, flags, None)
}

/// The context is for links below another root directory, see [`crate::label_util::mac_label_context_new`].
pub fn symlinkat_atomic_full_label(
    target: &str,
    atfd: BorrowedFd,
    linkpath: &str,
    flags: SymlinkFlags,
    label_context: Option<&LabelContext>,
) -> Result {
    let relpath;
    let mut target = target;
    if flags.contains(SymlinkFlags::MAKE_RELATIVE) {
        relpath = path_make_relative_parent(linkpath, target)?;
        target = &relpath;
    }
    create_atomic(atfd, linkpath, |t| {
        if !flags.contains(SymlinkFlags::LABEL) {
            return symlinkat(target, atfd, t);
        }
        label_ops_pre(atfd, linkpath, libc::S_IFLNK, label_context)?;
        let r = symlinkat(target, atfd, t);
        r.and(label_ops_post(atfd, t, r.is_ok(), label_context))
    })
}

pub fn symlink_atomic(target: &str, linkpath: &str) -> Result {
    symlinkat_atomic_full(target, AT_FDCWD, linkpath, SymlinkFlags::empty())
}

pub fn mknodat_atomic(atfd: BorrowedFd, path: &str, m: libc::mode_t, dev: libc::dev_t) -> Result {
    create_atomic(atfd, path, |t| {
        mknodat(atfd, t, SFlag::from_bits_truncate(m), mode(m), dev)
    })
}

pub fn mknod_atomic(path: &str, mode: libc::mode_t, dev: libc::dev_t) -> Result {
    mknodat_atomic(AT_FDCWD, path, mode, dev)
}

pub fn mkfifoat_atomic(dir_fd: BorrowedFd, path: &str, m: libc::mode_t) -> Result {
    create_atomic(dir_fd, path, |t| mkfifoat(dir_fd, t, mode(m)))
}

pub fn mkfifo_atomic(path: &str, mode: libc::mode_t) -> Result {
    mkfifoat_atomic(AT_FDCWD, path, mode)
}

/// The names of regular files and symlinks that are neither hidden nor backups. Names that are not
/// UTF-8 are left out.
pub fn get_files_in_directory(path: &str) -> Result<Vec<String>> {
    let mut d = nix::dir::Dir::open(path, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC, Mode::empty())?;
    let entries = read_entries_all(&mut d)?;
    Ok(entries
        .iter()
        .filter(|de| de.is_file())
        .filter_map(|de| de.name().map(String::from))
        .collect())
}

/// The order of the variables is Python's.
fn getenv_tmp_dir() -> Result<Option<String>> {
    let mut ret = Ok(None);
    for n in ["TMPDIR", "TEMP", "TMP"] {
        let Some(e) = secure_getenv(n) else { continue };
        let r = if !path_is_absolute(&e) {
            Err(Errno::ENOTDIR)
        } else if !path_is_normalized(&e) {
            Err(Errno::EPERM)
        } else {
            is_dir(&e, true)
        };
        match r {
            Ok(true) => return Ok(Some(e)),
            Ok(false) => ret = ret.and(Err(Errno::ENOTDIR)),
            Err(e) => ret = ret.and(Err(e)),
        }
    }
    ret
}

fn tmp_dir_internal(def: &str) -> Result<String> {
    let first_error = match getenv_tmp_dir() {
        Ok(Some(e)) => return Ok(e),
        r => r.map(drop),
    };
    match is_dir(def, true) {
        Ok(true) => Ok(def.into()),
        Ok(false) => first_error.and(Err(Errno::ENOTDIR)),
        Err(e) => first_error.and(Err(e)),
    }
}

/// For larger files, usually /var/tmp. `$TMPDIR` overrides this as well as [`tmp_dir`].
pub fn var_tmp_dir() -> Result<String> {
    tmp_dir_internal("/var/tmp")
}

/// For smaller files, usually /tmp, which is in memory.
pub fn tmp_dir() -> Result<String> {
    tmp_dir_internal("/tmp")
}

pub fn unlink_or_warn(filename: &str) -> Result {
    match nix::unistd::unlink(filename) {
        Err(Errno::ENOENT) => Ok(()),
        // The error of a read-only file system even if there is no such file.
        Err(Errno::EROFS) if faccessat(AT_FDCWD, filename, libc::F_OK, 0).is_err() => Ok(()),
        Err(e) => Err(log_error_errno!(e, "Failed to remove \"{filename}\"")),
        Ok(()) => Ok(()),
    }
}

/// `unlinkat()` that also gives the disk space back if it was the last name of a regular file, even
/// if somebody has the file open. Only failure to remove the name is an error.
pub fn unlinkat_deallocate(fd: BorrowedFd, name: &str, flags: UnlinkDeallocateFlags) -> Result {
    let removedir = flags.contains(UnlinkDeallocateFlags::REMOVEDIR);
    let mut truncate_fd = None;
    if !removedir {
        let oflags = OFlag::O_WRONLY
            | OFlag::O_CLOEXEC
            | OFlag::O_NOCTTY
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK;
        match openat(fd, name, oflags, Mode::empty()) {
            Ok(fd) => truncate_fd = Some(fd),
            Err(e @ (Errno::ENOENT | Errno::EISDIR)) => return Err(e),
            Err(Errno::ELOOP) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to open file '{name}' for deallocation, ignoring");
            }
        }
    }
    unlinkat(
        fd,
        name,
        if removedir {
            UnlinkatFlags::RemoveDir
        } else {
            UnlinkatFlags::NoRemoveDir
        },
    )?;

    let Some(truncate_fd) = truncate_fd else {
        return Ok(());
    };
    if let Err(e) = deallocate(
        truncate_fd.as_fd(),
        name,
        flags.contains(UnlinkDeallocateFlags::ERASE),
    ) {
        log_debug_errno!(e, "Failed to deallocate file '{name}', ignoring");
    }
    Ok(())
}

fn deallocate(fd: BorrowedFd, name: &str, erase: bool) -> Result {
    let mut st = fstat(fd)?;
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Ok(());
    }
    if erase && st.st_size > 0 && st.st_nlink == 0 {
        let mut left = st.st_size as usize;
        let mut buffer = vec![0u8; 64 * 1024];
        random_bytes(&mut buffer);
        while left > 0 {
            match nix::unistd::write(fd, &buffer[..left.min(buffer.len())]) {
                Ok(n) => left -= n,
                Err(e) => {
                    log_full_errno_field!(
                        LOG_DEBUG,
                        e,
                        "Failed to erase data in file '{name}', ignoring."
                    );
                    break;
                }
            }
        }
        st = fstat(fd)?;
    }
    if st.st_blocks == 0 || st.st_nlink > 0 {
        return Ok(());
    }
    // Punching a hole keeps the size, so that programs which have the file mapped read zeroes
    // instead of getting SIGBUS.
    let bs = st.st_blksize.max(512) as libc::off_t;
    let l = (st.st_size + bs - 1) / bs * bs;
    let hole = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
    nix::fcntl::fallocate(fd, hole, 0, l).or_else(|_| nix::unistd::ftruncate(fd, 0))
}

/// Opens the directory the path is in. With `O_TMPFILE` creates an unnamed file there.
pub fn open_parent_at(dir_fd: BorrowedFd, path: &str, flags: OFlag, mode: Mode) -> Result<OwnedFd> {
    let parent = match path_extract_directory(path) {
        Err(Errno::EDESTADDRREQ) => ".".into(),
        Err(Errno::EADDRNOTAVAIL) => path.into(),
        r => r?,
    };
    let flags = if flags.contains(OFlag::O_TMPFILE) {
        flags
    } else {
        flags | OFlag::O_DIRECTORY
    };
    openat(dir_fd, parent.as_str(), flags, mode)
}

pub fn open_parent(path: &str, flags: OFlag, mode: Mode) -> Result<OwnedFd> {
    open_parent_at(AT_FDCWD, path, flags, mode)
}

/// Whether both are regular files with the same contents, owner and mode. When in doubt they are
/// not.
fn same_file(
    olddirfd: BorrowedFd,
    oldpath: &str,
    newdirfd: BorrowedFd,
    newpath: &str,
) -> Result<bool> {
    let flags = OFlag::O_CLOEXEC | OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_NOFOLLOW;
    let old_fd = openat(olddirfd, oldpath, flags, Mode::empty())?;
    let new_fd = openat(newdirfd, newpath, flags, Mode::empty())?;
    let old_stat = fstat(&old_fd)?;
    if old_stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Ok(false);
    }
    let new_stat = fstat(&new_fd)?;
    if stat_inode_same(&new_stat, &old_stat) {
        return Ok(true);
    }
    let attributes = |st: &FileStat| (st.st_mode, st.st_size, st.st_uid, st.st_gid);
    if attributes(&old_stat) != attributes(&new_stat) {
        return Ok(false);
    }
    let (mut buf1, mut buf2) = ([0u8; 16 * 1024], [0u8; 16 * 1024]);
    loop {
        let l1 = nix::unistd::read(&old_fd, &mut buf1)?;
        // After the end of the first file, one byte more shows whether the second one goes on.
        let want = if l1 == buf1.len() { l1 } else { l1 + 1 };
        let l2 = nix::unistd::read(&new_fd, &mut buf2[..want])?;
        if buf1[..l1] != buf2[..l2] {
            return Ok(false);
        }
        if l1 < buf1.len() {
            return Ok(true);
        }
    }
}

/// `renameat()`, unless the new file is the same already, in which case the old one is removed: that
/// avoids waking up everybody who watches it. Returns whether it was renamed.
pub fn conservative_renameat(
    olddirfd: BorrowedFd,
    oldpath: &str,
    newdirfd: BorrowedFd,
    newpath: &str,
) -> Result<bool> {
    if same_file(olddirfd, oldpath, newdirfd, newpath) == Ok(true)
        && unlinkat(olddirfd, oldpath, UnlinkatFlags::NoRemoveDir).is_ok()
    {
        return Ok(false);
    }
    renameat(olddirfd, oldpath, newdirfd, newpath)?;
    Ok(true)
}

pub fn conservative_rename(oldpath: &str, newpath: &str) -> Result<bool> {
    conservative_renameat(AT_FDCWD, oldpath, AT_FDCWD, newpath)
}

/// Tries again after `EINTR`, but not more than 16 times in 10 seconds.
pub fn posix_fallocate_loop(fd: BorrowedFd, offset: u64, size: u64) -> Result {
    // What is too large becomes negative, for which the kernel has EINVAL.
    let (offset, size) = (offset as libc::off_t, size as libc::off_t);
    let mut rl = RateLimit::new(10 * USEC_PER_SEC, 16);
    loop {
        match nix::fcntl::posix_fallocate(fd, offset, size) {
            Err(Errno::EINTR) if rl.below() => {}
            r => return r,
        }
    }
}

/// Splits `//host/service/path...`, also with backslashes, where the path is optional.
pub fn parse_cifs_service(s: &str) -> Result<(String, String, Option<String>)> {
    let p = s
        .strip_prefix("//")
        .or_else(|| s.strip_prefix("\\\\"))
        .ok_or(Errno::EINVAL)?;
    let delimiter = if s.starts_with('/') { '/' } else { '\\' };
    let (h, rest) = p.split_once(delimiter).ok_or(Errno::EINVAL)?;
    if !hostname_is_valid(h, ValidHostnameFlags::empty()) {
        return Err(Errno::EINVAL);
    }
    let (service, d) = rest.split_at(rest.find(delimiter).unwrap_or(rest.len()));
    if !filename_is_valid(service) {
        return Err(Errno::EINVAL);
    }
    let mut path = None;
    if !d.is_empty() {
        let x = d.trim_start_matches(delimiter).replace(delimiter, "/");
        if !path_is_valid(&x) {
            return Err(Errno::EINVAL);
        }
        let x = path_simplify(&x);
        if !path_is_normalized(&x) {
            return Err(Errno::EINVAL);
        }
        path = Some(x);
    }
    Ok((h.into(), service.into(), path))
}

/// Creates and opens a directory as atomically as possible. An existing one is opened, too, unless
/// `O_EXCL` is given.
pub fn open_mkdir_at_full(
    dirfd: BorrowedFd,
    path: &str,
    flags: OFlag,
    xopen_flags: XOpenFlags,
    mode: libc::mode_t,
) -> Result<OwnedFd> {
    let sensible = OFlag::O_CLOEXEC
        | OFlag::O_DIRECTORY
        | OFlag::O_EXCL
        | OFlag::O_NOATIME
        | OFlag::O_NOFOLLOW
        | OFlag::O_PATH;
    if !(flags & !sensible).is_empty() {
        return Err(Errno::EINVAL);
    }
    let flags = flags | OFlag::O_CREAT | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    let r = match path_extract_directory(path) {
        Ok(parent) => {
            let fname = path_extract_filename(path)?;
            let parent_flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
            let parent_fd = openat(dirfd, parent.as_str(), parent_flags, Mode::empty())?;
            xopenat_full(parent_fd.as_fd(), &fname, flags, xopen_flags, mode)
        }
        Err(Errno::EDESTADDRREQ | Errno::EADDRNOTAVAIL) => {
            xopenat_full(dirfd, path, flags, xopen_flags, mode)
        }
        Err(e) => return Err(e),
    };
    r.map_err(|e| {
        if matches!(e, Errno::ELOOP | Errno::ENOTDIR) {
            Errno::EEXIST
        } else {
            e
        }
    })
}

pub fn open_mkdir_at(
    dirfd: BorrowedFd,
    path: &str,
    flags: OFlag,
    mode: libc::mode_t,
) -> Result<OwnedFd> {
    open_mkdir_at_full(dirfd, path, flags, XOpenFlags::empty(), mode)
}

pub fn open_mkdir(path: &str, flags: OFlag, mode: libc::mode_t) -> Result<OwnedFd> {
    open_mkdir_at(AT_FDCWD, path, flags, mode)
}

/// `openat()` that also tells whether it created the file. Existing files are opened through
/// symlinks, but never created through them.
pub fn openat_report_new(
    dirfd: BorrowedFd,
    pathname: &str,
    flags: OFlag,
    mode: libc::mode_t,
) -> Result<(OwnedFd, bool)> {
    let mode = self::mode(mode);
    if !flags.contains(OFlag::O_CREAT) || flags.contains(OFlag::O_EXCL) {
        return Ok((
            openat(dirfd, pathname, flags, mode)?,
            flags.contains(OFlag::O_CREAT),
        ));
    }
    // Limited, since somebody may be playing with us.
    for _ in 0..7 {
        match openat(
            dirfd,
            pathname,
            flags & !(OFlag::O_CREAT | OFlag::O_EXCL),
            mode,
        ) {
            Err(Errno::ENOENT) => {}
            r => return Ok((r?, false)),
        }
        match openat(
            dirfd,
            pathname,
            flags | OFlag::O_EXCL | OFlag::O_NOFOLLOW,
            mode,
        ) {
            // Created in between, so open it after all.
            Err(Errno::EEXIST) => {}
            r => return Ok((r?, true)),
        }
    }
    Err(Errno::EEXIST)
}

/// Only for `O_PATH`, since anything else triggers automounts anyway. `open_tree()` does that and
/// is the same as `openat()` otherwise.
fn openat_with_automount(dir_fd: BorrowedFd, path: &str, open_flags: OFlag) -> Result<OwnedFd> {
    static CAN_OPEN_TREE: AtomicBool = AtomicBool::new(true);
    if CAN_OPEN_TREE.load(Ordering::Relaxed) {
        let nofollow = if open_flags.contains(OFlag::O_NOFOLLOW) {
            libc::AT_SYMLINK_NOFOLLOW
        } else {
            0
        };
        match open_tree(dir_fd, path, OPEN_TREE_CLOEXEC | nofollow as u32) {
            // A sandbox, where there is no autofs to work with either.
            Err(e) if errno_is_not_supported(e) || e == Errno::EPERM => {
                CAN_OPEN_TREE.store(false, Ordering::Relaxed)
            }
            r => {
                let fd = r?;
                if open_flags.contains(OFlag::O_DIRECTORY) {
                    fd_verify_directory(fd.as_fd())?;
                }
                return Ok(fd);
            }
        }
    }
    openat(dir_fd, path, open_flags, Mode::empty())
}

/// What the parts of [`xopenat_full`] got done, for cleaning up after a failure.
#[derive(Default)]
struct XOpen {
    fd: Option<OwnedFd>,
    made_dir: bool,
    made_file: bool,
    labelling: bool,
}

/// `openat()` with extras:
/// - `O_DIRECTORY|O_CREAT` creates a directory and opens it
/// - an empty path reopens the descriptor
/// - the descriptor may be `XAT_FDROOT`
/// - with `MODE_INVALID` the mode is 0755 for directories and 0644 for files
/// - whatever `xopen_flags` ask for
///
/// What was created is removed again on failure.
pub fn xopenat_full(
    dir_fd: BorrowedFd,
    path: &str,
    mut open_flags: OFlag,
    mut xopen_flags: XOpenFlags,
    mut mode: libc::mode_t,
) -> Result<OwnedFd> {
    if mode == MODE_INVALID {
        mode = if open_flags.contains(OFlag::O_DIRECTORY) {
            0o755
        } else {
            0o644
        };
    }
    if xopen_flags.contains(XOpenFlags::AUTO_RW_RO) {
        if open_flags.contains(OFlag::O_DIRECTORY) {
            xopen_flags.remove(XOpenFlags::AUTO_RW_RO);
        } else if open_flags.contains(OFlag::O_PATH) {
            return Err(Errno::EINVAL);
        }
    }

    if path.is_empty() {
        open_flags.remove(OFlag::O_NOFOLLOW);
        if xopen_flags.contains(XOpenFlags::REGULAR) {
            fd_verify_regular(dir_fd)?;
        }
        if xopen_flags.contains(XOpenFlags::SOCKET) {
            fd_verify_socket(dir_fd)?;
        }
        if xopen_flags.contains(XOpenFlags::AUTO_RW_RO) {
            match fd_reopen(dir_fd, open_flags | OFlag::O_RDWR) {
                Err(e) if errno_is_fs_write_refused(e) || e == Errno::EISDIR => {}
                r => return r,
            }
        }
        return fd_reopen(dir_fd, open_flags);
    }

    let root_fd;
    let mut dir_fd = dir_fd;
    if is_fdroot(dir_fd) {
        if path_is_absolute(path) {
            dir_fd = AT_FDCWD;
        } else {
            root_fd = open(
                "/",
                OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH,
                Mode::empty(),
            )?;
            dir_fd = root_fd.as_fd();
        }
    }

    let mut x = XOpen::default();
    if let Err(e) = xopenat_inner(dir_fd, path, open_flags, xopen_flags, mode, &mut x) {
        let created = x.made_dir || x.made_file;
        if x.labelling {
            let _ = match &x.fd {
                Some(fd) => label_ops_post(fd.as_fd(), "", created, None),
                None => label_ops_post(dir_fd, path, created, None),
            };
        }
        if created {
            let how = if x.made_dir {
                UnlinkatFlags::RemoveDir
            } else {
                UnlinkatFlags::NoRemoveDir
            };
            let _ = unlinkat(dir_fd, path, how);
        }
        return Err(e);
    }
    x.fd.ok_or(Errno::EBADF)
}

/// Opens read-write if the flags ask for trying that and it is possible, else as it is.
fn open_rw_ro(rw_ro: bool, open: impl Fn(OFlag) -> Result<OwnedFd>) -> Result<OwnedFd> {
    if rw_ro {
        match open(OFlag::O_RDWR) {
            Err(e) if errno_is_fs_write_refused(e) => {}
            r => return r,
        }
    }
    open(OFlag::empty())
}

fn xopenat_inner(
    dir_fd: BorrowedFd,
    path: &str,
    mut open_flags: OFlag,
    xopen_flags: XOpenFlags,
    mode: libc::mode_t,
    x: &mut XOpen,
) -> Result {
    let rw_ro = xopen_flags.contains(XOpenFlags::AUTO_RW_RO);
    let automount = xopen_flags.contains(XOpenFlags::TRIGGER_AUTOMOUNT);
    let m = self::mode(mode);

    if open_flags.contains(OFlag::O_CREAT) && xopen_flags.contains(XOpenFlags::LABEL) {
        let kind = if open_flags.contains(OFlag::O_DIRECTORY) {
            libc::S_IFDIR
        } else {
            libc::S_IFREG
        };
        label_ops_pre(dir_fd, path, kind, None)?;
        x.labelling = true;
    }

    if open_flags.contains(OFlag::O_DIRECTORY | OFlag::O_CREAT) {
        let r = if xopen_flags.contains(XOpenFlags::SUBVOLUME) {
            btrfs_subvol_make_fallback(dir_fd, path, mode).map(drop)
        } else {
            mkdirat(dir_fd, path, m)
        };
        match r {
            Ok(()) => x.made_dir = true,
            Err(Errno::EEXIST) if !open_flags.contains(OFlag::O_EXCL) => {}
            Err(e) => {
                x.labelling = false;
                return Err(e);
            }
        }
        open_flags.remove(OFlag::O_EXCL | OFlag::O_CREAT);
    }

    if xopen_flags.contains(XOpenFlags::REGULAR) {
        // The file is only opened once it is known to be a regular one.
        if open_flags.contains(OFlag::O_PATH) {
            let fd = if automount {
                openat_with_automount(dir_fd, path, open_flags)?
            } else {
                openat(dir_fd, path, open_flags, m)?
            };
            fd_verify_regular(x.fd.insert(fd).as_fd())?;
        } else if open_flags.contains(OFlag::O_CREAT | OFlag::O_EXCL) {
            x.fd = Some(open_rw_ro(rw_ro, |f| {
                openat(dir_fd, path, open_flags | f, m)
            })?);
            x.made_file = true;
        } else {
            let pin = OFlag::O_PATH | OFlag::O_CLOEXEC | (open_flags & OFlag::O_NOFOLLOW);
            match openat(dir_fd, path, pin, Mode::empty()) {
                Err(Errno::ENOENT) if open_flags.contains(OFlag::O_CREAT) => {
                    open_flags |= OFlag::O_EXCL;
                    x.fd = Some(open_rw_ro(rw_ro, |f| {
                        openat(dir_fd, path, open_flags | f, m)
                    })?);
                    x.made_file = true;
                }
                r => {
                    let inode_fd = r?;
                    fd_verify_regular(inode_fd.as_fd())?;
                    open_flags.remove(OFlag::O_NOFOLLOW | OFlag::O_CREAT);
                    x.fd = Some(open_rw_ro(rw_ro, |f| {
                        fd_reopen(inode_fd.as_fd(), open_flags | f)
                    })?);
                }
            }
        }
    } else if automount {
        x.fd = Some(openat_with_automount(dir_fd, path, open_flags)?);
    } else {
        let open = |f| openat_report_new(dir_fd, path, open_flags | f, mode);
        let r = match rw_ro.then(|| open(OFlag::O_RDWR)) {
            Some(Err(e)) if errno_is_fs_write_refused(e) || e == Errno::EISDIR => {
                open(OFlag::empty())
            }
            Some(r) => r,
            None => open(OFlag::empty()),
        };
        let (fd, made_file) = r?;
        (x.fd, x.made_file) = (Some(fd), made_file);
    }

    let Some(fd) = x.fd.as_ref().map(|fd| fd.as_fd()) else {
        return Err(Errno::EBADF);
    };
    if xopen_flags.contains(XOpenFlags::SOCKET) {
        fd_verify_socket(fd)?;
    }
    if x.labelling {
        x.labelling = false;
        label_ops_post(fd, "", x.made_file || x.made_dir, None)?;
    }
    if xopen_flags.intersects(XOpenFlags::COW | XOpenFlags::NOCOW) {
        let value = if xopen_flags.contains(XOpenFlags::NOCOW) {
            FS_NOCOW_FL
        } else {
            0
        };
        match chattr_fd(fd, value, FS_NOCOW_FL) {
            Err(e) if !errno_is_ioctl_not_supported(e) => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

pub fn xopenat(dir_fd: BorrowedFd, path: &str, open_flags: OFlag) -> Result<OwnedFd> {
    xopenat_full(dir_fd, path, open_flags, XOpenFlags::empty(), MODE_INVALID)
}

/// Opens and locks, such that the file is known to have a name once it is locked.
pub fn xopenat_lock_full(
    dir_fd: BorrowedFd,
    path: &str,
    open_flags: OFlag,
    xopen_flags: XOpenFlags,
    mode: libc::mode_t,
    locktype: LockType,
    operation: i32,
) -> Result<OwnedFd> {
    if open_flags.contains(OFlag::O_DIRECTORY)
        && !matches!(locktype, LockType::Bsd | LockType::None)
    {
        return Err(Errno::EBADF);
    }
    loop {
        let fd = xopenat_full(dir_fd, path, open_flags, xopen_flags, mode)?;
        lock_generic(fd.as_fd(), locktype, operation)?;
        // Otherwise the previous owner removed it before unlocking it.
        if fstat(&fd)?.st_nlink > 0 {
            return Ok(fd);
        }
    }
}

pub fn xopenat_lock(
    dir_fd: BorrowedFd,
    path: &str,
    open_flags: OFlag,
    locktype: LockType,
    operation: i32,
) -> Result<OwnedFd> {
    xopenat_lock_full(
        dir_fd,
        path,
        open_flags,
        XOpenFlags::empty(),
        0,
        locktype,
        operation,
    )
}

pub fn link_fd(fd: BorrowedFd, newdirfd: BorrowedFd, newpath: &str) -> Result {
    // Before Linux 6.10 this is ENOENT without CAP_DAC_READ_SEARCH.
    match linkat(fd, "", newdirfd, newpath, LinkatFlags::AT_EMPTY_PATH) {
        Err(Errno::ENOENT) => {}
        r => return r,
    }
    let path = format_proc_fd_path(fd);
    match linkat(
        AT_FDCWD,
        path.as_str(),
        newdirfd,
        newpath,
        LinkatFlags::AT_SYMLINK_FOLLOW,
    ) {
        // Not proc_fd_enoent_errno(), since the target path may be what is missing.
        Err(Errno::ENOENT) if proc_mounted() == Ok(false) => Err(Errno::ENOSYS),
        r => r,
    }
}

/// `linkat()` that replaces the target. Without `oldpath` links the inode of the descriptor.
pub fn linkat_replace(
    olddirfd: BorrowedFd,
    oldpath: Option<&str>,
    newdirfd: BorrowedFd,
    newpath: &str,
) -> Result {
    let oldpath = oldpath.filter(|p| !p.is_empty());
    if (is_fdcwd(olddirfd) && oldpath.is_none())
        || oldpath.is_some_and(path_implies_directory)
        || path_implies_directory(newpath)
    {
        return Err(Errno::EISDIR);
    }

    let r = match oldpath {
        Some(oldpath) => linkat(olddirfd, oldpath, newdirfd, newpath, LinkatFlags::empty()),
        None => link_fd(olddirfd, newdirfd, newpath),
    };
    if r != Err(Errno::EEXIST) {
        return r;
    }

    let old_fd = xopenat(
        olddirfd,
        oldpath.unwrap_or(""),
        OFlag::O_PATH | OFlag::O_CLOEXEC,
    )?;
    let old_st = fstat(&old_fd)?;
    if old_st.st_mode & libc::S_IFMT == libc::S_IFDIR {
        return Err(Errno::EISDIR);
    }
    let new_st = fstatat(newdirfd, newpath, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if new_st.st_mode & libc::S_IFMT == libc::S_IFDIR {
        return Err(Errno::EEXIST);
    }
    if stat_inode_same(&old_st, &new_st) {
        return Ok(());
    }
    create_atomic(newdirfd, newpath, |tmp_path| {
        match link_fd(old_fd.as_fd(), newdirfd, tmp_path) {
            Err(e) if errno_is_privilege(e) => linkat(
                olddirfd,
                oldpath.unwrap_or(""),
                newdirfd,
                tmp_path,
                LinkatFlags::empty(),
            ),
            r => r,
        }
    })
}

/// Turns flags for a call that follows symlinks only with `AT_SYMLINK_FOLLOW` into ones for a call
/// that does so unless `AT_SYMLINK_NOFOLLOW` is given.
pub fn at_flags_normalize_nofollow(flags: i32) -> i32 {
    if flags & libc::AT_SYMLINK_FOLLOW != 0 {
        flags & !libc::AT_SYMLINK_FOLLOW
    } else {
        flags | libc::AT_SYMLINK_NOFOLLOW
    }
}

/// The reverse of [`at_flags_normalize_nofollow`].
pub fn at_flags_normalize_follow(flags: i32) -> i32 {
    if flags & libc::AT_SYMLINK_NOFOLLOW != 0 {
        flags & !libc::AT_SYMLINK_NOFOLLOW
    } else {
        flags | libc::AT_SYMLINK_FOLLOW
    }
}

#[cfg(test)]
#[path = "tests/fs_util.rs"]
mod tests;
