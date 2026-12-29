//! `src/import/import-common.c`

use std::ffi::{CStr, CString};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::rc::Rc;

use nix::dir::Dir;
use nix::fcntl::{FcntlArg, OFlag, RenameFlags, fcntl, open, openat, renameat2};
use nix::sched::{CloneFlags, unshare};
use nix::sys::stat::{Mode, fstat, futimens};
use nix::sys::time::TimeSpec;
use nix::unistd::{UnlinkatFlags, pipe2, unlinkat};
use sd_basic::capability_util::{
    CAP_CHOWN, CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, CAP_FOWNER, CAP_FSETID, CAP_MKNOD,
    CAP_SETFCAP, capability_bounding_set_drop,
};
use sd_basic::fd_util::fd_get_path;
use sd_basic::fileio::xopendirat;
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::{fchmod_and_chown, rename_noreplace};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::log::LOG_ERR;
use sd_basic::memory_util::memeqzero;
use sd_basic::namespace_util::{NamespaceFds, detach_mount_namespace_userns, namespace_enter};
use sd_basic::os_util::{fd_is_os_tree, image_name_is_valid};
use sd_basic::path_util::{path_is_valid, path_join};
use sd_basic::pidref::PidRef;
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full, proc_set_nnp};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::sd_daemon::sd_notify;
use sd_basic::selinux_util::mac_selinux_use;
use sd_basic::terminal_util::isatty_safe;
use sd_basic::time::{RateLimit, USEC_PER_MSEC};
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error, log_error_errno,
    log_info, log_notice, log_warning_errno,
};
use sd_compress::COMPRESS_PIPE_BUFFER_SIZE;
use sd_daemon_shared::event_source::add_signal;
use sd_daemon_shared::{Application, Daemon};
use sd_dissect::blockdev_util::blockdev_zero_out;
use sd_dissect::dissect_image::remove_tree_foreign;
use sd_dissect::nsresource::{NSRESOURCE_UIDS_64K, nsresource_allocate_userns};
use sd_event::{Enabled, EventLoop, Handler, SourceId};
use sd_shared::libarchive_util::dlopen_libarchive;
use sd_shared::pretty_print::draw_progress_bar;
use sd_shared::tar_util::{TarFlags, tar_c, tar_hardlink_db_new, tar_x};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ImportFlags: u64 {
        // Accessible via D-Bus, the numbers must not change.
        /// Replace an existing image.
        const FORCE = 1 << 0;
        const READ_ONLY = 1 << 1;
        /// Keep a pristine copy of the downloaded file around.
        const PULL_KEEP_DOWNLOAD = 1 << 2;

        /// tar: preferably create images as btrfs subvolumes.
        const BTRFS_SUBVOL = 1 << 3;
        /// tar: set up btrfs quota for the new subvolume as child of the parent subvolume.
        const BTRFS_QUOTA = 1 << 4;
        /// raw: unpack qcow2 images.
        const CONVERT_QCOW2 = 1 << 5;
        /// Import without rename games.
        const DIRECT = 1 << 6;
        /// fsync() right before we are done.
        const SYNC = 1 << 7;
        /// tar: go via nsresourced and mountfsd, and make the tree owned by the foreign UID range.
        const FOREIGN_UID = 1 << 8;
        /// raw: fill up the remainder of the destination range, as defined by offset and maximum size, with zeroes.
        const ZERO_FILL = 1 << 9;

        const PULL_SETTINGS = 1 << 10;
        const PULL_ROOTHASH = 1 << 11;
        const PULL_ROOTHASH_SIGNATURE = 1 << 12;
        const PULL_VERITY = 1 << 13;

        const FLAGS_MASK_TAR = Self::FORCE.bits() | Self::READ_ONLY.bits() | Self::BTRFS_SUBVOL.bits()
            | Self::BTRFS_QUOTA.bits() | Self::DIRECT.bits() | Self::SYNC.bits() | Self::FOREIGN_UID.bits();
        const FLAGS_MASK_RAW = Self::FORCE.bits() | Self::READ_ONLY.bits() | Self::CONVERT_QCOW2.bits()
            | Self::DIRECT.bits() | Self::SYNC.bits() | Self::ZERO_FILL.bits();

        const PULL_FLAGS_MASK_TAR = Self::FLAGS_MASK_TAR.bits() | Self::PULL_KEEP_DOWNLOAD.bits()
            | Self::PULL_SETTINGS.bits();
        const PULL_FLAGS_MASK_RAW = Self::FLAGS_MASK_RAW.bits() | Self::PULL_KEEP_DOWNLOAD.bits()
            | Self::PULL_SETTINGS.bits() | Self::PULL_ROOTHASH.bits() | Self::PULL_ROOTHASH_SIGNATURE.bits()
            | Self::PULL_VERITY.bits();
        const PULL_FLAGS_MASK_OCI = Self::FORCE.bits() | Self::READ_ONLY.bits() | Self::BTRFS_SUBVOL.bits()
            | Self::BTRFS_QUOTA.bits() | Self::SYNC.bits() | Self::FOREIGN_UID.bits() | Self::PULL_SETTINGS.bits();
    }
}

