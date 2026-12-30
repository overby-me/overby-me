//! `safe_close()` and its family are what dropping an `OwnedFd` does.

use crate::fs_util::readlinkat_bytes;
use crate::process_util::getpid_cached;
use crate::stat_util::proc_mounted;
use crate::{Errno, Result, errno};
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::sys::stat::Mode;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

/// Relative to the working directory.
pub const AT_FDCWD: BorrowedFd<'static> = nix::fcntl::AT_FDCWD;

/// Relative to the root directory. No kernel interface knows this value, only functions here that
/// say so. It is outside of the range of negative errno values, unlike `AT_FDCWD`.
// SAFETY: only -1 is forbidden for a BorrowedFd, and nobody passes this to the kernel as open file.
pub const XAT_FDROOT: BorrowedFd<'static> = unsafe { BorrowedFd::borrow_raw(-8192) };

pub const FDNAME_MAX: usize = 255;

pub fn is_fdcwd(fd: BorrowedFd) -> bool {
    fd.as_raw_fd() == libc::AT_FDCWD
}

pub fn is_fdroot(fd: BorrowedFd) -> bool {
    fd.as_raw_fd() == XAT_FDROOT.as_raw_fd()
}

/// Borrows a descriptor by number, e.g. standard input.
///
/// # Safety
/// The descriptor must stay open for as long as the result is used.
pub unsafe fn borrow_fd<'a>(fd: RawFd) -> BorrowedFd<'a> {
    // SAFETY: passed on to the caller.
    unsafe { BorrowedFd::borrow_raw(fd) }
}

/// Closes a descriptor that is only known by number, ignoring errors. Negative ones are fine.
///
/// # Safety
/// Nobody uses the descriptor any more.
pub unsafe fn safe_close(fd: RawFd) {
    if fd >= 0 {
        // SAFETY: passed on to the caller.
        unsafe { libc::close(fd) };
    }
}

fn status_flags(fd: BorrowedFd) -> Result<OFlag> {
    fcntl(fd, FcntlArg::F_GETFL).map(OFlag::from_bits_retain)
}

/// Returns whether the flag changed.
pub fn fd_nonblock(fd: BorrowedFd, nonblock: bool) -> Result<bool> {
    let flags = status_flags(fd)?;
    let mut nflags = flags;
    nflags.set(OFlag::O_NONBLOCK, nonblock);
    if nflags == flags {
        return Ok(false);
    }
    fcntl(fd, FcntlArg::F_SETFL(nflags))?;
    Ok(true)
}

/// The descriptors 0, 1 and 2, whether they are open or not.
pub fn stdio_fds() -> [BorrowedFd<'static>; 3] {
    // SAFETY: if one is closed, using it fails with EBADF.
    [0, 1, 2].map(|fd| unsafe { BorrowedFd::borrow_raw(fd) })
}

/// `O_NONBLOCK` left on standard input or output confuses programs that inherit them.
pub fn stdio_disable_nonblock() -> Result {
    let mut ret = Ok(());
    for fd in stdio_fds() {
        ret = ret.and(fd_nonblock(fd, false).map(drop));
    }
    ret
}

pub fn fd_cloexec(fd: BorrowedFd, cloexec: bool) -> Result {
    let flags = FdFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFD)?);
    let mut nflags = flags;
    nflags.set(FdFlag::FD_CLOEXEC, cloexec);
    if nflags != flags {
        fcntl(fd, FcntlArg::F_SETFD(nflags))?;
    }
    Ok(())
}

/// Skips negative descriptors. Returns the first error after having tried all.
pub fn fd_cloexec_many(fds: &[RawFd], cloexec: bool) -> Result {
    let mut ret = Ok(());
    for fd in fds.iter().filter(|fd| **fd >= 0) {
        // SAFETY: a closed descriptor yields EBADF.
        ret = ret.and(fd_cloexec(unsafe { BorrowedFd::borrow_raw(*fd) }, cloexec));
    }
    ret
}

/// `fcntl(F_DUPFD_CLOEXEC, 3)`: a duplicate outside of the range of standard input and output.
pub fn fd_dup(fd: BorrowedFd) -> Result<OwnedFd> {
    let copy = fcntl(fd, FcntlArg::F_DUPFD_CLOEXEC(3))?;
    // SAFETY: fcntl() just created it.
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

pub fn get_max_fd() -> Result<RawFd> {
    let (soft, hard) = nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE)?;
    let m = soft.max(hard);
    if m < libc::FD_SETSIZE as u64 {
        return Ok(libc::FD_SETSIZE as RawFd - 1);
    }
    Ok(RawFd::try_from(m).map_or(RawFd::MAX, |m| m - 1))
}

