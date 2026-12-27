//! Cleaning up and removing.

use std::collections::HashSet;
use std::ffi::{CString, c_char, c_void};
use std::io::{BufRead, BufReader};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd, OwnedFd};

use nix::dir::Dir;
use nix::fcntl::{AT_FDCWD, OFlag, openat};
use nix::sys::stat::Mode;
use nix::unistd::{UnlinkatFlags, unlinkat};
use sd_basic::errno::errno_is_privilege;
use sd_basic::fileio::xopendirat;
use sd_basic::fs_util::{futimens_opath, xopenat};
use sd_basic::glob_util::fnmatch;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING, log_enabled};
use sd_basic::path_util::{dot_or_dot_dot, path_is_absolute, path_join, path_simplify};
use sd_basic::stat_util::{
    StatxRequest, dir_is_empty_at, fd_inode_same, inode_same_at, statx_timestamp_load_nsec,
    xstatx_full,
};
use sd_basic::string_util::WHITESPACE;
use sd_basic::time::{
    NSEC_INFINITY, Nsec, TimestampStyle, Usec, format_timestamp_style, now, timespec_store_nsec,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno, log_warning,
    log_warning_errno,
};
use sd_shared::log_error_synthetic;

use crate::Context;
use crate::apply::{Creation, filename, glob_item, log_action, path_open_parent_safe};
use crate::item::{AgeBy, Item, ItemType};

const MAX_DEPTH: u32 = 256;
const NSEC_PER_USEC: Nsec = 1000;

fn mode_type(sx: &libc::statx) -> libc::mode_t {
    libc::mode_t::from(sx.stx_mode) & libc::S_IFMT
}

fn is_dir(sx: &libc::statx) -> bool {
    mode_type(sx) == libc::S_IFDIR
}

fn is_mount_root(sx: &libc::statx) -> bool {
    sx.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0
}

struct Times {
    atime: Nsec,
    btime: Nsec,
    ctime: Nsec,
    mtime: Nsec,
}

impl Times {
    fn new(sx: &libc::statx) -> Self {
        let load = |mask, ts| {
            if sx.stx_mask & mask != 0 {
                statx_timestamp_load_nsec(ts)
            } else {
                NSEC_INFINITY
            }
        };
        Self {
            atime: load(libc::STATX_ATIME, &sx.stx_atime),
            btime: load(libc::STATX_BTIME, &sx.stx_btime),
            ctime: load(libc::STATX_CTIME, &sx.stx_ctime),
            mtime: load(libc::STATX_MTIME, &sx.stx_mtime),
        }
    }
}

