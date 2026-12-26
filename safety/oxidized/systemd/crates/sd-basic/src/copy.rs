use crate::btrfs_util::BtrfsSubvolFlags;
use crate::chattr_util::{
    CHATTR_EARLY_FL, FS_NOCOW_FL, chattr_fd, errno_is_ioctl_not_supported, read_attr_at,
};
use crate::errno::{errno_is_not_supported, errno_is_privilege};
use crate::fd_util::{AT_FDCWD, fd_dup, fd_reopen_condition, is_fdcwd};
use crate::fs_util::{
    XOpenFlags, fchmod_and_chown_with_fallback, fchownat_nofollow, open_mkdir_at,
    readlinkat_malloc, xopenat, xopenat_full, xopenat_lock_full,
};
use crate::lock_util::LockType;
use crate::mountpoint_util::is_mount_point_at;
use crate::path_util::path_join;
use crate::recurse_dir::{RecurseDirFlags, readdir_all};
use crate::rm_rf::{RemoveFlags, rm_rf_children};
use crate::signal_util::{pop_pending_signal, signal_to_string};
use crate::stat_util::{
    FileStat, InodeKey, MODE_INVALID, dir_is_empty_at, fd_verify_linked, fd_verify_regular,
    stat_verify_directory, xfstatat,
};
use crate::sync_util::{fsync_full, fsync_parent_at, syncfs_path};
use crate::time::{
    USEC_INFINITY, USEC_PER_SEC, Usec, now, timespec_load, timespec_store, usec_sub_unsigned,
};
use crate::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, link_tmpfile_at, open_tmpfile_linkable_at, tempfn_random,
    tempfn_random_child,
};
use crate::umask_util::UmaskGuard;
use crate::user_util::{gid_is_valid, uid_is_valid};
use crate::xattr_util::{
    fd_getcrtime, fd_setcrtime, getxattr_at_malloc, listxattr_at_malloc, xsetxattr_full,
};
use crate::{Errno, Result};
use nix::fcntl::{FallocateFlags, OFlag, fallocate, openat};
use nix::sys::stat::{Mode, SFlag, fchmod, fstat, mknodat};
use nix::unistd::{
    LinkatFlags, UnlinkatFlags, Whence, fsync, ftruncate, linkat, lseek, mkfifoat, symlinkat,
    unlinkat,
};
use std::cell::OnceCell;
use std::collections::HashMap;
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

const COPY_BUFFER_SIZE: usize = 64 * 1024;

/// The most to copy between two reports about the progress.
const PROGRESS_STEP_SIZE: u64 = 1024 * 1024;

/// The deepest path PATH_MAX allows, against cycles of bind mounts.
const COPY_DEPTH_MAX: u32 = 2048;

/// No limit for [`copy_bytes`].
pub const COPY_ALL: u64 = u64::MAX;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct CopyFlags: u32 {
        /// Into existing trees.
        const MERGE = 1 << 0;
        /// Replace existing files.
        const REPLACE = 1 << 1;
        /// Do not descend into other file systems.
        const SAME_MOUNT = 1 << 2;
        /// Into existing directories if they are empty.
        const MERGE_EMPTY = 1 << 3;
        /// Record the creation time in an extended attribute.
        const CRTIME = 1 << 4;
        /// `EINTR` if there is a SIGINT, which the caller has to block.
        const SIGINT = 1 << 5;
        const SIGTERM = 1 << 6;
        /// Give new files the label of the security module.
        const MAC_CREATE = 1 << 7;
        const HARDLINKS = 1 << 8;
        const FSYNC = 1 << 9;
        /// Along with the directory.
        const FSYNC_FULL = 1 << 10;
        /// `syncfs()` for the topmost directory.
        const SYNCFS = 1 << 11;
        /// Not just those in the user namespace.
        const ALL_XATTRS = 1 << 12;
        const HOLES = 1 << 13;
        /// Skip types of files the target does not support.
        const GRACEFUL_WARN = 1 << 14;
        /// Cut the target off where the copy ends.
        const TRUNCATE = 1 << 15;
        /// Return the copy with an exclusive lock.
        const LOCK_BSD = 1 << 16;
        /// Fail if the source was removed meanwhile.
        const VERIFY_LINKED = 1 << 17;
        /// Existing directories keep their timestamps.
        const RESTORE_DIRECTORY_TIMESTAMPS = 1 << 18;
        /// For files with many random writes. Not before copying, since then blocks cannot be shared.
        const NOCOW_AFTER = 1 << 19;
        const PRESERVE_FS_VERITY = 1 << 20;
        /// Existing directories get owner, mode, attributes and timestamps of the source.
        const MERGE_APPLY_STAT = 1 << 21;
        const SEEK0_SOURCE = 1 << 22;
        const SEEK0_TARGET = 1 << 23;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenyType {
    Inode,
    /// Copy the directory, but nothing in it.
    Contents,
}

/// Called with the number of bytes copied since the last time, and how many there are per second,
/// once that can be told. An error cancels the operation.
pub type CopyProgressBytes<'a> = dyn FnMut(u64, Option<u64>) -> Result + 'a;
/// Called before copying anything below the topmost directory.
pub type CopyProgressPath<'a> = dyn FnMut(&str, &FileStat) -> Result + 'a;

fn seek(fd: BorrowedFd, offset: libc::off_t, whence: Whence) -> Result<libc::off_t> {
    lseek(fd, offset, whence)
}

fn try_copy_file_range(fd_in: BorrowedFd, fd_out: BorrowedFd, len: usize) -> Result<usize> {
    static HAVE: AtomicBool = AtomicBool::new(true);
    if !HAVE.load(Ordering::Relaxed) {
        return Err(Errno::ENOSYS);
    }
    let null = std::ptr::null_mut();
    // SAFETY: without offsets those of the descriptors are used.
    let r = Errno::result(unsafe {
        libc::copy_file_range(fd_in.as_raw_fd(), null, fd_out.as_raw_fd(), null, len, 0)
    });
    if r == Err(Errno::ENOSYS) {
        HAVE.store(false, Ordering::Relaxed);
    }
    r.map(|n| n as usize)
}

fn sendfile(fd_out: BorrowedFd, fd_in: BorrowedFd, len: usize) -> Result<usize> {
    // SAFETY: without an offset that of the descriptor is used.
    Errno::result(unsafe {
        libc::sendfile(
            fd_out.as_raw_fd(),
            fd_in.as_raw_fd(),
            std::ptr::null_mut(),
            len,
        )
    })
    .map(|n| n as usize)
}

fn look_for_signals(copy_flags: CopyFlags) -> Result {
    let mut signals = Vec::new();
    if copy_flags.contains(CopyFlags::SIGINT) {
        signals.push(libc::SIGINT);
    }
    if copy_flags.contains(CopyFlags::SIGTERM) {
        signals.push(libc::SIGTERM);
    }
    if signals.is_empty() {
        return Ok(());
    }
    if let Some(sig) = pop_pending_signal(&signals)? {
        log_debug!("Got {}, cancelling copy operation.", signal_to_string(sig));
        return Err(Errno::EINTR);
    }
    Ok(())
}

/// Moves on by `size`, with nothing in between.
fn create_hole(fd: BorrowedFd, size: libc::off_t) -> Result {
    let offset = seek(fd, 0, Whence::SeekCur)?;
    let end = seek(fd, 0, Whence::SeekEnd)?;
    if offset < end {
        let mode = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
        match fallocate(fd, mode, offset, size.min(end - offset)) {
            Err(e) if !errno_is_not_supported(e) => return Err(e),
            _ => {}
        }
    }
    if end - offset >= size {
        return seek(fd, offset + size, Whence::SeekSet).map(drop);
    }
    // The rest is after the end of the file.
    ftruncate(fd, offset + size)?;
    seek(fd, 0, Whence::SeekEnd).map(drop)
}

/// `EOPNOTSUPP` if the files cannot share blocks.
fn try_reflink_copy_bytes(
    fdf: BorrowedFd,
    fdt: BorrowedFd,
    max_bytes: u64,
    copy_flags: CopyFlags,
) -> Result<bool> {
    if max_bytes == 0 {
        return Err(Errno::EOPNOTSUPP);
    }
    let start = |fd, from_beginning| {
        if copy_flags.contains(from_beginning) {
            return Ok(0);
        }
        seek(fd, 0, Whence::SeekCur).map_err(|_e| Errno::EOPNOTSUPP)
    };
    let foffset = start(fdf, CopyFlags::SEEK0_SOURCE)?;
    let toffset = start(fdt, CopyFlags::SEEK0_TARGET)?;
    reflink_range(fdf, foffset as u64, fdt, toffset as u64, max_bytes)
        .map_err(|_e| Errno::EOPNOTSUPP)?;

    let limited = max_bytes != COPY_ALL;
    if limited {
        let n = max_bytes as libc::off_t;
        seek(fdf, foffset + n, Whence::SeekSet)?;
        seek(fdt, toffset + n, Whence::SeekSet)?;
    } else {
        let end = seek(fdf, 0, Whence::SeekEnd)?;
        if end < foffset {
            return Err(Errno::ESPIPE);
        }
        seek(fdt, toffset + (end - foffset), Whence::SeekSet)?;
    }
    if copy_flags.contains(CopyFlags::VERIFY_LINKED) {
        fd_verify_linked(fdf)?;
    }
    Ok(limited)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "the same arithmetic as in C, only shown as progress"
)]
fn per_second(bytes: u64, duration: Usec) -> u64 {
    (bytes as f64 / (duration as f64 / USEC_PER_SEC as f64)) as u64
}