/// # Safety
/// Nobody uses these descriptors any more.
unsafe fn close_range(first: RawFd, last: RawFd) -> Result {
    if first > last {
        return Ok(());
    }
    // SAFETY: passed on to the caller.
    Errno::result(unsafe { libc::syscall(libc::SYS_close_range, first, last, 0) }).map(drop)
}

/// Closes everything but 0, 1, 2 and the given descriptors, behind the back of every `OwnedFd` in
/// the process. Does not allocate if there are no exceptions.
///
/// # Safety
/// Nobody uses or drops the others from here on. That holds for a process that has just been started, and for one that is about to
/// execute something or to exit without destructors.
pub unsafe fn close_all_fds(except: &[RawFd]) -> Result {
    let mut except = except.to_vec();
    except.sort_unstable();
    let mut next = 3;
    for fd in except.iter().copied().filter(|fd| *fd >= 3) {
        // SAFETY: passed on to the caller.
        unsafe { close_range(next, fd - 1)? };
        next = fd.saturating_add(1);
        if fd == RawFd::MAX {
            return Ok(());
        }
    }
    // SAFETY: as above.
    unsafe { close_range(next, RawFd::MAX) }
}

/// Moves the descriptors to 3, 4, 5... in the order given.
///
/// # Safety
/// The caller owns the descriptors. Those of others that are in the way make some of them end up elsewhere.
pub unsafe fn pack_fds(fds: &mut [RawFd]) -> Result {
    let mut start = 0;
    loop {
        let mut restart_from = None;
        for (i, fd) in fds.iter_mut().enumerate().skip(start) {
            let want = i as RawFd + 3;
            if *fd == want {
                continue;
            }
            // SAFETY: plain system call on a descriptor the caller handed over.
            let nfd = Errno::result(unsafe { libc::fcntl(*fd, libc::F_DUPFD, want) })?;
            // SAFETY: the caller handed it over.
            unsafe { safe_close(*fd) };
            *fd = nfd;
            // Somebody else of ours is in the way: do another round once it has moved.
            if nfd != want && restart_from.is_none() {
                restart_from = Some(i);
            }
        }
        match restart_from {
            Some(i) => start = i,
            None => return Ok(()),
        }
    }
}

pub fn fd_validate(fd: BorrowedFd) -> Result {
    fcntl(fd, FcntlArg::F_GETFD).map(drop)
}

const F_DUPFD_QUERY: libc::c_int = 1024 + 3;

/// Whether both refer to the same open file description, as far as the kernel lets us know.
pub fn same_fd(a: BorrowedFd, b: BorrowedFd) -> Result<bool> {
    const KCMP_FILE: libc::c_int = 0;
    let (ra, rb) = (a.as_raw_fd(), b.as_raw_fd());
    if ra == rb {
        fd_validate(a)?;
        return Ok(true);
    }
    // SAFETY: plain query.
    match Errno::result(unsafe { libc::fcntl(ra, F_DUPFD_QUERY, rb) }) {
        Ok(0) => {
            // Also what the kernel says if b is not open.
            fd_validate(b)?;
            return Ok(false);
        }
        Ok(_) => return Ok(true),
        // Kernels before 6.10 return this for O_PATH descriptors.
        Err(Errno::EBADF) => fd_validate(a)?,
        Err(e)
            if errno::errno_is_not_supported(e)
                || errno::errno_is_privilege(e)
                || e == Errno::EINVAL => {}
        Err(e) => return Err(e),
    }
    let pid = getpid_cached();
    // SAFETY: plain query.
    match Errno::result(unsafe { libc::syscall(libc::SYS_kcmp, pid, pid, KCMP_FILE, ra, rb) }) {
        Ok(r) => return Ok(r == 0),
        Err(e) if errno::errno_is_not_supported(e) || errno::errno_is_privilege(e) => {}
        Err(e) => return Err(e),
    }
    let (sa, sb) = (nix::sys::stat::fstat(a)?, nix::sys::stat::fstat(b)?);
    if !crate::stat_util::stat_inode_same(&sa, &sb)
        || matches!(sa.st_mode & libc::S_IFMT, libc::S_IFCHR | libc::S_IFBLK)
    {
        return Ok(false);
    }
    Ok(status_flags(a)? == status_flags(b)?)
}

/// Valid in `$LISTEN_FDNAMES`: printable ASCII without colons.
pub fn fdname_is_valid(s: &str) -> bool {
    s.len() <= FDNAME_MAX && s.bytes().all(|b| (b' '..127).contains(&b) && b != b':')
}