/// The paths that sockets are bound to, None if we cannot tell.
fn load_unix_sockets() -> Option<HashSet<String>> {
    const PATH: &str = "/proc/net/unix";
    let f = std::fs::File::open(PATH)
        .map_err(|e| {
            let level = if e.kind() == std::io::ErrorKind::NotFound {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to open {PATH}, ignoring");
        })
        .ok()?;
    let mut lines = BufReader::new(f).split(b'\n');
    match lines.next() {
        None => {
            log_warning!("Premature end of file reading {PATH}.");
            return None;
        }
        Some(Err(e)) => {
            log_warning_errno!(e, "Failed to skip {PATH} header line");
            return None;
        }
        Some(Ok(_)) => {}
    }

    let mut sockets = HashSet::new();
    for line in lines {
        let line = line
            .map_err(|e| log_warning_errno!(e, "Failed to read {PATH} line, ignoring"))
            .ok()?;
        let line = String::from_utf8_lossy(&line);
        // The number, and columns of a fixed width. After that there is the inode, and then the path.
        let Some(rest) = line.find(':').and_then(|p| line.get(p + 37..)) else {
            continue;
        };
        let blank = |c| WHITESPACE.contains(c);
        let path = rest
            .trim_start_matches(blank)
            .trim_start_matches(|c| !blank(c))
            .trim_start_matches(blank);
        if path_is_absolute(path) {
            sockets.insert(path_simplify(path));
        }
    }
    Some(sockets)
}

fn unix_socket_alive(c: &Context, path: &str) -> bool {
    c.unix_sockets
        .get_or_init(load_unix_sockets)
        .as_ref()
        .is_none_or(|s| s.contains(&path_simplify(path)))
}

/// Without changing the access time if we are allowed to do that.
fn xopendirat_nomod(dir_fd: BorrowedFd, path: &str) -> Result<Dir> {
    let sub = if dir_fd.as_raw_fd() == libc::AT_FDCWD {
        ""
    } else {
        "sub"
    };
    let e = match xopendirat(dir_fd, path, OFlag::O_NOFOLLOW | OFlag::O_NOATIME) {
        Ok(dir) => return Ok(dir),
        Err(e) => e,
    };
    if !matches!(e, Errno::ENOENT | Errno::ELOOP) {
        log_debug_errno!(e, "Cannot open {sub}directory \"{path}\" with O_NOATIME");
    }
    if !errno_is_privilege(e) {
        return Err(e);
    }
    xopendirat(dir_fd, path, OFlag::O_NOFOLLOW).map_err(|e| {
        log_debug_errno!(
            e,
            "Cannot open {sub}directory \"{path}\" with or without O_NOATIME"
        )
    })
}

/// The same for glob().
pub unsafe extern "C" fn opendir_nomod_c(path: *const c_char) -> *mut c_void {
    let open = |flags| {
        // SAFETY: glob() passes a NUL-terminated string.
        let path = unsafe { std::ffi::CStr::from_ptr(path) };
        let flags =
            flags | OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        openat(AT_FDCWD, path, flags, Mode::empty())
    };
    let fd = match open(OFlag::O_NOATIME) {
        Err(e) if errno_is_privilege(e) => open(OFlag::empty()),
        r => r,
    };
    match fd {
        // SAFETY: the stream takes over a descriptor that nobody else owns.
        Ok(fd) => unsafe { libc::fdopendir(fd.into_raw_fd()).cast() },
        Err(e) => {
            Errno::set(e);
            std::ptr::null_mut()
        }
    }
}

/// None if there is no such directory.
fn opendir_and_stat(path: &str) -> Result<Option<(Dir, libc::statx)>> {
    let d = match xopendirat_nomod(AT_FDCWD, path) {
        Ok(d) => d,
        Err(e @ (Errno::ENOENT | Errno::ENOTDIR)) => {
            log_debug_errno!(e, "Failed to open directory {path}");
            return Ok(None);
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to open directory {path}")),
    };
    let request = StatxRequest {
        mandatory_mask: libc::STATX_MODE | libc::STATX_INO,
        optional_mask: libc::STATX_ATIME | libc::STATX_MTIME,
        mandatory_attributes: libc::STATX_ATTR_MOUNT_ROOT as u64,
        ..Default::default()
    };
    let (sx, _) = xstatx_full(d.as_fd(), "", libc::AT_EMPTY_PATH, request)
        .map_err(|e| log_error_errno!(e, "statx({path}) failed"))?;
    Ok(Some((d, sx)))
}

fn timestamp(t: Nsec) -> String {
    format_timestamp_style(t / NSEC_PER_USEC, TimestampStyle::Us).unwrap_or_else(|| "(null)".into())
}

fn needs_cleanup(t: &Times, cutoff: Nsec, sub_path: &str, age_by: AgeBy, is_dir: bool) -> bool {
    // In the words of stat(1).
    for (flag, time, name) in [
        (AgeBy::MTIME, t.mtime, "modify"),
        (AgeBy::ATIME, t.atime, "access"),
        (AgeBy::CTIME, t.ctime, "change"),
        (AgeBy::BTIME, t.btime, "birth"),
    ] {
        if age_by.contains(flag) && time != NSEC_INFINITY && time >= cutoff {
            let what = if is_dir { "Directory" } else { "File" };
            log_debug!(
                "{what} \"{sub_path}\": {name} time {} is too new.",
                timestamp(time)
            );
            return false;
        }
    }
    true
}

/// `LOCK_EX|LOCK_NB`, which is how others tell us that they still use something.
fn flock(fd: BorrowedFd) -> Result {
    // SAFETY: a system call without pointers.
    Errno::result(unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }).map(drop)
}

/// What does not change while descending.
struct Cleanup<'a> {
    c: &'a Context,
    cutoff: Nsec,
    age_by_file: AgeBy,
    age_by_dir: AgeBy,
}