const FORK_FLAGS: ForkFlags = ForkFlags::RESET_SIGNALS
    .union(ForkFlags::CLOSE_ALL_FDS)
    .union(ForkFlags::DEATHSIG_SIGTERM)
    .union(ForkFlags::LOG)
    .union(ForkFlags::REOPEN_LOG);

/// Ends a forked child without running what its parent has registered for the end of the process.
fn exit_child(r: Result) -> ! {
    let status = if r.is_ok() {
        libc::EXIT_SUCCESS
    } else {
        libc::EXIT_FAILURE
    };
    // SAFETY: does not return, and takes no pointers.
    unsafe { libc::_exit(status) }
}

/// Reads what is left of the archive: libarchive stops at the marker of its end, but archives are usually padded with
/// zeroes to a full record, and whoever writes them would get EPIPE if we exited before. Anything else than zeroes is
/// refused.
fn drain_null_padding(fd: BorrowedFd) -> Result {
    let mut n = 0u64;
    let mut buf = vec![0; 64 * 1024];
    loop {
        let l = match nix::unistd::read(fd, &mut buf) {
            Err(Errno::EINTR) => continue,
            r => r.map_err(|e| log_error_errno!(e, "Failed to read trailing archive padding"))?,
        };
        if l == 0 {
            break;
        }
        if !memeqzero(&buf[..l]) {
            log_error!("Non-zero trailing data after end of archive, refusing.");
            return Err(Errno::EBADMSG);
        }
        n += l as u64;
    }
    if n > 0 {
        log_debug!("Discarded {n} bytes of zero padding after end of archive.");
    }
    Ok(())
}

fn tar_flags(userns_fd: Option<BorrowedFd>) -> TarFlags {
    let mut flags = TarFlags::empty();
    flags.set(TarFlags::SQUASH_UIDS_ABOVE_64K, userns_fd.is_some());
    flags.set(TarFlags::SELINUX, mac_selinux_use());
    flags
}