/// Copies at most `max_bytes` from where the descriptors are, in the best way there is. Returns
/// false if the source ended before the limit. If writing fails, what was read already is put into
/// `remains`.
pub fn copy_bytes_full(
    fdf: BorrowedFd,
    fdt: BorrowedFd,
    max_bytes: u64,
    copy_flags: CopyFlags,
    remains: Option<&mut Vec<u8>>,
    mut progress: Option<&mut CopyProgressBytes>,
) -> Result<bool> {
    let reopen = OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    let fdf_opened = fd_reopen_condition(fdf, reopen | OFlag::O_RDONLY, OFlag::O_PATH)?;
    let fdf = fdf_opened.as_ref().map_or(fdf, |fd| fd.as_fd());
    let fdt_opened = fd_reopen_condition(fdt, reopen | OFlag::O_RDWR, OFlag::O_PATH)?;
    let fdt = fdt_opened.as_ref().map_or(fdt, |fd| fd.as_fd());
    if copy_flags.contains(CopyFlags::SEEK0_SOURCE) {
        seek(fdf, 0, Whence::SeekSet)?;
    }
    if copy_flags.contains(CopyFlags::SEEK0_TARGET) {
        seek(fdt, 0, Whence::SeekSet)?;
    }
    match try_reflink_copy_bytes(fdf, fdt, max_bytes, copy_flags) {
        Err(Errno::EOPNOTSUPP) => {}
        r => return r,
    }

    let start_timestamp = now(libc::CLOCK_MONOTONIC);
    let (mut try_cfr, mut try_sendfile) = (true, true);
    let mut copied_total = 0u64;
    let mut max_bytes = max_bytes;
    while max_bytes > 0 {
        look_for_signals(copy_flags)?;

        // sendfile() refuses to go beyond that offset.
        let limit = isize::MAX as u64;
        let mut m = if try_sendfile {
            limit - copied_total
        } else {
            limit
        }
        .min(max_bytes);
        if progress.is_some() {
            m = m.min(PROGRESS_STEP_SIZE);
        }

        if copy_flags.contains(CopyFlags::HOLES) {
            let c = seek(fdf, 0, Whence::SeekCur)?;
            let data = match seek(fdf, c, Whence::SeekData) {
                // Nothing but a hole until the end.
                Err(Errno::ENXIO) => seek(fdf, 0, Whence::SeekEnd)?,
                r => r?,
            };
            if data > c {
                let n = max_bytes.min((data - c) as u64);
                create_hole(fdt, n as libc::off_t)?;
                if max_bytes != COPY_ALL {
                    max_bytes -= n;
                    if max_bytes == 0 {
                        break;
                    }
                }
                m = m.min(max_bytes);
            }
            let hole = match seek(fdf, data, Whence::SeekHole) {
                Err(Errno::ENXIO) => break,
                r => r?,
            };
            if hole == data {
                // The end, or somebody punches holes right now. Copying a byte shows which.
                m = 1;
            } else {
                seek(fdf, data, Whence::SeekSet)?;
                m = m.min((hole - data) as u64);
            }
        }

        let mut copied = None;
        if try_cfr {
            match try_copy_file_range(fdf, fdt, m as usize) {
                Ok(0) if copied_total > 0 => break,
                // Either the file is empty, or in /proc/ or /sys/, where this does nothing without
                // saying so.
                Ok(0) => (try_cfr, try_sendfile) = (false, false),
                Ok(n) => copied = Some(n),
                Err(
                    Errno::EINVAL | Errno::ENOSYS | Errno::EXDEV | Errno::EBADF | Errno::EOPNOTSUPP,
                ) => {
                    try_cfr = false;
                }
                Err(e) => return Err(e),
            }
        }
        if copied.is_none() && try_sendfile {
            match sendfile(fdt, fdf, m as usize) {
                Ok(0) if copied_total > 0 => break,
                Ok(0) | Err(Errno::EINVAL | Errno::ENOSYS) => try_sendfile = false,
                Ok(n) => copied = Some(n),
                Err(e) => return Err(e),
            }
        }
        let n = match copied {
            Some(n) => n,
            None => {
                let mut buf = vec![0u8; (m as usize).min(COPY_BUFFER_SIZE)];
                let n = nix::unistd::read(fdf, &mut buf)?;
                if n == 0 {
                    break;
                }
                let mut p = &buf[..n];
                while !p.is_empty() {
                    match nix::unistd::write(fdt, p) {
                        Ok(k) => p = &p[k..],
                        Err(e) => {
                            if let Some(remains) = remains {
                                *remains = p.to_vec();
                            }
                            return Err(e);
                        }
                    }
                }
                n
            }
        } as u64;

        copied_total += n;
        if copied_total > limit - COPY_BUFFER_SIZE as u64 {
            try_sendfile = false;
        }
        if let Some(progress) = &mut progress {
            let d = usec_sub_unsigned(now(libc::CLOCK_MONOTONIC), start_timestamp);
            let bps = (d > USEC_PER_SEC * 3).then(|| per_second(copied_total, d));
            progress(n, bps)?;
        }
        if max_bytes != COPY_ALL {
            max_bytes -= n;
        }
    }

    if copy_flags.contains(CopyFlags::VERIFY_LINKED) {
        fd_verify_linked(fdf)?;
    }
    if copy_flags.contains(CopyFlags::TRUNCATE) {
        ftruncate(fdt, seek(fdt, 0, Whence::SeekCur)?)?;
    }
    Ok(max_bytes == 0)
}