impl Cleanup<'_> {
    /// `times` are those of the directory from before we opened it, to be restored. The last error is
    /// the result.
    fn dir_cleanup(
        &self,
        p: &str,
        d: &mut Dir,
        times: Option<&Times>,
        mountpoint: bool,
        maxdepth: u32,
        keep_this_level: bool,
    ) -> Result {
        let mut deleted = false;
        let mut r = Ok(());
        let names: Vec<_> = d
            .iter()
            .map_while(|de| Some(de.ok()?.file_name().to_owned()))
            .collect();
        for name in names {
            let name = name.to_string_lossy();
            if dot_or_dot_dot(&name) {
                continue;
            }
            match self.entry_cleanup(p, d.as_fd(), &name, mountpoint, maxdepth, keep_this_level) {
                Ok(b) => deleted |= b,
                Err((b, e)) => {
                    deleted |= b;
                    r = Err(e);
                }
            }
        }

        if deleted
            && let Some(t) = times.filter(|t| t.atime != NSEC_INFINITY || t.mtime != NSEC_INFINITY)
        {
            let show = |t| {
                if t == NSEC_INFINITY {
                    "(omitted)".into()
                } else {
                    timestamp(t)
                }
            };
            log_action!(
                self.c,
                "Would restore",
                "Restoring",
                "access and modification time on \"{p}\": {}, {}",
                show(t.atime),
                show(t.mtime)
            );
            let omit = libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            };
            let store = |t| {
                if t == NSEC_INFINITY {
                    omit
                } else {
                    timespec_store_nsec(t)
                }
            };
            if !self.c.args.dry_run
                && let Err(e) = futimens_opath(d.as_fd(), Some(&[store(t.atime), store(t.mtime)]))
            {
                log_warning_errno!(e, "Failed to revert timestamps of '{p}', ignoring");
            }
        }
        r
    }

    /// Returns whether something was deleted, also along with an error.
    #[expect(
        clippy::too_many_lines,
        reason = "a sequence of reasons to keep the entry, in the order of C's dir_cleanup()"
    )]
    fn entry_cleanup(
        &self,
        p: &str,
        dir_fd: BorrowedFd,
        name: &str,
        mountpoint: bool,
        maxdepth: u32,
        keep_this_level: bool,
    ) -> std::result::Result<bool, (bool, Errno)> {
        let c = self.c;
        let dry_run = c.args.dry_run;
        let request = StatxRequest {
            mandatory_mask: libc::STATX_TYPE | libc::STATX_MODE | libc::STATX_UID,
            optional_mask: libc::STATX_ATIME
                | libc::STATX_MTIME
                | libc::STATX_CTIME
                | libc::STATX_BTIME,
            mandatory_attributes: libc::STATX_ATTR_MOUNT_ROOT as u64,
            ..Default::default()
        };
        let sx = match xstatx_full(
            dir_fd,
            name,
            libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT,
            request,
        ) {
            Ok((sx, _)) => sx,
            Err(Errno::ENOENT) => return Ok(false),
            Err(e) => {
                // FUSE, NFS and SELinux may return EACCES.
                let level = if e == Errno::EACCES {
                    LOG_DEBUG
                } else {
                    LOG_ERR
                };
                log_full_errno!(level, e, "statx({p}/{name}) failed");
                return Ok(false);
            }
        };
        if is_mount_root(&sx) {
            log_debug!("Ignoring \"{p}/{name}\": different mount points.");
            return Ok(false);
        }

        let times = Times::new(&sx);
        let sub_path = path_join(&[p, name]);
        if c.items.contains_key(&sub_path) {
            log_debug!("Ignoring \"{sub_path}\": a separate entry exists.");
            return Ok(false);
        }
        if find_glob(c, &sub_path) {
            log_debug!("Ignoring \"{sub_path}\": a separate glob exists.");
            return Ok(false);
        }

        if is_dir(&sx) {
            let mut r = Ok(());
            if mountpoint && name == "lost+found" && sx.stx_uid == 0 {
                log_debug!("Ignoring directory \"{sub_path}\".");
                return Ok(false);
            }
            // Dropped only after the directory is removed, since it is locked.
            let mut _sub_dir = None;
            if maxdepth == 0 {
                log_warning!("Reached max depth on \"{sub_path}\".");
            } else {
                let mut sub_dir = match xopendirat_nomod(dir_fd, name) {
                    Ok(d) => d,
                    Err(Errno::ENOENT) => return Ok(false),
                    Err(e) => {
                        return Err((
                            false,
                            log_warning_errno!(
                                e,
                                "Opening directory \"{sub_path}\" failed, ignoring"
                            ),
                        ));
                    }
                };
                if !dry_run && let Err(e) = flock(sub_dir.as_fd()) {
                    log_debug_errno!(
                        e,
                        "Couldn't acquire exclusive BSD lock on directory \"{sub_path}\", skipping"
                    );
                    return Ok(false);
                }
                r = self.dir_cleanup(
                    &sub_path,
                    &mut sub_dir,
                    Some(&times),
                    false,
                    maxdepth - 1,
                    false,
                );
                _sub_dir = Some(sub_dir);
            }

            // The sticky bit has another meaning for directories, so it does not protect them.
            if keep_this_level {
                log_debug!("Keeping directory \"{sub_path}\".");
                return r.map(|()| false).map_err(|e| (false, e));
            }
            if !needs_cleanup(&times, self.cutoff, &sub_path, self.age_by_dir, true) {
                return r.map(|()| false).map_err(|e| (false, e));
            }

            log_action!(c, "Would remove", "Removing", "directory \"{sub_path}\"");
            if !dry_run {
                match unlinkat(dir_fd, name, UnlinkatFlags::RemoveDir) {
                    Ok(()) | Err(Errno::ENOENT) => {}
                    Err(Errno::ENOTEMPTY) => return r.map(|()| false).map_err(|e| (false, e)),
                    Err(e) => {
                        r = Err(log_warning_errno!(
                            e,
                            "Failed to remove directory \"{sub_path}\", ignoring"
                        ));
                    }
                }
            }
            return r.map(|()| true).map_err(|e| (true, e));
        }

        // That is our own convention, see the specification of XDG_RUNTIME_DIR.
        if libc::mode_t::from(sx.stx_mode) & libc::S_ISVTX != 0 {
            log_debug!("Skipping \"{sub_path}\": sticky bit set.");
            return Ok(false);
        }
        let type_ = mode_type(&sx);
        if mountpoint
            && type_ == libc::S_IFREG
            && sx.stx_uid == 0
            && matches!(name, ".journal" | "aquota.user" | "aquota.group")
        {
            log_debug!("Skipping \"{sub_path}\".");
            return Ok(false);
        }
        if type_ == libc::S_IFSOCK && unix_socket_alive(c, &sub_path) {
            log_debug!("Skipping \"{sub_path}\": live socket.");
            return Ok(false);
        }
        if matches!(type_, libc::S_IFCHR | libc::S_IFBLK) {
            log_debug!("Skipping \"{sub_path}\": a device.");
            return Ok(false);
        }
        if keep_this_level {
            log_debug!("Keeping \"{sub_path}\".");
            return Ok(false);
        }
        if !needs_cleanup(&times, self.cutoff, &sub_path, self.age_by_file, false) {
            return Ok(false);
        }

        // Holds the lock until the file is gone.
        let mut _fd = None;
        if !dry_run {
            match xopenat(dir_fd, name, LOCK_FLAGS) {
                Ok(fd) => {
                    if let Err(e @ Errno::EAGAIN) = flock(fd.as_fd()) {
                        log_debug_errno!(
                            e,
                            "Couldn't acquire exclusive BSD lock on file \"{sub_path}\", skipping"
                        );
                        return Ok(false);
                    }
                    _fd = Some(fd);
                }
                Err(Errno::ENOENT | Errno::ELOOP) => {}
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Opening file \"{sub_path}\" failed, proceeding without lock"
                    );
                }
            }
        }

        log_action!(c, "Would remove", "Removing", "\"{sub_path}\"");
        if !dry_run {
            match unlinkat(dir_fd, name, UnlinkatFlags::NoRemoveDir) {
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(e) => {
                    return Err((
                        true,
                        log_warning_errno!(e, "Failed to remove \"{sub_path}\", ignoring"),
                    ));
                }
            }
        }
        Ok(true)
    }
}