/// `EILSEQ` if the path is not UTF-8.
pub fn fd_get_path(fd: BorrowedFd) -> Result<String> {
    String::from_utf8(fd_get_path_bytes(fd)?).map_err(|_e| Errno::EILSEQ)
}

pub fn fd_get_path_bytes(fd: BorrowedFd) -> Result<Vec<u8>> {
    if is_fdcwd(fd) {
        return crate::path_util::safe_getcwd().map(String::into_bytes);
    }
    if is_fdroot(fd) {
        return Ok(b"/".to_vec());
    }
    readlinkat_bytes(AT_FDCWD, &format_proc_fd_path(fd)).map_err(|e| {
        if e == Errno::ENOENT {
            proc_fd_enoent_errno()
        } else {
            e
        }
    })
}

/// Moves a descriptor out of the range of standard input and output. On failure it stays there.
pub fn fd_move_above_stdio(fd: OwnedFd) -> OwnedFd {
    if fd.as_raw_fd() > 2 {
        return fd;
    }
    use std::os::fd::AsFd;
    let cloexec = matches!(fcntl(&fd, FcntlArg::F_GETFD), Ok(f) if f & libc::FD_CLOEXEC != 0);
    let arg = if cloexec {
        FcntlArg::F_DUPFD_CLOEXEC(3)
    } else {
        FcntlArg::F_DUPFD(3)
    };
    match fcntl(fd.as_fd(), arg) {
        // SAFETY: fcntl() just created it.
        Ok(copy) => unsafe { OwnedFd::from_raw_fd(copy) },
        Err(_) => fd,
    }
}

/// dup3() that keeps `FD_CLOEXEC` as it is unless told otherwise, and closes the old descriptor.
///
/// # Safety
/// The caller owns `from`, and nobody minds that `to` is something else afterwards.
pub unsafe fn move_fd(from: RawFd, to: RawFd, cloexec: Option<bool>) -> Result<RawFd> {
    if from < 0 || to < 0 {
        return Err(Errno::EBADF);
    }
    if from == to {
        if let Some(cloexec) = cloexec {
            // SAFETY: a closed descriptor yields EBADF.
            fd_cloexec(unsafe { BorrowedFd::borrow_raw(to) }, cloexec)?;
        }
        return Ok(to);
    }
    let cloexec = match cloexec {
        Some(cloexec) => cloexec,
        None => {
            // SAFETY: takes no pointers, and a closed descriptor yields EBADF.
            let flags = Errno::result(unsafe { libc::fcntl(from, libc::F_GETFD) })?;
            flags & libc::FD_CLOEXEC != 0
        }
    };
    let flags = if cloexec { libc::O_CLOEXEC } else { 0 };
    // SAFETY: the caller handed over `from`, and wants whatever is open as `to` replaced.
    Errno::result(unsafe { libc::dup3(from, to, flags) })?;
    // SAFETY: as above.
    unsafe { safe_close(from) };
    Ok(to)
}

/// Installs the descriptors as 0, 1 and 2, `/dev/null` for negative ones, and closes the originals
/// if they were above that range, also on failure.
///
/// # Safety
/// The caller owns those above that range.
pub unsafe fn rearrange_stdio(input: RawFd, output: RawFd, error: RawFd) -> Result {
    fn install(original: [RawFd; 3]) -> Result {
        let null_readable = original[0] < 0;
        let null_writable = original[1] < 0 || original[2] < 0;
        let null_fd = if null_readable || null_writable {
            let mode = match (null_readable, null_writable) {
                (true, true) => OFlag::O_RDWR,
                (true, false) => OFlag::O_RDONLY,
                _ => OFlag::O_WRONLY,
            };
            let null = nix::fcntl::open("/dev/null", mode | OFlag::O_CLOEXEC, Mode::empty())?;
            Some(if null.as_raw_fd() < 3 {
                use std::os::fd::AsFd;
                fd_dup(null.as_fd())?
            } else {
                null
            })
        } else {
            None
        };

        let mut copies = Vec::new();
        let mut fds = original;
        for (i, fd) in (0..).zip(&mut fds) {
            if *fd < 0 {
                *fd = null_fd.as_ref().map_or(-1, |fd| fd.as_raw_fd());
            } else if *fd != i && *fd < 3 {
                // SAFETY: a closed descriptor yields EBADF.
                let copy = fd_dup(unsafe { BorrowedFd::borrow_raw(*fd) })?;
                *fd = copy.as_raw_fd();
                copies.push(copy);
            }
        }
        for (i, fd) in fds.into_iter().enumerate() {
            let i = i as RawFd;
            if fd == i {
                // SAFETY: a closed descriptor yields EBADF.
                fd_cloexec(unsafe { BorrowedFd::borrow_raw(i) }, false)?;
            } else {
                // SAFETY: replacing 0, 1 and 2 is the purpose of this function.
                Errno::result(unsafe { libc::dup2(fd, i) })?;
            }
        }
        Ok(())
    }

    let r = install([input, output, error]);
    let mut originals = [input, output, error];
    originals.sort_unstable();
    for (i, fd) in originals.iter().enumerate() {
        if *fd > 2 && (i == 0 || originals[i - 1] != *fd) {
            // SAFETY: the caller handed them over.
            unsafe { safe_close(*fd) };
        }
    }
    r
}