fn tar_pipe() -> Result<(OwnedFd, OwnedFd)> {
    let (read, write) = pipe2(OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to create pipe for tar"))?;
    let _ = fcntl(
        &read,
        FcntlArg::F_SETPIPE_SZ(COMPRESS_PIPE_BUFFER_SIZE as i32),
    );
    Ok((read, write))
}

fn keep_fds(fds: &[Option<BorrowedFd>]) -> Vec<RawFd> {
    fds.iter().flatten().map(AsRawFd::as_raw_fd).collect()
}

fn child_isolate(userns_fd: Option<BorrowedFd>) -> Result {
    if let Some(userns_fd) = userns_fd {
        detach_mount_namespace_userns(userns_fd)
            .map_err(|e| log_error_errno!(e, "Failed to join user namespace"))?;
    }
    if let Err(e) = unshare(CloneFlags::CLONE_NEWNET) {
        log_debug_errno!(e, "Failed to lock tar into network namespace, ignoring");
    }
    Ok(())
}

fn child_drop_privileges(retain: &[u32]) {
    let retain = retain.iter().fold(0, |mask, c| mask | 1 << c);
    if let Err(e) = capability_bounding_set_drop(retain, true) {
        log_debug_errno!(e, "Failed to drop capabilities, ignoring");
    }
    if let Err(e) = proc_set_nnp() {
        log_warning_errno!(e, "Failed to enable PR_SET_NO_NEW_PRIVS, ignoring");
    }
}

/// Starts a process that unpacks an archive into the directory. Returns the pipe to write the archive to.
pub fn import_fork_tar_x(
    tree_fd: BorrowedFd,
    userns_fd: Option<BorrowedFd>,
) -> Result<(OwnedFd, PidRef)> {
    dlopen_libarchive(LOG_ERR)?;
    let flags = tar_flags(userns_fd);
    let (read, write) = tar_pipe()?;

    let mut except = keep_fds(&[Some(tree_fd), Some(read.as_fd()), userns_fd]);
    match pidref_safe_fork_full("tar-x", None, &mut except, FORK_FLAGS)? {
        ForkResult::Parent(pid) => Ok((write, pid)),
        ForkResult::Child(_) => exit_child(child_isolate(userns_fd).and_then(|()| {
            child_drop_privileges(&[
                CAP_CHOWN,
                CAP_FOWNER,
                CAP_FSETID,
                CAP_MKNOD,
                CAP_SETFCAP,
                CAP_DAC_OVERRIDE,
                CAP_DAC_READ_SEARCH,
            ]);
            tar_x(read.as_fd(), tree_fd, flags)?;
            drain_null_padding(read.as_fd())
        })),
    }
}

/// Starts a process that packs the directory. Returns the pipe to read the archive from.
pub fn import_fork_tar_c(
    tree_fd: BorrowedFd,
    userns_fd: Option<BorrowedFd>,
) -> Result<(OwnedFd, PidRef)> {
    dlopen_libarchive(LOG_ERR)?;
    let flags = tar_flags(userns_fd);
    let (read, write) = tar_pipe()?;

    let mut except = keep_fds(&[Some(tree_fd), Some(write.as_fd()), userns_fd]);
    match pidref_safe_fork_full("tar-c", None, &mut except, FORK_FLAGS)? {
        ForkResult::Parent(pid) => Ok((read, pid)),
        ForkResult::Child(_) => exit_child(child_isolate(userns_fd).and_then(|()| {
            // Needs CAP_SYS_ADMIN. Later tar_c() would fall back to a directory in /var/tmp/, which is refused for
            // the transient UIDs that we may have here, and leaves something of theirs behind if it is not.
            let hardlink_db_fd = tar_hardlink_db_new()
                .map_err(|e| log_debug_errno!(e, "Failed to allocate hardlink db, ignoring"))
                .ok();
            child_drop_privileges(&[CAP_DAC_OVERRIDE]);
            tar_c(
                tree_fd,
                write.as_fd(),
                None,
                hardlink_db_fd.as_ref().map(AsFd::as_fd),
                flags,
            )
        })),
    }
}

/// `rename_noreplace()`, also for names that are not UTF-8.
fn rename_entry(olddir: BorrowedFd, old: &CStr, newdir: BorrowedFd, new: &CStr) -> Result {
    match (old.to_str(), new.to_str()) {
        (Ok(old), Ok(new)) => rename_noreplace(olddir, old, newdir, new),
        _ => renameat2(olddir, old, newdir, new, RenameFlags::RENAME_NOREPLACE),
    }
}

/// The names of the first `max` entries.
fn read_names(d: &mut Dir, max: usize) -> Result<Vec<CString>> {
    d.iter()
        .filter(|de| {
            !de.as_ref()
                .is_ok_and(|de| matches!(de.file_name().to_bytes(), b"." | b".."))
        })
        .take(max)
        .map(|de| de.map(|de| de.file_name().to_owned()))
        .collect()
}

/// Some archives have a single directory at the top that contains the actual OS tree. Moves it one level up.
pub fn import_mangle_os_tree_fd(
    tree_fd: BorrowedFd,
    userns_fd: Option<BorrowedFd>,
    flags: ImportFlags,
) -> Result {
    if flags.contains(ImportFlags::FOREIGN_UID)
        && let Some(userns_fd) = userns_fd
    {
        return import_mangle_os_tree_fd_foreign(tree_fd, userns_fd);
    }

    let path =
        fd_get_path(tree_fd).map_err(|e| log_error_errno!(e, "Failed to determine path of fd"))?;
    let is_os_tree = |fd, path: &str| {
        fd_is_os_tree(fd)
            .map_err(|e| log_error_errno!(e, "Failed to determine whether '{path}' is an OS tree"))
    };
    if is_os_tree(tree_fd, &path)? {
        log_debug!("Directory tree '{path}' is a valid OS tree.");
        return Ok(());
    }
    log_debug!(
        "Directory tree '{path}' is not recognizable as OS tree, checking whether to rearrange it."
    );

    let mut d = xopendirat(tree_fd, "", OFlag::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open directory '{path}'"))?;
    let names = read_names(&mut d, 2)
        .map_err(|e| log_error_errno!(e, "Failed to iterate through directory '{path}'"))?;
    let child = match names.as_slice() {
        [] => {
            log_debug!("Directory '{path}' is empty, leaving it as it is.");
            return Ok(());
        }
        [child] => child.as_c_str(),
        _ => {
            log_debug!(
                "Directory '{path}' does not look like an OS tree, and has multiple children, leaving as it is."
            );
            return Ok(());
        }
    };
    let child_name = child.to_string_lossy();

    let open_flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
    let child_fd = match openat(&d, child, open_flags, Mode::empty()) {
        Err(e @ (Errno::ENOTDIR | Errno::ELOOP)) => {
            log_debug_errno_field!(
                e,
                "Child '{child_name}' of directory '{path}' is not a directory, leaving things as they are."
            );
            return Ok(());
        }
        r => r.map_err(|e| log_debug_errno!(e, "Failed to open file '{path}/{child_name}'"))?,
    };
    let st = fstat(&child_fd)
        .map_err(|e| log_debug_errno!(e, "Failed to stat file '{path}/{child_name}'"))?;

    let joined = path_join(&[&path, &child_name]);
    if !is_os_tree(child_fd.as_fd(), &joined)? {
        log_debug!("Neither '{path}' nor '{joined}' is a valid OS tree, leaving them as they are.");
        return Ok(());
    }

    let mut cd = Dir::from_fd(child_fd)
        .map_err(|e| log_error_errno!(e, "Can't open directory '{joined}'"))?;

    log_info!("Rearranging '{joined}', moving OS tree one directory up.");

    // The new name cannot collide with that of a file in the directory.
    let t = tempfn_random(&child_name, None)?;
    let t_name = CString::new(t.as_str()).map_err(|_e| Errno::EINVAL)?;
    rename_entry(d.as_fd(), child, d.as_fd(), &t_name)
        .map_err(|e| log_error_errno!(e, "Unable to rename '{joined}' to '{path}/{t}'"))?;

    let names = read_names(&mut cd, usize::MAX)
        .map_err(|e| log_error_errno!(e, "Failed to iterate through directory '{joined}'"))?;
    for name in &names {
        rename_entry(cd.as_fd(), name, d.as_fd(), name).map_err(|e| {
            let name = name.to_string_lossy();
            log_error_errno!(e, "Unable to move '{path}/{t}/{name}' to '{path}/{name}'")
        })?;
    }

    unlinkat(&d, t_name.as_c_str(), UnlinkatFlags::RemoveDir)
        .map_err(|e| log_error_errno!(e, "Failed to remove temporary directory '{path}/{t}'"))?;

    if let Err(e) = futimens(
        &d,
        &TimeSpec::new(st.st_atime, st.st_atime_nsec),
        &TimeSpec::new(st.st_mtime, st.st_mtime_nsec),
    ) {
        log_debug_errno!(
            e,
            "Failed to adjust top-level timestamps '{path}', ignoring"
        );
    }

    fchmod_and_chown(d.as_fd(), st.st_mode, st.st_uid, st.st_gid).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to adjust top-level directory mode/ownership '{path}'"
        )
    })?;

    log_info!("Successfully rearranged OS tree.");
    Ok(())
}