const LOCK_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_CLOEXEC)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_NOATIME)
    .union(OFlag::O_NONBLOCK)
    .union(OFlag::O_NOCTTY);

fn find_glob(c: &Context, path: &str) -> bool {
    let flags = libc::FNM_PATHNAME | libc::FNM_PERIOD;
    c.globs.values().any(|j| {
        c.arrays[*j]
            .items
            .iter()
            .any(|i| fnmatch(&i.path, path, flags))
    })
}

/// `remove()` of the C library: a file, or an empty directory. It is fine if there is nothing.
fn remove(instance: &str) -> Result {
    let path = CString::new(instance).map_err(|_e| Errno::EINVAL)?;
    // SAFETY: the path is a string that outlives the call.
    match Errno::result(unsafe { libc::remove(path.as_ptr()) }) {
        Ok(_) | Err(Errno::ENOENT) => Ok(()),
        Err(e) => Err(log_error_errno!(e, "rm {instance}")),
    }
}

fn remove_recursive(c: &Context, instance: &str, remove_instance: bool) -> Result {
    let Some((mut d, sx)) = opendir_and_stat(instance)? else {
        if remove_instance {
            log_action!(c, "Would remove", "Removing", "file \"{instance}\".");
            if !c.args.dry_run {
                remove(instance)?;
            }
        }
        return Ok(());
    };

    let cleanup = Cleanup {
        c,
        cutoff: NSEC_INFINITY,
        age_by_file: AgeBy::empty(),
        age_by_dir: AgeBy::empty(),
    };
    cleanup.dir_cleanup(instance, &mut d, None, is_mount_root(&sx), MAX_DEPTH, false)?;

    if remove_instance {
        log_action!(c, "Would remove", "Removing", "directory \"{instance}\".");
        if !c.args.dry_run
            && let Err(e) = unlinkat(AT_FDCWD, instance, UnlinkatFlags::RemoveDir)
        {
            let fatal = !matches!(e, Errno::ENOENT | Errno::ENOTEMPTY);
            log_full_errno!(
                if fatal { LOG_ERR } else { LOG_DEBUG },
                e,
                "Failed to remove {instance}"
            );
            if fatal {
                return Err(e);
            }
        }
    }
    Ok(())
}