pub fn copy_bytes(
    fdf: BorrowedFd,
    fdt: BorrowedFd,
    max_bytes: u64,
    copy_flags: CopyFlags,
) -> Result<bool> {
    copy_bytes_full(fdf, fdt, max_bytes, copy_flags, None, None)
}

/// Access and modification time, but not later than the limit. Dates before 1970 are left alone.
fn clamp_inode_times(st: &FileStat, ts_clamp: Usec) -> [libc::timespec; 2] {
    let clamp = |tv_sec, tv_nsec| {
        let ts = libc::timespec { tv_sec, tv_nsec };
        if tv_sec < 0 || timespec_load(&ts) <= ts_clamp {
            ts
        } else {
            timespec_store(ts_clamp)
        }
    };
    [
        clamp(st.st_atime, st.st_atime_nsec),
        clamp(st.st_mtime, st.st_mtime_nsec),
    ]
}

fn futimens(fd: BorrowedFd, ts: &[libc::timespec; 2]) -> Result {
    // SAFETY: the timestamps outlive the call.
    Errno::result(unsafe { libc::futimens(fd.as_raw_fd(), ts.as_ptr()) }).map(drop)
}

fn clamp_utimensat(dt: BorrowedFd, to: &str, st: &FileStat, ts_clamp: Usec) -> Result {
    let times = clamp_inode_times(st, ts_clamp);
    let to = CString::new(to).map_err(|_e| Errno::EINVAL)?;
    // SAFETY: path and timestamps outlive the call.
    Errno::result(unsafe {
        libc::utimensat(
            dt.as_raw_fd(),
            to.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })
    .map(drop)
}

fn fchown_raw(fd: BorrowedFd, uid: libc::uid_t, gid: libc::gid_t) -> Result {
    // SAFETY: takes no pointers.
    Errno::result(unsafe { libc::fchown(fd.as_raw_fd(), uid, gid) }).map(drop)
}

fn fchmodat_nofollow(dt: BorrowedFd, to: &str, mode: libc::mode_t) -> Result {
    let mode = Mode::from_bits_truncate(mode);
    nix::sys::stat::fchmodat(dt, to, mode, nix::sys::stat::FchmodatFlags::NoFollowSymlink)
}

fn is_kind(st: &FileStat, kind: libc::mode_t) -> bool {
    st.st_mode & libc::S_IFMT == kind
}

/// Finds out which inodes are the same file. What has more than one name is linked into a temporary
/// directory next to the copy, under a name made from the numbers of the original. That scales
/// better than memory, and only happens if there are such files at all.
struct HardlinkContext {
    dir_fd: OnceCell<OwnedFd>,
    /// `None` is the working directory.
    parent_fd: Option<OwnedFd>,
    subdir: String,
}

impl HardlinkContext {
    fn new(dt: BorrowedFd, to: &str) -> Result<Self> {
        let subdir = if to.is_empty() {
            tempfn_random("hardlink", None)?
        } else {
            tempfn_random_child(Some(to), Some("hardlink"))?
        };
        let parent_fd = if is_fdcwd(dt) {
            None
        } else {
            Some(fd_dup(dt)?)
        };
        Ok(Self {
            dir_fd: OnceCell::new(),
            parent_fd,
            subdir,
        })
    }

    fn parent(&self) -> BorrowedFd<'_> {
        self.parent_fd.as_ref().map_or(AT_FDCWD, |fd| fd.as_fd())
    }

    fn name(st: &FileStat) -> String {
        format!(
            "{}:{}:{}",
            libc::major(st.st_dev),
            libc::minor(st.st_dev),
            st.st_ino
        )
    }

    /// Links the copy that was made of the inode before, if there is one.
    fn try_hardlink(&self, st: &FileStat, dt: BorrowedFd, to: &str) -> bool {
        let Some(dir_fd) = self.dir_fd.get().filter(|_| st.st_nlink > 1) else {
            return false;
        };
        let dev_ino = Self::name(st);
        match linkat(dir_fd, dev_ino.as_str(), dt, to, LinkatFlags::empty()) {
            Ok(()) => return true,
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to hardlink {dev_ino} to {to}, ignoring");
            }
        }
        false
    }

    fn memorize(&self, st: &FileStat, dt: BorrowedFd, to: &str) -> Result {
        if st.st_nlink <= 1 {
            return Ok(());
        }
        let dir_fd = match self.dir_fd.get() {
            Some(fd) => fd,
            None => {
                let fd = open_mkdir_at(
                    self.parent(),
                    &self.subdir,
                    OFlag::O_EXCL | OFlag::O_CLOEXEC,
                    0o700,
                )?;
                self.dir_fd.get_or_init(|| fd)
            }
        };
        let dev_ino = Self::name(st);
        if let Err(e) = linkat(dt, to, dir_fd, dev_ino.as_str(), LinkatFlags::empty()) {
            log_debug_errno!(e, "Failed to hardlink {to} to {dev_ino}, ignoring");
        }
        Ok(())
    }
}

impl Drop for HardlinkContext {
    fn drop(&mut self) {
        let Some(dir_fd) = self.dir_fd.take() else {
            return;
        };
        let subdir = self.subdir.as_str();
        // It may have been read already.
        if let Err(e) = lseek(&dir_fd, 0, Whence::SeekSet) {
            log_debug_errno!(e, "Failed to lseek on file descriptor, ignoring");
        }
        if let Err(e) = rm_rf_children(dir_fd, RemoveFlags::PHYSICAL, None) {
            log_debug_errno!(
                e,
                "Failed to remove hardlink store ({subdir}) contents, ignoring"
            );
        }
        if let Err(e) = unlinkat(self.parent(), subdir, UnlinkatFlags::RemoveDir) {
            log_debug_errno!(
                e,
                "Failed to remove hardlink store ({subdir}) directory, ignoring"
            );
        }
    }
}

/// Whether the copy should not use copy on write either.
fn source_is_nocow(fdf: BorrowedFd, from: &str) -> Result<bool> {
    match read_attr_at(fdf, from) {
        Ok(attrs) => Ok(attrs & FS_NOCOW_FL != 0),
        // The latter is what symlinks yield.
        Err(e) if errno_is_ioctl_not_supported(e) || e == Errno::ELOOP => Ok(false),
        Err(e) => Err(e),
    }
}