pub fn make_null_stdio() -> Result {
    // SAFETY: there are none.
    unsafe { rearrange_stdio(-1, -1, -1) }
}

/// Opens the same inode anew, e.g. to turn an `O_PATH` descriptor into a real one. Needs /proc/,
/// except for directories. Takes `AT_FDCWD` and `XAT_FDROOT`.
pub fn fd_reopen(fd: BorrowedFd, flags: OFlag) -> Result<OwnedFd> {
    if flags.contains(OFlag::O_NOFOLLOW) {
        // We go through a symlink in /proc/.
        return Err(Errno::ELOOP);
    }
    if is_fdroot(fd) {
        return nix::fcntl::open("/", flags | OFlag::O_DIRECTORY, Mode::empty());
    }
    if flags.contains(OFlag::O_DIRECTORY) || is_fdcwd(fd) {
        return nix::fcntl::openat(fd, ".", flags | OFlag::O_DIRECTORY, Mode::empty());
    }
    nix::fcntl::open(format_proc_fd_path(fd).as_str(), flags, Mode::empty()).map_err(|e| {
        if e == Errno::ENOENT {
            proc_fd_enoent_errno()
        } else {
            e
        }
    })
}

fn fd_reopen_propagate_append_and_position(fd: BorrowedFd, flags: OFlag) -> Result<OwnedFd> {
    use nix::unistd::{Whence, lseek};
    let new_fd = fd_reopen(fd, flags | (status_flags(fd)? & OFlag::O_APPEND))?;
    if let Ok(p) = lseek(fd, 0, Whence::SeekCur)
        && p > 0
        && let Err(e) = lseek(&new_fd, p, Whence::SeekSet)
    {
        log_debug_errno!(
            e,
            "Failed to propagate file position for re-opened fd {}, ignoring",
            fd.as_raw_fd()
        );
    }
    Ok(new_fd)
}

/// A non-blocking copy that leaves the original's `O_NONBLOCK` alone. Output to regular files
/// shares the offset instead, since writing there never blocks. Input is always reopened, as we
/// may read ahead of what we consume.
pub fn fd_dup_or_reopen_stdio_nonblock(fd: BorrowedFd, mode: OFlag) -> Result<OwnedFd> {
    if mode == OFlag::O_WRONLY {
        let st = nix::sys::stat::fstat(fd)?;
        if matches!(st.st_mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFBLK) {
            return fd_dup(fd);
        }
    }
    let flags = mode | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NONBLOCK;
    fd_reopen_propagate_append_and_position(fd, flags)
}

/// Reopens only if the flags covered by `mask` differ. `None` means the descriptor is good as is.
pub fn fd_reopen_condition(fd: BorrowedFd, flags: OFlag, mask: OFlag) -> Result<Option<OwnedFd>> {
    if status_flags(fd)? & mask == flags & mask {
        Ok(None)
    } else {
        fd_reopen(fd, flags).map(Some)
    }
}

pub fn fd_is_opath(fd: BorrowedFd) -> Result<bool> {
    Ok(status_flags(fd)?.contains(OFlag::O_PATH))
}

/// True if opened in exactly this access mode, false if for reading and writing. Otherwise
/// `EPROTOTYPE`; `EISDIR` for directories and `EBADFD` for `O_PATH`.
pub fn fd_vet_accmode(fd: BorrowedFd, mode: OFlag) -> Result<bool> {
    let flags = status_flags(fd)?;
    if flags.contains(OFlag::O_DIRECTORY) && !flags.contains(OFlag::O_TMPFILE) {
        return Err(Errno::EISDIR);
    }
    if flags.contains(OFlag::O_PATH) {
        return Err(Errno::EBADFD);
    }
    match flags & OFlag::O_ACCMODE {
        m if m == mode => Ok(true),
        m if m == OFlag::O_RDWR => Ok(false),
        _ => Err(Errno::EPROTOTYPE),
    }
}