fn purge_item_instance(c: &Context, _: &Item, instance: &str, _: Creation) -> Result {
    remove_recursive(c, instance, true)
}

pub fn purge_item(c: &Context, i: &Item) -> Result {
    if !i.type_.needs_purge() || !i.purge {
        return Ok(());
    }
    log_debug!(
        "Running purge action for entry {} {}",
        i.type_.as_char(),
        i.path
    );
    if i.type_.needs_glob() {
        return glob_item(c, i, purge_item_instance);
    }
    purge_item_instance(c, i, &i.path, Creation::Existing)
}

fn remove_item_instance(c: &Context, i: &Item, instance: &str, _: Creation) -> Result {
    if i.type_ == ItemType::RecursiveRemovePath {
        return remove_recursive(c, instance, true);
    }
    log_action!(c, "Would remove", "Removing", "\"{instance}\".");
    if c.args.dry_run {
        Ok(())
    } else {
        remove(instance)
    }
}

pub fn remove_item(c: &Context, i: &Item) -> Result {
    log_debug!(
        "Running remove action for entry {} {}",
        i.type_.as_char(),
        i.path
    );
    match i.type_ {
        ItemType::TruncateDirectory => remove_recursive(c, &i.path, false),
        ItemType::RemovePath | ItemType::RecursiveRemovePath => {
            glob_item(c, i, remove_item_instance)
        }
        _ => Ok(()),
    }
}