/// Enables fs-verity with the parameters of the source, if that has it. `ESOCKTNOSUPPORT` if a file
/// system does not support it. The descriptor is replaced by one for reading, since the kernel
/// refuses this while somebody can write.
fn copy_fs_verity(fdf: BorrowedFd, fdt: &mut OwnedFd) -> Result {
    const FS_IOC_READ_VERITY_METADATA: libc::Ioctl = 0xc028_6687;
    const FS_IOC_ENABLE_VERITY: libc::Ioctl = 0x4080_6685;
    const FS_VERITY_METADATA_TYPE_DESCRIPTOR: u64 = 2;

    #[repr(C)]
    struct ReadMetadataArg {
        metadata_type: u64,
        offset: u64,
        length: u64,
        buf_ptr: u64,
        reserved: u64,
    }
    #[repr(C)]
    struct EnableArg {
        version: u32,
        hash_algorithm: u32,
        block_size: u32,
        salt_size: u32,
        salt_ptr: u64,
        sig_size: u32,
        reserved1: u32,
        sig_ptr: u64,
        reserved2: [u64; 11],
    }
    let unsupported = |e| {
        if errno_is_not_supported(e) {
            Errno::ESOCKTNOSUPPORT
        } else {
            e
        }
    };

    fd_verify_regular(fdf)?;
    // struct fsverity_descriptor: version, hash_algorithm, log_blocksize, salt_size, 4 bytes
    // reserved, data_size, 64 bytes root_hash, 32 bytes salt, reserved.
    let mut desc = [0u8; 256];
    let read_arg = ReadMetadataArg {
        metadata_type: FS_VERITY_METADATA_TYPE_DESCRIPTOR,
        offset: 0,
        length: desc.len() as u64,
        buf_ptr: desc.as_mut_ptr() as u64,
        reserved: 0,
    };
    // SAFETY: the buffer is as large as the argument says.
    match Errno::result(unsafe {
        libc::ioctl(
            fdf.as_raw_fd(),
            FS_IOC_READ_VERITY_METADATA,
            &raw const read_arg,
        )
    }) {
        Ok(_) => {}
        Err(Errno::ENODATA) => return Ok(()),
        Err(e) => {
            return Err(unsupported(log_error_errno!(
                e,
                "Failed to read fs-verity metadata from source file"
            )));
        }
    }

    fd_verify_regular(fdt.as_fd())?;
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    if let Some(reopened) =
        fd_reopen_condition(fdt.as_fd(), flags, OFlag::O_ACCMODE | OFlag::O_PATH)?
    {
        *fdt = reopened;
    }
    let salt = &desc[80..112];
    let enable_arg = EnableArg {
        version: desc[0].into(),
        hash_algorithm: desc[1].into(),
        block_size: 1u32.checked_shl(desc[2].into()).ok_or(Errno::EINVAL)?,
        salt_size: desc[3].into(),
        salt_ptr: salt.as_ptr() as u64,
        sig_size: 0,
        reserved1: 0,
        sig_ptr: 0,
        reserved2: [0; 11],
    };
    // SAFETY: the argument and the salt it points to outlive the call.
    Errno::result(unsafe {
        libc::ioctl(fdt.as_raw_fd(), FS_IOC_ENABLE_VERITY, &raw const enable_arg)
    })
    .map(drop)
    .map_err(|e| unsupported(log_error_errno!(e, "Failed to set fs-verity metadata")))
}

/// How to copy a tree, see [`copy_tree_at_full`].
#[derive(Default)]
pub struct CopyTreeOptions<'a> {
    /// Instead of the owner of the source.
    pub override_uid: Option<libc::uid_t>,
    pub override_gid: Option<libc::gid_t>,
    pub flags: CopyFlags,
    /// The latest timestamp for anything that is created, like `$SOURCE_DATE_EPOCH`.
    pub ts_clamp: Option<Usec>,
    pub denylist: Option<&'a HashMap<InodeKey, DenyType>>,
    /// Which directories to make subvolumes.
    pub subvolumes: Option<&'a HashMap<InodeKey, BtrfsSubvolFlags>>,
    pub progress_path: Option<&'a mut CopyProgressPath<'a>>,
    pub progress_bytes: Option<&'a mut CopyProgressBytes<'a>>,
}

/// An entry of a directory: the original and its copy to be.
#[derive(Clone, Copy)]
struct Item<'a> {
    df: BorrowedFd<'a>,
    /// Empty for the inode of the descriptor.
    from: &'a str,
    st: &'a FileStat,
    dt: BorrowedFd<'a>,
    to: &'a str,
}

/// For messages about something without a name.
fn quoted(from: &str) -> String {
    if from.is_empty() {
        String::new()
    } else {
        format!(" '{from}'")
    }
}