pub fn fd_is_writable(fd: BorrowedFd) -> Result<bool> {
    match fd_vet_accmode(fd, OFlag::O_WRONLY) {
        Ok(_) => Ok(true),
        Err(Errno::EPROTOTYPE | Errno::EBADFD | Errno::EISDIR) => Ok(false),
        Err(e) => Err(e),
    }
}

/// glibc sets O_LARGEFILE on its own, but hides it by defining the constant as 0.
pub const RAW_O_LARGEFILE: i32 = if cfg!(target_arch = "aarch64") || cfg!(target_arch = "arm") {
    0o400000
} else {
    0o100000
};

/// Refuses, with `EREMOTEIO`, descriptors from a client that have flags beyond the access mode,
/// which could trick us into operations the client could not do itself. Returns the flags.
pub fn fd_verify_safe_flags_full(fd: BorrowedFd, extra_flags: OFlag) -> Result<OFlag> {
    let flags = status_flags(fd)?;
    let harmless = OFlag::O_ACCMODE
        | OFlag::O_NOFOLLOW
        | OFlag::from_bits_retain(RAW_O_LARGEFILE)
        | extra_flags;
    let unexpected = flags.bits() & !harmless.bits();
    if unexpected != 0 {
        crate::log_debug!("Unexpected flags set for extrinsic fd: 0{unexpected:o}");
        return Err(Errno::EREMOTEIO);
    }
    Ok(OFlag::from_bits_retain(
        flags.bits() & (OFlag::O_ACCMODE | extra_flags).bits(),
    ))
}

pub fn fd_verify_safe_flags(fd: BorrowedFd) -> Result<OFlag> {
    fd_verify_safe_flags_full(fd, OFlag::empty())
}

/// The kernel's limit on descriptors per process. Never fails.
pub fn read_nr_open() -> u32 {
    let read = || {
        crate::parse_util::safe_atou(&crate::fileio::read_one_line_file("/proc/sys/fs/nr_open")?)
    };
    read().unwrap_or_else(|e| {
        log_debug_errno!(e, "Failed to read fs.nr_open sysctl, ignoring");
        1024 * 1024
    })
}

/// `EOPNOTSUPP` if the kernel or the device has no sequence number.
pub fn fd_get_diskseq(fd: BorrowedFd) -> Result<u64> {
    const BLKGETDISKSEQ: libc::Ioctl = 0x80081280;
    let mut diskseq = 0u64;
    // SAFETY: the ioctl stores one u64.
    match Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), BLKGETDISKSEQ, &raw mut diskseq) }) {
        Ok(_) => Ok(diskseq),
        // Loopback devices return EINVAL for ioctls they do not know.
        Err(e) if errno::errno_is_not_supported(e) || e == Errno::EINVAL => Err(Errno::EOPNOTSUPP),
        Err(e) => Err(e),
    }
}

/// Rewrites a path relative to `XAT_FDROOT` into one the kernel understands.
pub fn resolve_xat_fdroot<'a>(fd: BorrowedFd<'a>, path: &str) -> (BorrowedFd<'a>, String) {
    if !is_fdroot(fd) {
        (fd, path.into())
    } else if path.starts_with('/') {
        (AT_FDCWD, path.into())
    } else {
        (AT_FDCWD, format!("/{path}"))
    }
}

pub fn format_proc_fd_path(fd: BorrowedFd) -> String {
    format!("/proc/self/fd/{}", fd.as_raw_fd())
}

pub fn format_proc_pid_fd_path(pid: libc::pid_t, fd: RawFd) -> String {
    format!(
        "/proc/{}/fd/{fd}",
        if pid == 0 { getpid_cached() } else { pid }
    )
}

pub fn accmode_to_string(flags: OFlag) -> Option<&'static str> {
    match flags & OFlag::O_ACCMODE {
        OFlag::O_RDONLY => Some("ro"),
        OFlag::O_WRONLY => Some("wo"),
        OFlag::O_RDWR => Some("rw"),
        _ => None,
    }
}

/// What `ENOENT` for a path below /proc/self/fd/ means: no /proc/ or no such descriptor.
pub fn proc_fd_enoent_errno() -> Errno {
    match proc_mounted() {
        Ok(false) => Errno::ENOSYS,
        Ok(true) => Errno::EBADF,
        Err(_) => Errno::ENOENT,
    }
}

#[cfg(test)]
#[path = "tests/fd_util.rs"]
mod tests;