pub fn import_mangle_os_tree(
    path: &str,
    userns_fd: Option<BorrowedFd>,
    flags: ImportFlags,
) -> Result {
    let open_flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_PATH;
    let fd = open(path, open_flags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open '{path}'"))?;
    import_mangle_os_tree_fd(fd.as_fd(), userns_fd, flags)
}

pub fn import_mangle_os_tree_fd_foreign(tree_fd: BorrowedFd, userns_fd: BorrowedFd) -> Result {
    let mut except = keep_fds(&[Some(userns_fd), Some(tree_fd)]);
    match pidref_safe_fork_full(
        "mangle-tree",
        None,
        &mut except,
        FORK_FLAGS | ForkFlags::WAIT,
    )? {
        ForkResult::Parent(_) => Ok(()),
        ForkResult::Child(_) => exit_child(
            namespace_enter(NamespaceFds {
                userns: Some(userns_fd),
                ..NamespaceFds::default()
            })
            .map_err(|e| log_error_errno!(e, "Failed to join user namespace"))
            .and_then(|()| {
                import_mangle_os_tree_fd(tree_fd, None, ImportFlags::empty()).map_err(|e| {
                    log_error_errno!(e, "Failed to mangle OS tree in foreign UID mode")
                })
            }),
        ),
    }
}

/// Images are named like hosts, but with `DIRECT` it can be any path.
pub fn import_validate_local(name: &str, flags: ImportFlags) -> bool {
    if flags.contains(ImportFlags::DIRECT) {
        path_is_valid(name)
    } else {
        image_name_is_valid(name)
    }
}

/// An event loop that ends with `EINTR` as its exit code if we get `SIGTERM` or `SIGINT`.
pub fn import_allocate_event_with_signals<M: Application + 'static>() -> Result<Daemon<M>> {
    let mut daemon =
        Daemon::new().map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?;
    for signo in [libc::SIGTERM, libc::SIGINT] {
        let _ = add_signal(
            &mut daemon.event,
            signo,
            Rc::new(|m: &mut M, _| {
                log_notice!("Transfer aborted.");
                m.daemon().exit(libc::EINTR);
            }),
        );
    }
    Ok(daemon)
}