impl CopyTreeOptions<'_> {
    fn has(&self, flag: CopyFlags) -> bool {
        self.flags.contains(flag)
    }

    fn uid(&self, st: &FileStat) -> libc::uid_t {
        self.override_uid
            .filter(|u| uid_is_valid(*u))
            .unwrap_or(st.st_uid)
    }

    fn gid(&self, st: &FileStat) -> libc::gid_t {
        self.override_gid
            .filter(|g| gid_is_valid(*g))
            .unwrap_or(st.st_gid)
    }

    fn clamp(&self) -> Usec {
        self.ts_clamp.unwrap_or(USEC_INFINITY)
    }

    fn denied(&self, st: &FileStat) -> Option<DenyType> {
        self.denylist?.get(&InodeKey::from(st)).copied()
    }

    /// Creates the inode with the label it should have.
    fn create(&self, i: Item, create: impl FnOnce() -> Result) -> Result {
        if !self.has(CopyFlags::MAC_CREATE) {
            return create();
        }
        crate::label_util::label_ops_pre(i.dt, i.to, i.st.st_mode & libc::S_IFMT)?;
        let r = create();
        r.and(crate::label_util::label_ops_post(i.dt, i.to, r.is_ok()))
    }

    /// Whether a failure to create an inode of this type is to be ignored.
    fn is_graceful(&self, e: Errno, what: &str, from: &str) -> bool {
        if !self.has(CopyFlags::GRACEFUL_WARN)
            || !(errno_is_privilege(e) || errno_is_not_supported(e))
        {
            return false;
        }
        log_notice_errno!(e, "Failed to copy {what}{}, ignoring", quoted(from));
        true
    }

    fn copy_symlink(&self, i: Item) -> Result {
        let target = readlinkat_malloc(i.df, i.from)?;
        match self.create(i, || symlinkat(target.as_str(), i.dt, i.to)) {
            Err(e) if self.is_graceful(e, "symlink", i.from) => return Ok(()),
            r => r?,
        }
        let r = fchownat_nofollow(i.dt, i.to, self.uid(i.st), self.gid(i.st));
        let _ = copy_xattr(i.df, i.from, i.dt, i.to, self.flags);
        let _ = clamp_utimensat(i.dt, i.to, i.st, self.clamp());
        r
    }

    fn copy_regular(&mut self, i: Item, hardlinks: Option<&HardlinkContext>) -> Result {
        if hardlinks.is_some_and(|c| c.try_hardlink(i.st, i.dt, i.to)) {
            return Ok(());
        }
        let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NOFOLLOW;
        let fdf = xopenat_full(i.df, i.from, flags, XOpenFlags::REGULAR, 0)?;
        let flags = OFlag::O_WRONLY
            | OFlag::O_CREAT
            | OFlag::O_EXCL
            | OFlag::O_CLOEXEC
            | OFlag::O_NOCTTY
            | OFlag::O_NOFOLLOW;
        let mode = Mode::from_bits_truncate(i.st.st_mode & 0o7777);
        let mut created = None;
        self.create(i, || {
            created = Some(openat(i.dt, i.to, flags, mode)?);
            Ok(())
        })?;
        let mut fdt = created.ok_or(Errno::EBADF)?;
        if source_is_nocow(fdf.as_fd(), "")? {
            let _ = chattr_fd(fdt.as_fd(), FS_NOCOW_FL, FS_NOCOW_FL);
        }

        let r = self.copy_regular_contents(i, fdf.as_fd(), &mut fdt);
        match r {
            // Something went wrong with owner or mode, but the file is there.
            Ok(r) => {
                drop(fdt);
                if let Some(c) = hardlinks {
                    let _ = c.memorize(i.st, i.dt, i.to);
                }
                r
            }
            // Removed while we copied it, which leaves what we have.
            Err(Errno::EIDRM) if self.has(CopyFlags::VERIFY_LINKED) => Err(Errno::EIDRM),
            Err(e) => {
                let _ = unlinkat(i.dt, i.to, UnlinkatFlags::NoRemoveDir);
                Err(e)
            }
        }
    }

    /// The outer error means that the file is of no use.
    fn copy_regular_contents(
        &mut self,
        i: Item,
        fdf: BorrowedFd,
        fdt: &mut OwnedFd,
    ) -> Result<Result> {
        let flags = self.flags;
        let progress = self
            .progress_bytes
            .as_mut()
            .map(|p| &mut **p as &mut CopyProgressBytes);
        copy_bytes_full(fdf, fdt.as_fd(), COPY_ALL, flags, None, progress)?;
        let chown = fchown_raw(fdt.as_fd(), self.uid(i.st), self.gid(i.st));
        // Afterwards, since changing the owner drops some bits.
        let chmod = fchmod(&*fdt, Mode::from_bits_truncate(i.st.st_mode & 0o7777));
        let mut r = chmod.and(chown);
        let _ = futimens(fdt.as_fd(), &clamp_inode_times(i.st, self.clamp()));
        let _ = copy_xattr(fdf, "", fdt.as_fd(), "", self.flags);
        if self.has(CopyFlags::VERIFY_LINKED) {
            fd_verify_linked(fdf)?;
            r = Ok(());
        }
        if self.has(CopyFlags::PRESERVE_FS_VERITY) {
            copy_fs_verity(fdf, fdt)?;
        }
        if self.has(CopyFlags::FSYNC) {
            fsync(&*fdt)?;
        }
        Ok(r)
    }

    /// FIFOs, sockets and device nodes.
    fn copy_node(&self, i: Item, hardlinks: Option<&HardlinkContext>) -> Result {
        if hardlinks.is_some_and(|c| c.try_hardlink(i.st, i.dt, i.to)) {
            return Ok(());
        }
        let mode = Mode::from_bits_truncate(i.st.st_mode & 0o7777);
        let (what, r) = if is_kind(i.st, libc::S_IFIFO) {
            ("fifo", self.create(i, || mkfifoat(i.dt, i.to, mode)))
        } else {
            let kind = SFlag::from_bits_truncate(i.st.st_mode);
            (
                "node",
                self.create(i, || mknodat(i.dt, i.to, kind, mode, i.st.st_rdev)),
            )
        };
        match r {
            Err(e) if self.is_graceful(e, what, i.from) => return Ok(()),
            r => r?,
        }
        let chown = fchownat_nofollow(i.dt, i.to, self.uid(i.st), self.gid(i.st));
        let r = fchmodat_nofollow(i.dt, i.to, i.st.st_mode & 0o7777).and(chown);
        let _ = clamp_utimensat(i.dt, i.to, i.st, self.clamp());
        if let Some(c) = hardlinks {
            let _ = c.memorize(i.st, i.dt, i.to);
        }
        r
    }

    fn copy_leaf(&mut self, i: Item, hardlinks: Option<&HardlinkContext>) -> Result {
        match i.st.st_mode & libc::S_IFMT {
            libc::S_IFREG => self.copy_regular(i, hardlinks),
            libc::S_IFLNK => self.copy_symlink(i),
            libc::S_IFIFO | libc::S_IFBLK | libc::S_IFCHR | libc::S_IFSOCK => {
                self.copy_node(i, hardlinks)
            }
            _ => Err(Errno::EOPNOTSUPP),
        }
    }

    fn copy_generic(
        &mut self,
        i: Item,
        original_device: libc::dev_t,
        depth_left: u32,
        hardlinks: Option<&HardlinkContext>,
        display_path: Option<&str>,
    ) -> Result<Option<OwnedFd>> {
        if is_kind(i.st, libc::S_IFDIR) {
            let depth_left = depth_left.saturating_sub(1);
            return self.copy_directory(i, original_device, depth_left, hardlinks, display_path);
        }
        // Only a directory may be given by its descriptor alone.
        if i.to.is_empty() {
            return Err(Errno::ENOTDIR);
        }
        let name = if i.from.is_empty() {
            "file to copy"
        } else {
            i.from
        };
        match self.denied(i.st) {
            Some(DenyType::Inode) => {
                log_debug!("{name} is in the denylist, ignoring");
                return Ok(None);
            }
            Some(DenyType::Contents) => {
                log_debug!(
                    "{name} is configured to have its contents excluded, but is not a directory"
                );
            }
            None => {}
        }
        let mut r = self.copy_leaf(i, hardlinks);
        if r == Err(Errno::EEXIST)
            && self.has(CopyFlags::REPLACE)
            && unlinkat(i.dt, i.to, UnlinkatFlags::NoRemoveDir).is_ok()
        {
            r = self.copy_leaf(i, hardlinks);
        }
        r.map(|()| None)
    }

    /// Returns the copy if it is to be locked.
    fn copy_directory(
        &mut self,
        i: Item,
        original_device: libc::dev_t,
        depth_left: u32,
        hardlinks: Option<&HardlinkContext>,
        display_path: Option<&str>,
    ) -> Result<Option<OwnedFd>> {
        if depth_left == 0 {
            return Err(Errno::ENAMETOOLONG);
        }
        let directory = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
        let nofollow = |name: &str| {
            if name.is_empty() {
                OFlag::empty()
            } else {
                OFlag::O_NOFOLLOW
            }
        };
        let fdf = xopenat(i.df, i.from, directory | nofollow(i.from))?;

        let mut our_hardlinks = None;
        if hardlinks.is_none() && self.has(CopyFlags::HARDLINKS) {
            our_hardlinks = Some(HardlinkContext::new(i.dt, i.to)?);
        }

        let exists = match dir_is_empty_at(i.dt, i.to, false) {
            Err(Errno::ENOENT) => false,
            Err(e) => return Err(e),
            Ok(empty) => {
                if !self.has(CopyFlags::MERGE) && !(empty && self.has(CopyFlags::MERGE_EMPTY)) {
                    return Err(Errno::EEXIST);
                }
                true
            }
        };

        let mut xopen_flags = XOpenFlags::empty();
        xopen_flags.set(XOpenFlags::LABEL, self.has(CopyFlags::MAC_CREATE));
        if let Some(f) = self.subvolumes.and_then(|s| s.get(&InodeKey::from(i.st))) {
            xopen_flags |= XOpenFlags::SUBVOLUME;
            xopen_flags.set(XOpenFlags::NOCOW, f.contains(BtrfsSubvolFlags::NODATACOW));
        }
        let create = if exists {
            OFlag::empty()
        } else {
            OFlag::O_CREAT | OFlag::O_EXCL
        };
        let lock = self.has(CopyFlags::LOCK_BSD);
        let fdt = xopenat_lock_full(
            i.dt,
            i.to,
            directory | nofollow(i.to) | create,
            xopen_flags,
            i.st.st_mode & 0o7777,
            if lock { LockType::Bsd } else { LockType::None },
            libc::LOCK_EX,
        )?;
        let old_times = match exists && self.has(CopyFlags::RESTORE_DIRECTORY_TIMESTAMPS) {
            true => Some(clamp_inode_times(&fstat(&fdt)?, USEC_INFINITY)),
            false => None,
        };

        let mut ret = Ok(());
        if self.denied(i.st) == Some(DenyType::Contents) {
            let name = if i.from.is_empty() {
                "file to copy"
            } else {
                i.from
            };
            log_debug!("{name} is in the denylist, not recursing");
        } else {
            let hardlinks = hardlinks.or(our_hardlinks.as_ref());
            // Only the topmost directory is locked.
            let flags = self.flags;
            self.flags.remove(CopyFlags::LOCK_BSD);
            let r = self.copy_children(
                i.from,
                fdf.as_fd(),
                fdt.as_fd(),
                original_device,
                depth_left,
                hardlinks,
                display_path,
            );
            self.flags = flags;
            ret = r?;
        }

        // These change timestamps, so the temporary directory has to go first.
        if self.has(CopyFlags::MERGE_APPLY_STAT) || !exists {
            ret = ret.and(fchown_raw(fdt.as_fd(), self.uid(i.st), self.gid(i.st)));
            ret = ret.and(fchmod(
                &fdt,
                Mode::from_bits_truncate(i.st.st_mode & 0o7777),
            ));
            drop(our_hardlinks);
            let _ = copy_xattr(fdf.as_fd(), "", fdt.as_fd(), "", self.flags);
            let _ = futimens(fdt.as_fd(), &clamp_inode_times(i.st, self.clamp()));
        } else if let Some(times) = old_times {
            drop(our_hardlinks);
            let _ = futimens(fdt.as_fd(), &times);
        }
        if self.has(CopyFlags::FSYNC_FULL) {
            fsync(&fdt)?;
        }
        ret?;
        Ok(lock.then_some(fdt))
    }

    /// The outer error means to give up, the inner one is the first about a single entry. In
    /// alphabetical order, so that the result does not depend on the file system.
    #[expect(
        clippy::too_many_arguments,
        reason = "part of fd_copy_directory(), which has 18 in C"
    )]
    fn copy_children(
        &mut self,
        from: &str,
        fdf: BorrowedFd,
        fdt: BorrowedFd,
        original_device: libc::dev_t,
        depth_left: u32,
        hardlinks: Option<&HardlinkContext>,
        display_path: Option<&str>,
    ) -> Result<Result> {
        let mut ret = Ok(());
        for de in readdir_all(fdf, RecurseDirFlags::SORT)? {
            look_for_signals(self.flags)?;
            let Some(name) = de.name() else {
                ret = ret.and(Err(Errno::EILSEQ));
                continue;
            };
            let buf = match xfstatat(fdf, name, false) {
                Ok(buf) => buf,
                Err(e) => {
                    ret = ret.and(Err(e));
                    continue;
                }
            };
            let child_path =
                display_path.map_or_else(|| name.to_owned(), |p| path_join(&[p, name]));
            if let Some(progress_path) = &mut self.progress_path {
                progress_path(&child_path, &buf)?;
            }
            if self.denied(&buf) == Some(DenyType::Inode) {
                log_debug!(
                    "{from}{}{name} is in the denylist, ignoring",
                    if from.is_empty() { "" } else { "/" }
                );
                continue;
            }
            // Only for directories, since for anything else overlayfs returns the device of the
            // file system it is from.
            if is_kind(&buf, libc::S_IFDIR)
                && self.has(CopyFlags::SAME_MOUNT)
                && (buf.st_dev != original_device || is_mount_point_at(fdf, name, 0)?)
            {
                continue;
            }

            let item = Item {
                df: fdf,
                from: name,
                st: &buf,
                dt: fdt,
                to: name,
            };
            match self.copy_generic(
                item,
                original_device,
                depth_left - 1,
                hardlinks,
                Some(&child_path),
            ) {
                Err(e @ (Errno::EINTR | Errno::ENOSPC | Errno::ESOCKTNOSUPPORT)) => return Err(e),
                Err(Errno::EEXIST) if self.has(CopyFlags::MERGE) => {}
                r => ret = ret.and(r.map(drop)),
            }
        }
        Ok(ret)
    }
}