/// The time before which something is old. None if nothing is.
fn cutoff(i: &Item) -> Option<Usec> {
    now(libc::CLOCK_REALTIME).checked_sub(i.age?)
}

fn item_instance_needs_cleanup(i: &Item, instance: &str, sx: &libc::statx) -> bool {
    let Some(cutoff) = cutoff(i) else {
        return false;
    };
    let age_by = if is_dir(sx) {
        i.age_by_dir
    } else {
        i.age_by_file
    };
    needs_cleanup(
        &Times::new(sx),
        cutoff * NSEC_PER_USEC,
        instance,
        age_by,
        is_dir(sx),
    )
}

/// Something that a glob matched, by the descriptor of its directory, so that nobody can move it away
/// behind our back.
struct Instance<'a> {
    c: &'a Context,
    i: &'a Item,
    path: &'a str,
    parent_fd: OwnedFd,
    name: String,
    /// Opened with `O_PATH`.
    fd: OwnedFd,
    sx: libc::statx,
}

impl<'a> Instance<'a> {
    /// None if it is gone.
    fn open(c: &'a Context, i: &'a Item, path: &'a str) -> Result<Option<Self>> {
        let name = filename(path, "")?;
        let parent_fd = path_open_parent_safe(c, path, i.allow_failure)?;
        let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        let fd = match openat(&parent_fd, name.as_str(), flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::ENOENT | Errno::ENOTDIR) => return Ok(None),
            Err(e) => return Err(log_error_errno!(e, "Failed to open \"{path}\"")),
        };
        let request = StatxRequest {
            mandatory_mask: libc::STATX_TYPE | libc::STATX_MODE,
            optional_mask: libc::STATX_ATIME
                | libc::STATX_MTIME
                | libc::STATX_CTIME
                | libc::STATX_BTIME,
            ..Default::default()
        };
        let (sx, _) = xstatx_full(fd.as_fd(), "", libc::AT_EMPTY_PATH, request)
            .map_err(|e| log_error_errno!(e, "statx({path}) failed"))?;
        Ok(Some(Self {
            c,
            i,
            path,
            parent_fd,
            name,
            fd,
            sx,
        }))
    }

    fn check_same(&self, r: Result<bool>) -> bool {
        match r {
            Ok(true) => return true,
            Ok(false) => log_debug!("Skipping \"{}\": inode changed.", self.path),
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to verify that \"{}\" still refers to the same inode, skipping",
                    self.path
                );
            }
        }
        false
    }

    /// Whether the name still refers to `fd`.
    fn still_current(&self, fd: BorrowedFd) -> bool {
        let flags = libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT;
        match inode_same_at(fd, "", self.parent_fd.as_fd(), &self.name, flags) {
            Err(Errno::ENOENT | Errno::ENOTDIR) => false,
            r => self.check_same(r),
        }
    }

    fn open_directory_and_lock(&self) -> Result<Option<Dir>> {
        let d = match xopendirat_nomod(self.parent_fd.as_fd(), &self.name) {
            Ok(d) => d,
            Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP) => return Ok(None),
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to open directory \"{}\"",
                    self.path
                ));
            }
        };
        if !self.check_same(fd_inode_same(self.fd.as_fd(), d.as_fd())) {
            return Ok(None);
        }
        if !self.c.args.dry_run
            && let Err(e) = flock(d.as_fd())
        {
            log_debug_errno!(
                e,
                "Couldn't acquire exclusive BSD lock on directory \"{}\", skipping",
                self.path
            );
            return Ok(None);
        }
        Ok(Some(d))
    }

    fn remove_directory_if_empty(&self, d: &Dir, assume_empty: bool) -> Result {
        let path = self.path;
        if !assume_empty {
            match dir_is_empty_at(d.as_fd(), "", false) {
                Ok(true) => {}
                Ok(false) | Err(Errno::ENOENT | Errno::ENOTDIR) => return Ok(()),
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to determine whether \"{path}\" is empty"
                    ));
                }
            }
        }
        if !self.still_current(d.as_fd()) {
            return Ok(());
        }

        log_action!(self.c, "Would remove", "Removing", "directory \"{path}\".");
        if self.c.args.dry_run {
            return Ok(());
        }
        if let Err(e) = unlinkat(
            &self.parent_fd,
            self.name.as_str(),
            UnlinkatFlags::RemoveDir,
        ) {
            let fatal = !matches!(e, Errno::ENOENT | Errno::ENOTEMPTY | Errno::EBUSY);
            log_full_errno!(
                if fatal { LOG_ERR } else { LOG_DEBUG },
                e,
                "Failed to remove {path}"
            );
            if fatal {
                return Err(e);
            }
        }
        Ok(())
    }

    fn clean_remove(&self) -> Result {
        let (path, dry_run) = (self.path, self.c.args.dry_run);
        if path.ends_with('/') && !is_dir(&self.sx) {
            return Err(log_error_synthetic!(
                Errno::ENOTDIR,
                "\"{path}\" is not a directory."
            ));
        }
        if !item_instance_needs_cleanup(self.i, path, &self.sx) {
            return Ok(());
        }
        if is_dir(&self.sx) {
            let Some(d) = self.open_directory_and_lock()? else {
                return Ok(());
            };
            return self.remove_directory_if_empty(&d, false);
        }

        let mut _lock_fd = None;
        if !dry_run {
            match xopenat(self.parent_fd.as_fd(), &self.name, LOCK_FLAGS) {
                Ok(fd) => {
                    if !self.check_same(fd_inode_same(self.fd.as_fd(), fd.as_fd())) {
                        return Ok(());
                    }
                    if let Err(e @ Errno::EAGAIN) = flock(fd.as_fd()) {
                        log_debug_errno!(
                            e,
                            "Couldn't acquire shared BSD lock on file \"{path}\", skipping"
                        );
                        return Ok(());
                    }
                    _lock_fd = Some(fd);
                }
                Err(Errno::ENOENT | Errno::ELOOP) => {}
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Opening file \"{path}\" failed, proceeding without lock"
                    );
                }
            }
            if !self.still_current(self.fd.as_fd()) {
                return Ok(());
            }
        }

        let file = if self.i.type_ == ItemType::RecursiveRemovePath {
            "file "
        } else {
            ""
        };
        log_action!(self.c, "Would remove", "Removing", "{file}\"{path}\".");
        if !dry_run
            && let Err(e) = unlinkat(
                &self.parent_fd,
                self.name.as_str(),
                UnlinkatFlags::NoRemoveDir,
            )
            && e != Errno::ENOENT
        {
            log_warning_errno!(e, "Failed to remove \"{path}\", ignoring");
        }
        Ok(())
    }
}