/// Allocates a user namespace with 64K users, unless there is one already.
pub fn import_make_foreign_userns(userns_fd: &mut Option<OwnedFd>) -> Result<BorrowedFd<'_>> {
    let fd = match userns_fd.take() {
        Some(fd) => fd,
        None => nsresource_allocate_userns(None, None, NSRESOURCE_UIDS_64K)
            .map_err(|e| log_error_errno!(e, "Failed to allocate transient user namespace"))?,
    };
    let fd: &OwnedFd = userns_fd.insert(fd);
    Ok(fd.as_fd())
}

pub fn import_remove_tree(
    path: &str,
    userns_fd: &mut Option<OwnedFd>,
    flags: ImportFlags,
) -> Result {
    if flags.contains(ImportFlags::FOREIGN_UID) {
        let _ = remove_tree_foreign(path, import_make_foreign_userns(userns_fd)?);
    }
    rm_rf(
        path,
        RemoveFlags::ROOT
            | RemoveFlags::PHYSICAL
            | RemoveFlags::SUBVOLUME
            | RemoveFlags::MISSING_OK
            | RemoveFlags::CHMOD,
    )
    .map_err(|e| log_error_errno!(e, "Failed to remove '{path}'"))
}

/// Fills the range of `size_max` bytes at `offset` with zeroes, except for the `skip` bytes at its beginning that are
/// written already, so that nothing is left of an older, larger image.
pub fn import_zero_fill(fd: BorrowedFd, offset: u64, size_max: u64, skip: u64) -> Result {
    let Some(size) = size_max.checked_sub(skip) else {
        log_error!("Number of bytes to skip larger than maximum size of destination range.");
        return Err(Errno::EINVAL);
    };
    let Some(start) = offset.checked_add(skip) else {
        log_error!("Destination offset overflows.");
        return Err(Errno::EOVERFLOW);
    };
    blockdev_zero_out(fd, start, size)
        .map_err(|e| log_error_errno!(e, "Failed to fill up destination with zeroes"))
}

/// `sd_event_add_io()`, or a source that is always ready for what epoll does not support, regular files for example.
pub fn event_add_io_or_defer<M: 'static>(
    event: &mut EventLoop<M>,
    fd: RawFd,
    events: libc::c_int,
    handler: Handler<M>,
) -> Result<SourceId> {
    match event.add_io(fd, events as u32, handler.clone()) {
        Err(Errno::EPERM) => {
            let source = event.add_defer(handler)?;
            event.set_enabled(source, Enabled::On)?;
            Ok(source)
        }
        r => r,
    }
}

/// How far a transfer is, for a progress bar or the log, and for the service manager.
pub struct Progress {
    verb: &'static str,
    last_percent: Option<u32>,
    ratelimit: RateLimit,
}

impl Progress {
    /// `verb` is "Imported" or "Exported".
    pub fn new(verb: &'static str) -> Self {
        Self {
            verb,
            last_percent: None,
            ratelimit: RateLimit::new(100 * USEC_PER_MSEC, 1),
        }
    }

    pub fn report(&mut self, done: u64, total: u64) {
        let percent = if done >= total {
            100
        } else {
            (u128::from(done) * 100 / u128::from(total)) as u32
        };
        if Some(percent) == self.last_percent || !self.ratelimit.below() {
            return;
        }

        let _ = sd_notify(false, &format!("X_IMPORT_PROGRESS={percent}%"));

        if isatty_safe(std::io::stderr().as_fd()) {
            let prefix = format!(
                "{} {}/{}",
                glyph(Glyph::ArrowRight),
                format_bytes(done),
                format_bytes(total)
            );
            draw_progress_bar(Some(&prefix), f64::from(percent));
        } else {
            log_info!("{} {percent}%.", self.verb);
        }
        self.last_percent = Some(percent);
    }
}

#[cfg(test)]
#[path = "tests/import_common.rs"]
mod tests;