/// Copies any inode, and if it is a directory everything in it. Continues after most errors, and
/// returns the first one. Entries whose name is not UTF-8 are `EILSEQ`. Without a name on either side
/// this is about the directory of the descriptor.
pub fn copy_tree_at_full(
    fdf: BorrowedFd,
    from: &str,
    fdt: BorrowedFd,
    to: &str,
    options: &mut CopyTreeOptions,
) -> Result {
    let st = xfstatat(fdf, from, false)?;
    let item = Item {
        df: fdf,
        from,
        st: &st,
        dt: fdt,
        to,
    };
    options.copy_generic(item, st.st_dev, COPY_DEPTH_MAX, None, None)?;
    if is_kind(&st, libc::S_IFDIR) && options.has(CopyFlags::SYNCFS) {
        syncfs_path(fdt, to)?;
    } else if options
        .flags
        .intersects(CopyFlags::FSYNC_FULL | CopyFlags::SYNCFS)
    {
        fsync_parent_at(fdt, to)?;
    }
    Ok(())
}

pub fn copy_tree_at(
    fdf: BorrowedFd,
    from: &str,
    fdt: BorrowedFd,
    to: &str,
    override_uid: Option<libc::uid_t>,
    override_gid: Option<libc::gid_t>,
    flags: CopyFlags,
) -> Result {
    let mut options = CopyTreeOptions {
        override_uid,
        override_gid,
        flags,
        ..Default::default()
    };
    copy_tree_at_full(fdf, from, fdt, to, &mut options)
}

pub fn copy_tree(
    from: &str,
    to: &str,
    override_uid: Option<libc::uid_t>,
    override_gid: Option<libc::gid_t>,
    flags: CopyFlags,
) -> Result {
    copy_tree_at(
        AT_FDCWD,
        from,
        AT_FDCWD,
        to,
        override_uid,
        override_gid,
        flags,
    )
}

/// Like [`copy_tree_at_full`], but the source has to be a directory. Returns the copy if it is to be
/// locked.
pub fn copy_directory_at_full(
    dir_fdf: BorrowedFd,
    from: &str,
    dir_fdt: BorrowedFd,
    to: &str,
    options: &mut CopyTreeOptions,
) -> Result<Option<OwnedFd>> {
    let st = xfstatat(dir_fdf, from, false)?;
    stat_verify_directory(&st)?;
    let item = Item {
        df: dir_fdf,
        from,
        st: &st,
        dt: dir_fdt,
        to,
    };
    let fdt = options.copy_directory(item, st.st_dev, COPY_DEPTH_MAX, None, None)?;
    if options.has(CopyFlags::SYNCFS) {
        syncfs_path(dir_fdt, to)?;
    } else if options.has(CopyFlags::FSYNC_FULL) {
        fsync_parent_at(dir_fdt, to)?;
    }
    Ok(fdt)
}