fn clean_remove_item_instance(c: &Context, i: &Item, instance: &str, _: Creation) -> Result {
    match Instance::open(c, i, instance)? {
        Some(instance) => instance.clean_remove(),
        None => Ok(()),
    }
}

fn age_by_to_string(ab: AgeBy, is_dir: bool) -> String {
    [
        (AgeBy::ATIME, 'a'),
        (AgeBy::BTIME, 'b'),
        (AgeBy::CTIME, 'c'),
        (AgeBy::MTIME, 'm'),
    ]
    .into_iter()
    .filter(|(flag, _)| ab.contains(*flag))
    .map(|(_, c)| if is_dir { c.to_ascii_uppercase() } else { c })
    .collect()
}

fn clean_item_instance_from_dir(
    c: &Context,
    i: &Item,
    instance: &str,
    d: &mut Dir,
    sx: &libc::statx,
) -> Result {
    let Some(cutoff) = cutoff(i) else {
        return Ok(());
    };
    let mountpoint = is_mount_root(sx);
    if log_enabled(LOG_DEBUG) {
        log_debug!(
            "Cleanup threshold for {} \"{instance}\" is {}; age-by: {}{}",
            if mountpoint {
                "mount point"
            } else {
                "directory"
            },
            timestamp(cutoff * NSEC_PER_USEC),
            age_by_to_string(i.age_by_file, false),
            age_by_to_string(i.age_by_dir, true)
        );
    }
    let cleanup = Cleanup {
        c,
        cutoff: cutoff * NSEC_PER_USEC,
        age_by_file: i.age_by_file,
        age_by_dir: i.age_by_dir,
    };
    cleanup.dir_cleanup(
        instance,
        d,
        Some(&Times::new(sx)),
        mountpoint,
        MAX_DEPTH,
        i.keep_first_level,
    )
}