pub fn copy_directory_at(
    dir_fdf: BorrowedFd,
    from: &str,
    dir_fdt: BorrowedFd,
    to: &str,
    override_uid: Option<libc::uid_t>,
    override_gid: Option<libc::gid_t>,
    flags: CopyFlags,
) -> Result<Option<OwnedFd>> {
    let mut options = CopyTreeOptions {
        override_uid,
        override_gid,
        flags,
        ..Default::default()
    };
    copy_directory_at_full(dir_fdf, from, dir_fdt, to, &mut options)
}

const SOURCE_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_NOCTTY);

/// Copies a regular file to an open one. Timestamps and attributes are only copied if that is a
/// regular one as well, and not /dev/null for example.
pub fn copy_file_fd_at_full(
    dir_fdf: BorrowedFd,
    from: &str,
    fdt: BorrowedFd,
    copy_flags: CopyFlags,
    progress_bytes: Option<&mut CopyProgressBytes>,
) -> Result {
    let fdf = xopenat_full(dir_fdf, from, SOURCE_FLAGS, XOpenFlags::REGULAR, 0)?;
    let fdf = fdf.as_fd();
    let st = fstat(fdt)?;
    copy_bytes_full(fdf, fdt, COPY_ALL, copy_flags, None, progress_bytes)?;
    if is_kind(&st, libc::S_IFREG) {
        let _ = copy_times(fdf, fdt, copy_flags);
        let _ = copy_xattr(fdf, "", fdt, "", copy_flags);
    }
    if copy_flags.contains(CopyFlags::VERIFY_LINKED) {
        fd_verify_linked(fdf)?;
    }
    if copy_flags.contains(CopyFlags::FSYNC_FULL) {
        fsync_full(fdt)?;
    } else if copy_flags.contains(CopyFlags::FSYNC) {
        fsync(fdt)?;
    }
    Ok(())
}

pub fn copy_file_fd_at(
    dir_fdf: BorrowedFd,
    from: &str,
    fdt: BorrowedFd,
    copy_flags: CopyFlags,
) -> Result {
    copy_file_fd_at_full(dir_fdf, from, fdt, copy_flags, None)
}

pub fn copy_file_fd(from: &str, fdt: BorrowedFd, copy_flags: CopyFlags) -> Result {
    copy_file_fd_at(AT_FDCWD, from, fdt, copy_flags)
}

/// File attributes a copy gets: those in `mask` are set to `flags`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CopyChattr {
    pub flags: u32,
    pub mask: u32,
}

impl CopyChattr {
    /// Takes over whether the source uses copy on write, unless the caller has an opinion.
    fn inherit_nocow(mut self, fdf: BorrowedFd, from: &str) -> Result<Self> {
        if self.mask & FS_NOCOW_FL == 0 && source_is_nocow(fdf, from)? {
            self.mask |= FS_NOCOW_FL;
            self.flags |= FS_NOCOW_FL;
        }
        Ok(self)
    }

    fn apply_early(self, fdt: BorrowedFd) {
        if self.mask & CHATTR_EARLY_FL != 0 {
            let _ = chattr_fd(fdt, self.flags, self.mask & CHATTR_EARLY_FL);
        }
    }

    fn apply_late(self, fdt: BorrowedFd, copy_flags: CopyFlags) {
        let nocow = if copy_flags.contains(CopyFlags::NOCOW_AFTER) {
            FS_NOCOW_FL
        } else {
            0
        };
        let mask = (self.mask & !CHATTR_EARLY_FL) | nocow;
        if mask != 0 {
            let _ = chattr_fd(fdt, self.flags | nocow, mask);
        }
    }
}

/// Copies a regular file. With `MODE_INVALID` the mode is that of the source; the umask is not
/// applied. Returns the copy if it is to be locked. After a failure it is removed if `O_EXCL`
/// guarantees that it is ours.
#[expect(clippy::too_many_arguments, reason = "the parameters are those of C")]
pub fn copy_file_at_full(
    dir_fdf: BorrowedFd,
    from: &str,
    dir_fdt: BorrowedFd,
    to: &str,
    open_flags: OFlag,
    mut mode: libc::mode_t,
    chattr: CopyChattr,
    copy_flags: CopyFlags,
    progress_bytes: Option<&mut CopyProgressBytes>,
) -> Result<Option<OwnedFd>> {
    let fdf = xopenat_full(dir_fdf, from, SOURCE_FLAGS, XOpenFlags::REGULAR, 0)?;
    let fdf = fdf.as_fd();
    if mode == MODE_INVALID {
        mode = fstat(fdf)?.st_mode;
    }
    let lock = copy_flags.contains(CopyFlags::LOCK_BSD);
    let mut xopen_flags = XOpenFlags::REGULAR;
    xopen_flags.set(
        XOpenFlags::LABEL,
        copy_flags.contains(CopyFlags::MAC_CREATE),
    );
    let fdt = {
        let _guard = UmaskGuard::new(0);
        xopenat_lock_full(
            dir_fdt,
            to,
            open_flags | OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
            xopen_flags,
            mode,
            if lock { LockType::Bsd } else { LockType::None },
            libc::LOCK_EX,
        )?
    };
    let chattr = chattr.inherit_nocow(fdf, "")?;
    chattr.apply_early(fdt.as_fd());

    let r = (|| {
        let target = fdt.as_fd();
        copy_bytes_full(
            fdf,
            target,
            COPY_ALL,
            copy_flags & !CopyFlags::LOCK_BSD,
            None,
            progress_bytes,
        )?;
        let _ = copy_times(fdf, target, copy_flags);
        let _ = copy_xattr(fdf, "", target, "", copy_flags);
        if copy_flags.contains(CopyFlags::VERIFY_LINKED) {
            fd_verify_linked(fdf)?;
        }
        chattr.apply_late(target, copy_flags);
        if copy_flags.intersects(CopyFlags::FSYNC | CopyFlags::FSYNC_FULL) {
            fsync(target)?;
        }
        if copy_flags.contains(CopyFlags::FSYNC_FULL) {
            fsync_parent_at(dir_fdt, to)?;
        }
        Ok(())
    })();
    if let Err(e) = r {
        if open_flags.contains(OFlag::O_EXCL) {
            let _ = unlinkat(dir_fdt, to, UnlinkatFlags::NoRemoveDir);
        }
        return Err(e);
    }
    Ok(lock.then_some(fdt))
}

pub fn copy_file_at(
    dir_fdf: BorrowedFd,
    from: &str,
    dir_fdt: BorrowedFd,
    to: &str,
    open_flags: OFlag,
    mode: libc::mode_t,
    copy_flags: CopyFlags,
) -> Result<Option<OwnedFd>> {
    let chattr = CopyChattr::default();
    copy_file_at_full(
        dir_fdf, from, dir_fdt, to, open_flags, mode, chattr, copy_flags, None,
    )
}

pub fn copy_file(
    from: &str,
    to: &str,
    open_flags: OFlag,
    mode: libc::mode_t,
    copy_flags: CopyFlags,
) -> Result<Option<OwnedFd>> {
    copy_file_at(AT_FDCWD, from, AT_FDCWD, to, open_flags, mode, copy_flags)
}