fn clean_item_instance(c: &Context, i: &Item, instance: &str, _: Creation) -> Result {
    match opendir_and_stat(instance)? {
        Some((mut d, sx)) => clean_item_instance_from_dir(c, i, instance, &mut d, &sx),
        None => Ok(()),
    }
}

fn clean_recursive_remove_item_instance(c: &Context, i: &Item, path: &str, _: Creation) -> Result {
    let Some(instance) = Instance::open(c, i, path)? else {
        return Ok(());
    };
    if !is_dir(&instance.sx) {
        return instance.clean_remove();
    }
    let Some(mut d) = instance.open_directory_and_lock()? else {
        return Ok(());
    };

    let request = StatxRequest {
        mandatory_mask: libc::STATX_TYPE | libc::STATX_MODE | libc::STATX_INO,
        optional_mask: libc::STATX_ATIME
            | libc::STATX_MTIME
            | libc::STATX_CTIME
            | libc::STATX_BTIME,
        mandatory_attributes: libc::STATX_ATTR_MOUNT_ROOT as u64,
        ..Default::default()
    };
    let (sx, _) = xstatx_full(d.as_fd(), "", libc::AT_EMPTY_PATH, request)
        .map_err(|e| log_error_errno!(e, "statx({path}) failed"))?;
    // Removing something in it makes the directory new.
    let cleanup_needed = item_instance_needs_cleanup(i, path, &sx);
    clean_item_instance_from_dir(c, i, path, &mut d, &sx)?;

    if i.keep_first_level || !cleanup_needed {
        return Ok(());
    }
    instance.remove_directory_if_empty(&d, c.args.dry_run)
}

pub fn clean_item(c: &Context, i: &Item) -> Result {
    use ItemType::*;

    if i.age.is_none() {
        return Ok(());
    }
    log_debug!(
        "Running clean action for entry {} {}",
        i.type_.as_char(),
        i.path
    );
    match i.type_ {
        CreateDirectory
        | TruncateDirectory
        | CreateSubvolume
        | CreateSubvolumeInheritQuota
        | CreateSubvolumeNewQuota
        | CopyFiles => clean_item_instance(c, i, &i.path, Creation::Existing),
        EmptyDirectory | IgnorePath | IgnoreDirectoryPath => glob_item(c, i, clean_item_instance),
        RemovePath => glob_item(c, i, clean_remove_item_instance),
        RecursiveRemovePath => glob_item(c, i, clean_recursive_remove_item_instance),
        _ => Ok(()),
    }
}