/// Copies a regular file so that nobody ever sees a part of it. Without `REPLACE` an existing target
/// is `EEXIST`.
#[expect(clippy::too_many_arguments, reason = "the parameters are those of C")]
pub fn copy_file_atomic_at_full(
    dir_fdf: BorrowedFd,
    from: &str,
    dir_fdt: BorrowedFd,
    to: &str,
    mode: libc::mode_t,
    chattr: CopyChattr,
    copy_flags: CopyFlags,
    progress_bytes: Option<&mut CopyProgressBytes>,
) -> Result {
    let label = copy_flags.contains(CopyFlags::MAC_CREATE);
    if label {
        crate::label_util::label_ops_pre(dir_fdt, to, libc::S_IFREG)?;
    }
    let opened = open_tmpfile_linkable_at(dir_fdt, to, OFlag::O_WRONLY | OFlag::O_CLOEXEC);
    if label && opened.is_err() {
        let _ = crate::label_util::label_ops_post(dir_fdt, to, false);
    }
    let (fdt, t) = opened?;
    let mut t = TmpfileCleanup::new(dir_fdt, t);
    if label {
        crate::label_util::label_ops_post(fdt.as_fd(), "", true)?;
    }
    let chattr = chattr.inherit_nocow(dir_fdf, from)?;
    chattr.apply_early(fdt.as_fd());

    copy_file_fd_at_full(dir_fdf, from, fdt.as_fd(), copy_flags, progress_bytes)?;
    fchmod(&fdt, Mode::from_bits_truncate(mode))?;
    if copy_flags.intersects(CopyFlags::FSYNC | CopyFlags::FSYNC_FULL) {
        fsync(&fdt)?;
    }
    let replace = copy_flags.contains(CopyFlags::REPLACE);
    let link_flags = if replace {
        LinkTmpfileFlags::REPLACE
    } else {
        LinkTmpfileFlags::empty()
    };
    link_tmpfile_at(fdt.as_fd(), dir_fdt, t.path(), to, link_flags)?;
    t.disarm();
    chattr.apply_late(fdt.as_fd(), copy_flags);

    if copy_flags.contains(CopyFlags::FSYNC_FULL) {
        // If this replaced something, removing it would lose that as well.
        fsync_parent_at(dir_fdt, to).inspect_err(|_| {
            if !replace {
                let _ = unlinkat(dir_fdt, to, UnlinkatFlags::NoRemoveDir);
            }
        })?;
    }
    Ok(())
}

pub fn copy_file_atomic_at(
    dir_fdf: BorrowedFd,
    from: &str,
    dir_fdt: BorrowedFd,
    to: &str,
    mode: libc::mode_t,
    copy_flags: CopyFlags,
) -> Result {
    copy_file_atomic_at_full(
        dir_fdf,
        from,
        dir_fdt,
        to,
        mode,
        CopyChattr::default(),
        copy_flags,
        None,
    )
}

pub fn copy_file_atomic(from: &str, to: &str, mode: libc::mode_t, copy_flags: CopyFlags) -> Result {
    copy_file_atomic_at(AT_FDCWD, from, AT_FDCWD, to, mode, copy_flags)
}

/// Access and modification time, and with `CRTIME` that of creation, none of them later than the
/// limit.
pub fn copy_times_full(
    fdf: BorrowedFd,
    fdt: BorrowedFd,
    flags: CopyFlags,
    ts_clamp: Usec,
) -> Result {
    futimens(fdt, &clamp_inode_times(&fstat(fdf)?, ts_clamp))?;
    if flags.contains(CopyFlags::CRTIME)
        && let Ok(crtime) = fd_getcrtime(fdf)
    {
        let _ = fd_setcrtime(fdt, crtime.min(ts_clamp));
    }
    Ok(())
}

pub fn copy_times(fdf: BorrowedFd, fdt: BorrowedFd, flags: CopyFlags) -> Result {
    copy_times_full(fdf, fdt, flags, USEC_INFINITY)
}

pub fn copy_access(fdf: BorrowedFd, fdt: BorrowedFd) -> Result {
    fchmod(fdt, Mode::from_bits_truncate(fstat(fdf)?.st_mode & 0o7777))
}

pub fn copy_owner(fdf: BorrowedFd, fdt: BorrowedFd) -> Result {
    let st = fstat(fdf)?;
    fchown_raw(fdt, st.st_uid, st.st_gid)
}

/// Access mode and owner. The path of the target is for when /proc/ is not mounted.
pub fn copy_rights_with_fallback(
    fdf: BorrowedFd,
    fdt: BorrowedFd,
    patht: Option<&str>,
) -> Result<bool> {
    let st = fstat(fdf)?;
    fchmod_and_chown_with_fallback(fdt, patht, st.st_mode & 0o7777, st.st_uid, st.st_gid)
}

pub fn copy_rights(fdf: BorrowedFd, fdt: BorrowedFd) -> Result<bool> {
    copy_rights_with_fallback(fdf, fdt, None)
}

/// Only those in the user namespace, unless `ALL_XATTRS` is given.
pub fn copy_xattr(
    df: BorrowedFd,
    from: &str,
    dt: BorrowedFd,
    to: &str,
    copy_flags: CopyFlags,
) -> Result {
    let mut ret = Ok(());
    for p in listxattr_at_malloc(df, from, 0)? {
        if !copy_flags.contains(CopyFlags::ALL_XATTRS) && !p.starts_with("user.") {
            continue;
        }
        let value = match getxattr_at_malloc(df, from, &p, 0) {
            Err(Errno::ENODATA) => continue,
            r => r?,
        };
        ret = ret.and(xsetxattr_full(dt, to, 0, &p, &value, 0));
    }
    ret
}

/// Makes the target share all blocks of the source.
pub fn reflink(infd: BorrowedFd, outfd: BorrowedFd) -> Result {
    const FICLONE: libc::Ioctl = 0x4004_9409;
    // A driver may have another idea of what the number means.
    fd_verify_regular(outfd)?;
    // SAFETY: takes a number.
    Errno::result(unsafe { libc::ioctl(outfd.as_raw_fd(), FICLONE, infd.as_raw_fd()) }).map(drop)
}

/// [`COPY_ALL`] as size means until the end.
pub fn reflink_range(
    infd: BorrowedFd,
    in_offset: u64,
    outfd: BorrowedFd,
    out_offset: u64,
    size: u64,
) -> Result {
    const FICLONERANGE: libc::Ioctl = 0x4020_940d;
    #[repr(C)]
    struct FileCloneRange {
        src_fd: i64,
        src_offset: u64,
        src_length: u64,
        dest_offset: u64,
    }
    let size = if size == COPY_ALL { 0 } else { size };
    if in_offset == 0 && out_offset == 0 && size == 0 {
        return reflink(infd, outfd);
    }
    fd_verify_regular(outfd)?;
    let args = FileCloneRange {
        src_fd: infd.as_raw_fd().into(),
        src_offset: in_offset,
        src_length: size,
        dest_offset: out_offset,
    };
    // SAFETY: the structure outlives the call.
    Errno::result(unsafe { libc::ioctl(outfd.as_raw_fd(), FICLONERANGE, &raw const args) })
        .map(drop)
}

#[cfg(test)]
#[path = "tests/copy.rs"]
mod tests;
