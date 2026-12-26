//! Path resolution below a root directory, component by component.

use crate::fd_util::{AT_FDCWD, XAT_FDROOT, fd_get_path, fd_reopen, is_fdcwd, is_fdroot};
use crate::filesystems::AUTOFS_SUPER_MAGIC;
use crate::fs_util::{XOpenFlags, access_fd, readlinkat_malloc, xopenat, xopenat_full};
use crate::glyph_util::{Glyph, glyph};
use crate::log::{LOG_DEBUG, LOG_WARNING};
use crate::missing_syscall::{RESOLVE_IN_ROOT, RESOLVE_NO_SYMLINKS, openat2};
use crate::path_util::{
    dot_or_dot_dot, empty_or_root, empty_or_root_harder_to_null, path_extend,
    path_extract_directory, path_extract_filename, path_find_first_component, path_is_absolute,
    path_is_safe, path_is_valid, path_join, path_make_absolute_cwd, path_simplify, path_startswith,
};
use crate::stat_util::{
    FileStat, MODE_INVALID, StatxRequest, dir_fd_is_root, fd_is_fs_type, fd_verify_regular,
    fd_verify_socket, statx_inode_same, statx_mount_same, statx_verify_directory,
    statx_verify_regular, statx_verify_socket, xstatx_full,
};
use crate::string_util::strna;
use crate::user_util::uid_to_name;
use crate::{Errno, Result};
use nix::dir::Dir;
use nix::fcntl::{AtFlags, OFlag, open, openat};
use nix::sys::stat::{Mode, fstat, fstatat};
use nix::unistd::{AccessFlags, UnlinkatFlags, faccessat, unlinkat};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

/// How many components and symlinks to process before returning `ELOOP`.
pub const CHASE_MAX: u32 = 128;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ChaseFlags: u32 {
        /// The path does not include the root yet.
        const PREFIX_ROOT = 1 << 0;
        /// The path need not exist.
        const NONEXISTENT = 1 << 1;
        /// `EREMOTE` if there is an autofs mount point in the path.
        const NO_AUTOFS = 1 << 2;
        const TRIGGER_AUTOFS = 1 << 3;
        /// `ENOLINK` if somebody unprivileged leads us to something that is not theirs.
        const SAFE = 1 << 4;
        /// Preserve a trailing slash.
        const TRAIL_SLASH = 1 << 5;
        /// Only resolve the first symlink or `..`.
        const STEP = 1 << 6;
        /// Do not follow the last component.
        const NOFOLLOW = 1 << 7;
        /// Log about errors that would be silent otherwise. Looks up users, so not in PID 1.
        const WARN = 1 << 8;
        /// `ELOOP` for any symlink.
        const PROHIBIT_SYMLINKS = 1 << 9;
        /// Return a descriptor of the parent directory, along with the full path. The last
        /// component need not exist. If the result is the root or `.`, the descriptor is, too.
        const PARENT = 1 << 10;
        /// Create missing directories.
        const MKDIR_0755 = 1 << 11;
        /// Only return the last component of the path.
        const EXTRACT_FILENAME = 1 << 12;
        const MUST_BE_DIRECTORY = 1 << 13;
        const MUST_BE_REGULAR = 1 << 14;
        const MUST_BE_SOCKET = 1 << 15;
        /// Do not ask network file systems for fresh attributes, which may block. What `SAFE`
        /// checks may be outdated then.
        const NO_SYNC = 1 << 16;
    }
}

/// What rules out opening the path in one go, because it changes the way it is resolved, or asks for
/// checks of every component. `TRIGGER_AUTOFS` and `MUST_BE_*` are left to [`xopenat_full`], but
/// calls that go to the kernel directly have to check for [`MUST_BE_ANY`], too.
const NO_SHORTCUT: ChaseFlags = ChaseFlags::NONEXISTENT
    .union(ChaseFlags::NO_AUTOFS)
    .union(ChaseFlags::SAFE)
    .union(ChaseFlags::STEP)
    .union(ChaseFlags::PROHIBIT_SYMLINKS)
    .union(ChaseFlags::PARENT)
    .union(ChaseFlags::MKDIR_0755)
    .union(ChaseFlags::NO_SYNC);

const MUST_BE_ANY: ChaseFlags = ChaseFlags::MUST_BE_DIRECTORY
    .union(ChaseFlags::MUST_BE_REGULAR)
    .union(ChaseFlags::MUST_BE_SOCKET);

#[derive(Debug)]
pub struct Chased {
    /// The resolved path. For [`chase`] it includes the root.
    pub path: String,
    /// `O_PATH`, of the target, or of its directory with `PARENT`. `None` if it does not exist, and
    /// with `STEP`.
    pub fd: Option<OwnedFd>,
    /// Whether the target exists, which is only false with `NONEXISTENT`. With `STEP` instead
    /// whether the path is resolved completely.
    pub exists: bool,
}

impl Chased {
    /// The descriptor, `ENOENT` if there is none.
    pub fn into_fd(self) -> Result<OwnedFd> {
        self.fd.ok_or(Errno::ENOENT)
    }
}

fn chase_statx(fd: BorrowedFd, flags: ChaseFlags) -> Result<libc::statx> {
    let statx_flags = if flags.contains(ChaseFlags::NO_SYNC) {
        libc::AT_STATX_DONT_SYNC
    } else {
        0
    };
    let request = StatxRequest {
        mandatory_mask: libc::STATX_TYPE | libc::STATX_UID | libc::STATX_INO,
        mnt_id_best: true,
        ..Default::default()
    };
    Ok(xstatx_full(fd, "", statx_flags, request)?.0)
}

fn chase_statx_is_root(stx: &libc::statx, root_stx: &libc::statx) -> Result<bool> {
    Ok(statx_inode_same(stx, root_stx) && statx_mount_same(stx, root_stx)?)
}

/// Leaves everything to the kernel. `EOPNOTSUPP` if that is not possible.
fn chase_openat2(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
) -> Result<OwnedFd> {
    static CAN_OPENAT2: AtomicBool = AtomicBool::new(true);
    if !CAN_OPENAT2.load(Ordering::Relaxed)
        || flags
            .intersects(NO_SHORTCUT & !ChaseFlags::PROHIBIT_SYMLINKS | ChaseFlags::TRIGGER_AUTOFS)
        || (!is_fdroot(root_fd) && root_fd.as_raw_fd() != dir_fd.as_raw_fd())
    {
        return Err(Errno::EOPNOTSUPP);
    }

    let slash;
    let mut dir_fd = dir_fd;
    if is_fdroot(dir_fd) {
        if path_is_absolute(path) {
            dir_fd = AT_FDCWD;
        } else {
            slash = open(
                "/",
                OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH,
                Mode::empty(),
            )?;
            dir_fd = slash.as_fd();
        }
    }

    let mut oflags = OFlag::O_PATH | OFlag::O_CLOEXEC;
    oflags.set(OFlag::O_NOFOLLOW, flags.contains(ChaseFlags::NOFOLLOW));
    oflags.set(
        OFlag::O_DIRECTORY,
        flags.contains(ChaseFlags::MUST_BE_DIRECTORY),
    );
    let mut resolve = 0;
    if !is_fdroot(root_fd) {
        resolve |= RESOLVE_IN_ROOT;
    }
    if flags.contains(ChaseFlags::PROHIBIT_SYMLINKS) {
        resolve |= RESOLVE_NO_SYMLINKS;
    }

    let fd = openat2(dir_fd, path, oflags, resolve).map_err(|e| match e {
        Errno::ENOSYS => {
            CAN_OPENAT2.store(false, Ordering::Relaxed);
            Errno::EOPNOTSUPP
        }
        // EPERM is either a seccomp filter or an actual permission problem. EAGAIN is what `..`
        // below a root yields whenever something was mounted or renamed anywhere meanwhile.
        Errno::EPERM | Errno::EAGAIN => Errno::EOPNOTSUPP,
        e => e,
    })?;
    if flags.contains(ChaseFlags::MUST_BE_REGULAR) {
        fd_verify_regular(fd.as_fd())?;
    }
    if flags.contains(ChaseFlags::MUST_BE_SOCKET) {
        fd_verify_socket(fd.as_fd())?;
    }
    Ok(fd)
}

/// Opens the final target in the way the flags ask for.
fn chase_xopenat(
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
    mut open_flags: OFlag,
) -> Result<OwnedFd> {
    let mut xopen_flags = XOpenFlags::empty();
    if flags.contains(ChaseFlags::NOFOLLOW) {
        open_flags |= OFlag::O_NOFOLLOW;
    }
    if flags.contains(ChaseFlags::MUST_BE_DIRECTORY) {
        open_flags |= OFlag::O_DIRECTORY;
    }
    xopen_flags.set(
        XOpenFlags::REGULAR,
        flags.contains(ChaseFlags::MUST_BE_REGULAR),
    );
    xopen_flags.set(
        XOpenFlags::SOCKET,
        flags.contains(ChaseFlags::MUST_BE_SOCKET),
    );
    // Without O_PATH that happens anyway.
    let trigger = flags.contains(ChaseFlags::TRIGGER_AUTOFS) && open_flags.contains(OFlag::O_PATH);
    xopen_flags.set(XOpenFlags::TRIGGER_AUTOMOUNT, trigger);
    xopenat_full(dir_fd, path, open_flags, xopen_flags, MODE_INVALID)
}

/// Whether unprivileged code could lead us from its own files to somebody else's.
fn uid_unsafe_transition(a: libc::uid_t, b: libc::uid_t) -> bool {
    a != 0 && a != b
}

pub fn statx_unsafe_transition(a: &libc::statx, b: &libc::statx) -> Result<bool> {
    if a.stx_mask & b.stx_mask & libc::STATX_UID == 0 {
        return Err(Errno::ENODATA);
    }
    Ok(uid_unsafe_transition(a.stx_uid, b.stx_uid))
}

pub fn stat_unsafe_transition(a: &FileStat, b: &FileStat) -> bool {
    uid_unsafe_transition(a.st_uid, b.st_uid)
}

fn check_transition(
    (a, stx_a): (BorrowedFd, &libc::statx),
    (b, stx_b): (BorrowedFd, &libc::statx),
    path: &str,
    flags: ChaseFlags,
) -> Result {
    if !flags.contains(ChaseFlags::SAFE) || !statx_unsafe_transition(stx_a, stx_b)? {
        return Ok(());
    }
    if flags.contains(ChaseFlags::WARN) {
        let name = |fd| fd_get_path(fd).ok();
        let user = |fd| fstat(fd).ok().map(|st| uid_to_name(st.st_uid));
        log_warning!(
            "Detected unsafe path transition {} (owned by {}) {} {} (owned by {}) during canonicalization of {path}.",
            strna(name(a).as_deref()),
            strna(user(a).as_deref()),
            glyph(Glyph::ArrowRight),
            strna(name(b).as_deref()),
            strna(user(b).as_deref()),
        );
    }
    Err(Errno::ENOLINK)
}

fn log_autofs_mount_point(fd: BorrowedFd, path: &str, flags: ChaseFlags) -> Errno {
    if flags.contains(ChaseFlags::WARN) {
        let name = fd_get_path(fd).ok();
        log_warning!(
            "Detected autofs mount point '{}' during canonicalization of '{path}'.",
            strna(name.as_deref())
        );
    }
    Errno::EREMOTE
}

fn log_prohibited_symlink(fd: BorrowedFd, flags: ChaseFlags) -> Errno {
    if flags.contains(ChaseFlags::WARN) {
        let name = fd_get_path(fd).ok();
        log_warning!(
            "Detected symlink where no symlink is allowed at '{}', refusing.",
            strna(name.as_deref())
        );
    }
    Errno::ELOOP
}

/// Resolves the symlinks of a path.
///
/// `root_fd` is the boundary: neither `..` nor symlinks lead out of it, and absolute symlinks start
/// there. `XAT_FDROOT` means no boundary. The path starts at `dir_fd`, which has to be below
/// `root_fd`, unless it is absolute, in which case it starts at `root_fd`. `XAT_FDROOT` as `dir_fd`
/// stands for `root_fd`; `AT_FDCWD` is only allowed without a boundary.
///
/// The path returned is relative to `dir_fd`, unless it is absolute, in which case it is relative to
/// `root_fd`. It is absolute if there is no boundary and the path given was absolute or relative
/// to the root directory, or if an absolute symlink led away from `dir_fd`.
pub fn chaseat(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
) -> Result<Chased> {
    chaseat_internal(root_fd, dir_fd, path, flags, true)
}

/// Like [`chaseat`], without the path, which is faster.
pub fn chaseat_fd(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
) -> Result<OwnedFd> {
    chaseat_internal(root_fd, dir_fd, path, flags, false)?.into_fd()
}

#[expect(clippy::too_many_lines, reason = "one function in C as well")]
fn chaseat_internal(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    mut flags: ChaseFlags,
    want_path: bool,
) -> Result<Chased> {
    let (mut root_fd, mut dir_fd) = (root_fd, dir_fd);
    let step = flags.contains(ChaseFlags::STEP);
    if is_fdcwd(root_fd) || dir_fd_is_root(root_fd)? {
        root_fd = XAT_FDROOT;
    }
    if dir_fd_is_root(dir_fd)? && is_fdroot(root_fd) {
        dir_fd = XAT_FDROOT;
    }
    if is_fdroot(dir_fd) || path_is_absolute(path) {
        dir_fd = root_fd;
    }
    let path = if path.is_empty() { "." } else { path };

    let mut append_trail_slash = false;
    if path.ends_with('/') || path.ends_with("/.") {
        flags |= ChaseFlags::MUST_BE_DIRECTORY;
        append_trail_slash = flags.contains(ChaseFlags::TRAIL_SLASH);
    } else if dot_or_dot_dot(path) || path.ends_with("/..") {
        flags |= ChaseFlags::MUST_BE_DIRECTORY;
    }
    if flags.contains(ChaseFlags::PARENT) {
        flags |= ChaseFlags::MUST_BE_DIRECTORY;
    }
    if (flags & MUST_BE_ANY).bits().count_ones() > 1 {
        return Err(Errno::EBADSLT);
    }

    if !want_path {
        let shortcut = match chase_openat2(root_fd, dir_fd, path, flags) {
            Err(Errno::EOPNOTSUPP) if is_fdroot(root_fd) && !flags.intersects(NO_SHORTCUT) => Some(
                chase_xopenat(dir_fd, path, flags, OFlag::O_PATH | OFlag::O_CLOEXEC)?,
            ),
            Err(Errno::EOPNOTSUPP) => None,
            r => Some(r?),
        };
        if let Some(fd) = shortcut {
            return Ok(Chased {
                path: String::new(),
                fd: Some(fd),
                exists: true,
            });
        }
    }

    let same_start = root_fd.as_raw_fd() == dir_fd.as_raw_fd();
    let has_root = !is_fdroot(root_fd);
    // Also relative to a root below ours if we leave dir_fd, see absolute symlinks below.
    let mut need_absolute =
        (!has_root || !same_start) && (is_fdroot(dir_fd) || path_is_absolute(path));

    // What is resolved already, and what is left to do.
    let mut done = String::from(if need_absolute { "/" } else { "" });
    let mut todo = String::from(path);

    let mut fd = xopenat(
        dir_fd,
        "",
        OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH,
    )?;
    let mut stx = chase_statx(fd.as_fd(), flags)?;
    let root_stx = match has_root {
        true if same_start => Some(stx),
        true => Some(chase_statx(root_fd, flags)?),
        false => None,
    };

    let mut exists = true;
    let mut chased_one = false;
    let mut n_steps = 0;
    loop {
        // Somebody may change the tree behind our back and send us in circles.
        if n_steps > CHASE_MAX {
            return Err(Errno::ELOOP);
        }
        n_steps += 1;

        let mut rest = todo.as_str();
        let Some(first) = path_find_first_component(&mut rest, true)? else {
            todo.clear();
            break;
        };
        let first = first.name.to_owned();
        todo = rest.to_owned();

        if first == ".." {
            // At the top, going up changes nothing. Besides the path, the inode is checked, in
            // case somebody moves directories around. The path alone only says something if we
            // started at the root.
            if let Some(root_stx) = &root_stx
                && ((same_start && empty_or_root(Some(&done)))
                    || chase_statx_is_root(&stx, root_stx)?)
            {
                if step {
                    chased_one = true;
                    break;
                }
                continue;
            }

            let up = OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_PATH | OFlag::O_DIRECTORY;
            let fd_parent = openat(&fd, "..", up, Mode::empty())?;
            let stx_parent = chase_statx(fd_parent.as_fd(), flags)?;

            // The same directory again? Then this may be the root directory of the host.
            if statx_inode_same(&stx_parent, &stx) && dir_fd_is_root(fd.as_fd())? {
                if step {
                    chased_one = true;
                    break;
                }
                continue;
            }

            match path_extract_directory(&done) {
                Ok(parent) => done = parent,
                Err(Errno::EDESTADDRREQ) => done.clear(),
                // Above of where we started.
                Err(Errno::EINVAL) => {
                    if !done.is_empty() && !path_is_valid(&done) {
                        return Err(Errno::EINVAL);
                    }
                    path_extend(&mut done, &[".."]);
                }
                Err(e) => return Err(e),
            }
            if step {
                chased_one = true;
                break;
            }
            check_transition(
                (fd.as_fd(), &stx),
                (fd_parent.as_fd(), &stx_parent),
                path,
                flags,
            )?;

            // At the end of the path this is the target, while its parent was asked for.
            if flags.contains(ChaseFlags::PARENT) && todo.is_empty() {
                // The root directory and "." are their own parents.
                let stay = empty_or_root(Some(&done))
                    || match &root_stx {
                        Some(root_stx) => chase_statx_is_root(&stx_parent, root_stx)?,
                        None => false,
                    };
                if stay {
                    (stx, fd) = (stx_parent, fd_parent);
                    break;
                }
                let fd_grandparent = openat(&fd_parent, "..", up, Mode::empty())?;
                let stx_grandparent = chase_statx(fd_grandparent.as_fd(), flags)?;
                check_transition(
                    (fd_parent.as_fd(), &stx_parent),
                    (fd_grandparent.as_fd(), &stx_grandparent),
                    path,
                    flags,
                )?;
                (stx, fd) = (stx_grandparent, fd_grandparent);
                break;
            }

            (stx, fd) = (stx_parent, fd_parent);
            continue;
        }

        let mut xopen_flags = XOpenFlags::empty();
        xopen_flags.set(
            XOpenFlags::TRIGGER_AUTOMOUNT,
            flags.contains(ChaseFlags::TRIGGER_AUTOFS),
        );
        let pin = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let child = match xopenat_full(fd.as_fd(), &first, pin, xopen_flags, MODE_INVALID) {
            Ok(child) => child,
            // Nothing but a plain path may follow what does not exist.
            Err(Errno::ENOENT) if todo.is_empty() || path_is_safe(&todo) => {
                if flags.contains(ChaseFlags::MKDIR_0755)
                    && (!todo.is_empty()
                        || !flags.intersects(ChaseFlags::PARENT | ChaseFlags::NONEXISTENT))
                {
                    let create = OFlag::O_DIRECTORY | OFlag::O_CREAT | OFlag::O_EXCL;
                    xopenat(fd.as_fd(), &first, create | pin)?
                } else if flags.contains(ChaseFlags::PARENT) && todo.is_empty() {
                    path_extend(&mut done, &[&first]);
                    break;
                } else if flags.contains(ChaseFlags::NONEXISTENT) {
                    path_extend(&mut done, &[&first, &todo]);
                    exists = false;
                    break;
                } else {
                    return Err(Errno::ENOENT);
                }
            }
            Err(e) => return Err(e),
        };
        let stx_child = chase_statx(child.as_fd(), flags)?;
        check_transition((fd.as_fd(), &stx), (child.as_fd(), &stx_child), path, flags)?;

        if flags.contains(ChaseFlags::NO_AUTOFS)
            && fd_is_fs_type(child.as_fd(), AUTOFS_SUPER_MAGIC) == Ok(true)
        {
            return Err(log_autofs_mount_point(child.as_fd(), path, flags));
        }

        let is_symlink = u32::from(stx_child.stx_mode) & libc::S_IFMT == libc::S_IFLNK;
        if is_symlink && !(flags.contains(ChaseFlags::NOFOLLOW) && todo.is_empty()) {
            if flags.contains(ChaseFlags::PROHIBIT_SYMLINKS) {
                return Err(log_prohibited_symlink(child.as_fd(), flags));
            }
            let mut destination = readlinkat_malloc(fd.as_fd(), &first)?;
            if destination.is_empty() {
                return Err(Errno::EINVAL);
            }
            if path_is_absolute(&destination) {
                fd = fd_reopen(
                    root_fd,
                    OFlag::O_CLOEXEC | OFlag::O_PATH | OFlag::O_DIRECTORY,
                )?;
                stx = chase_statx(fd.as_fd(), flags)?;
                check_transition((child.as_fd(), &stx_child), (fd.as_fd(), &stx), path, flags)?;
                if !same_start {
                    need_absolute = true;
                }
                done.clear();
                if need_absolute {
                    done.push('/');
                }
            }
            path_extend(&mut destination, &[&todo]);
            todo = destination;
            if step {
                chased_one = true;
                break;
            }
            continue;
        }

        path_extend(&mut done, &[&first]);
        if flags.contains(ChaseFlags::PARENT) && todo.is_empty() {
            break;
        }
        (stx, fd) = (stx_child, child);
    }

    if chased_one {
        if done.is_empty() {
            done.push_str(if append_trail_slash { "./" } else { "." });
        }
        let mut rest = todo.as_str();
        if let Some(c) = path_find_first_component(&mut rest, true)? {
            path_extend(&mut done, &[c.rest]);
        }
        return Ok(Chased {
            path: done,
            fd: None,
            exists: false,
        });
    }

    if exists {
        if flags.contains(ChaseFlags::MUST_BE_DIRECTORY) {
            statx_verify_directory(&stx)?;
        }
        if flags.contains(ChaseFlags::MUST_BE_REGULAR) {
            statx_verify_regular(&stx)?;
        }
        if flags.contains(ChaseFlags::MUST_BE_SOCKET) {
            statx_verify_socket(&stx)?;
        }
    }

    if flags.contains(ChaseFlags::EXTRACT_FILENAME) && !done.is_empty() {
        done = match path_extract_filename(&done) {
            Err(Errno::EADDRNOTAVAIL) => String::new(),
            r => r?,
        };
    }
    if done.is_empty() {
        done.push('.');
    }
    if append_trail_slash {
        done.push('/');
    }
    Ok(Chased {
        path: done,
        fd: (exists && !step).then_some(fd),
        exists: exists || step,
    })
}

/// Resolves the symlinks of a path below a root directory, which the path includes unless
/// `PREFIX_ROOT` is given. `ECHRNG` if it is not below the root.
pub fn chase(path: &str, root: Option<&str>, flags: ChaseFlags) -> Result<Chased> {
    chase_internal(path, root, flags, true)
}

/// Like [`chase`], without the path, which is faster.
pub fn chase_fd(path: &str, root: Option<&str>, flags: ChaseFlags) -> Result<OwnedFd> {
    chase_internal(path, root, flags, false)?.into_fd()
}

fn chase_internal(
    path: &str,
    root: Option<&str>,
    flags: ChaseFlags,
    want_path: bool,
) -> Result<Chased> {
    if path.is_empty() {
        return Err(Errno::EINVAL);
    }

    let mut root_abs = None;
    let mut absolute = None;
    if let Some(root) = empty_or_root_harder_to_null(root)? {
        // The root is not resolved, but free of superfluous slashes.
        let root = path_simplify(&path_make_absolute_cwd(root)?);
        if flags.contains(ChaseFlags::PREFIX_ROOT) {
            absolute = Some(path_join(&[&root, path]));
        }
        root_abs = Some(root);
    }
    let root = root_abs.as_deref().unwrap_or("/");
    let absolute = match absolute {
        Some(p) => p,
        None => path_make_absolute_cwd(path)?,
    };
    let Some(path) = path_startswith(&absolute, root) else {
        log_full!(
            if flags.contains(ChaseFlags::WARN) {
                LOG_WARNING
            } else {
                LOG_DEBUG
            },
            "Specified path '{absolute}' is outside of specified root directory '{root}', refusing to resolve."
        );
        return Err(Errno::ECHRNG);
    };

    let root_fd;
    let mut fd = XAT_FDROOT;
    if !empty_or_root(Some(root)) {
        root_fd = open(
            root,
            OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH,
            Mode::empty(),
        )?;
        fd = root_fd.as_fd();
    }
    let mut c = chaseat_internal(fd, fd, path, flags & !ChaseFlags::PREFIX_ROOT, want_path)?;

    // Below a root the result is relative, else it is absolute.
    if want_path && !flags.contains(ChaseFlags::EXTRACT_FILENAME) && !empty_or_root(Some(root)) {
        c.path = path_join(&[
            root,
            if matches!(c.path.as_str(), "." | "./") {
                &c.path[1..]
            } else {
                &c.path
            },
        ]);
    }
    Ok(c)
}

/// Prefixes the path [`chaseat`] returned with the root its descriptor was opened from.
pub fn chaseat_prefix_root(path: &str, root: Option<&str>) -> Result<String> {
    if path_is_absolute(path) {
        return Ok(path.into());
    }
    let root = match empty_or_root_harder_to_null(root) {
        Err(Errno::ENOENT) => root,
        r => r?,
    };
    let root = root
        .filter(|r| !empty_or_root(Some(r)))
        .ok_or(Errno::EINVAL)?;
    let root = path_simplify(&path_make_absolute_cwd(root)?);
    let path = if path == "." || path.starts_with("./") {
        &path[1..]
    } else {
        path
    };
    Ok(path_join(&[&root, path]))
}

/// `path_extract_filename()` for the result of [`chase`], for which it is the same as asking for
/// `EXTRACT_FILENAME`.
pub fn chase_extract_filename(path: &str, root: Option<&str>) -> Result<String> {
    if !path_is_absolute(path) {
        return Err(Errno::EINVAL);
    }
    let root = match empty_or_root_harder_to_null(root) {
        Err(Errno::ENOENT) => root,
        r => r?,
    };
    let mut path = path;
    if let Some(root) = root.filter(|r| !empty_or_root(Some(r))) {
        path = path_startswith(path, &path_make_absolute_cwd(root)?).ok_or(Errno::EINVAL)?;
    }
    if !path.is_empty() {
        match path_extract_filename(path) {
            Err(Errno::EADDRNOTAVAIL) => {}
            r => return r,
        }
    }
    Ok(".".into())
}

/// Where a path to be resolved starts: a root directory by name, or descriptors as for [`chaseat`].
#[derive(Clone, Copy)]
enum Base<'a> {
    Root(Option<&'a str>),
    At(BorrowedFd<'a>, BorrowedFd<'a>),
}

impl Base<'_> {
    fn chase(self, path: &str, flags: ChaseFlags, want_path: bool) -> Result<Chased> {
        match self {
            Base::Root(root) => chase_internal(path, root, flags, want_path),
            Base::At(root_fd, dir_fd) => chaseat_internal(root_fd, dir_fd, path, flags, want_path),
        }
    }

    /// Whether this is what system calls do by themselves.
    fn is_plain(self) -> bool {
        match self {
            Base::Root(root) => empty_or_root(root),
            Base::At(root_fd, dir_fd) => is_fdroot(root_fd) && is_fdcwd(dir_fd),
        }
    }

    fn open(
        self,
        path: &str,
        flags: ChaseFlags,
        open_flags: OFlag,
        want_path: bool,
    ) -> Result<(String, OwnedFd)> {
        if self.is_plain() && !want_path && !flags.intersects(NO_SHORTCUT) {
            return Ok((
                String::new(),
                chase_xopenat(AT_FDCWD, path, flags, open_flags)?,
            ));
        }

        let c = self.chase(
            path,
            (flags | ChaseFlags::PARENT) & !ChaseFlags::MUST_BE_REGULAR,
            true,
        )?;
        let path_fd = c.fd.ok_or(Errno::EBADF)?;
        let open_name = if flags.contains(ChaseFlags::PARENT) {
            String::new()
        } else if flags.contains(ChaseFlags::EXTRACT_FILENAME) {
            c.path.clone()
        } else {
            match self {
                Base::Root(root) => chase_extract_filename(&c.path, root)?,
                Base::At(..) => match path_extract_filename(&c.path) {
                    Err(Errno::EADDRNOTAVAIL) => String::new(),
                    r => r?,
                },
            }
        };
        // That reopens the directory.
        if open_name.is_empty() && open_flags.contains(OFlag::O_CREAT) {
            return Err(Errno::EISDIR);
        }
        let fd = chase_xopenat(
            path_fd.as_fd(),
            &open_name,
            flags,
            open_flags | OFlag::O_NOFOLLOW,
        )?;
        Ok((c.path, fd))
    }

    fn opendir(self, path: &str, flags: ChaseFlags, want_path: bool) -> Result<(String, Dir)> {
        let oflags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        if self.is_plain() && !want_path && !flags.intersects(NO_SHORTCUT) {
            return Ok((
                String::new(),
                Dir::from_fd(open(path, oflags, Mode::empty())?)?,
            ));
        }
        let extra = if matches!(self, Base::Root(_)) {
            ChaseFlags::MUST_BE_DIRECTORY
        } else {
            ChaseFlags::empty()
        };
        let c = self.chase(path, flags | extra, want_path)?;
        Ok((
            c.path,
            Dir::from_fd(xopenat(c.fd.ok_or(Errno::EBADF)?.as_fd(), "", oflags)?)?,
        ))
    }

    fn stat(self, path: &str, flags: ChaseFlags, want_path: bool) -> Result<(String, FileStat)> {
        if self.is_plain() && !want_path && !flags.intersects(NO_SHORTCUT | MUST_BE_ANY) {
            return Ok((String::new(), fstatat(AT_FDCWD, path, at_flags(flags))?));
        }
        let c = self.chase(path, flags, want_path)?;
        Ok((c.path, fstat(c.fd.ok_or(Errno::EBADF)?)?))
    }

    fn access(self, path: &str, flags: ChaseFlags, mode: i32, want_path: bool) -> Result<String> {
        if self.is_plain() && !want_path && !flags.intersects(NO_SHORTCUT | MUST_BE_ANY) {
            faccessat(
                AT_FDCWD,
                path,
                AccessFlags::from_bits_retain(mode),
                at_flags(flags),
            )?;
            return Ok(String::new());
        }
        let c = self.chase(path, flags, want_path)?;
        access_fd(c.fd.ok_or(Errno::EBADF)?.as_fd(), mode)?;
        Ok(c.path)
    }

    fn unlink(self, path: &str, flags: ChaseFlags, how: UnlinkatFlags) -> Result<String> {
        let flags = flags | ChaseFlags::PARENT | ChaseFlags::NOFOLLOW;
        let oflags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let (p, fd) = self.open(path, flags, oflags, true)?;
        unlinkat(&fd, path_extract_filename(&p)?.as_str(), how)?;
        Ok(p)
    }

    fn open_parent(self, path: &str, flags: ChaseFlags) -> Result<(String, OwnedFd)> {
        let c = self.chase(
            path,
            flags | ChaseFlags::PARENT | ChaseFlags::EXTRACT_FILENAME,
            true,
        )?;
        Ok((c.path, c.fd.ok_or(Errno::EBADF)?))
    }
}

fn at_flags(flags: ChaseFlags) -> AtFlags {
    if flags.contains(ChaseFlags::NOFOLLOW) {
        AtFlags::AT_SYMLINK_NOFOLLOW
    } else {
        AtFlags::empty()
    }
}

// Where only the result of the operation is needed there is a function without the path, which
// leaves simple cases to the kernel.

pub fn chase_and_open(
    path: &str,
    root: Option<&str>,
    flags: ChaseFlags,
    open_flags: OFlag,
) -> Result<OwnedFd> {
    Ok(Base::Root(root).open(path, flags, open_flags, false)?.1)
}

/// Also returns the resolved path.
pub fn chase_and_open_full(
    path: &str,
    root: Option<&str>,
    flags: ChaseFlags,
    open_flags: OFlag,
) -> Result<(String, OwnedFd)> {
    Base::Root(root).open(path, flags, open_flags, true)
}

pub fn chase_and_opendir(path: &str, root: Option<&str>, flags: ChaseFlags) -> Result<Dir> {
    Ok(Base::Root(root).opendir(path, flags, false)?.1)
}

pub fn chase_and_opendir_full(
    path: &str,
    root: Option<&str>,
    flags: ChaseFlags,
) -> Result<(String, Dir)> {
    Base::Root(root).opendir(path, flags, true)
}

pub fn chase_and_stat(path: &str, root: Option<&str>, flags: ChaseFlags) -> Result<FileStat> {
    Ok(Base::Root(root).stat(path, flags, false)?.1)
}

pub fn chase_and_stat_full(
    path: &str,
    root: Option<&str>,
    flags: ChaseFlags,
) -> Result<(String, FileStat)> {
    Base::Root(root).stat(path, flags, true)
}

pub fn chase_and_access(
    path: &str,
    root: Option<&str>,
    flags: ChaseFlags,
    access_mode: i32,
) -> Result {
    Base::Root(root)
        .access(path, flags, access_mode, false)
        .map(drop)
}

pub fn chase_and_access_full(
    path: &str,
    root: Option<&str>,
    flags: ChaseFlags,
    access_mode: i32,
) -> Result<String> {
    Base::Root(root).access(path, flags, access_mode, true)
}

/// Returns the path that was removed.
pub fn chase_and_unlink(
    path: &str,
    root: Option<&str>,
    flags: ChaseFlags,
    how: UnlinkatFlags,
) -> Result<String> {
    Base::Root(root).unlink(path, flags, how)
}

/// Returns the last component, and a descriptor of the directory it is in.
pub fn chase_and_open_parent(
    path: &str,
    root: Option<&str>,
    flags: ChaseFlags,
) -> Result<(String, OwnedFd)> {
    Base::Root(root).open_parent(path, flags)
}

pub fn chase_and_openat(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
    open_flags: OFlag,
) -> Result<OwnedFd> {
    Ok(Base::At(root_fd, dir_fd)
        .open(path, flags, open_flags, false)?
        .1)
}

pub fn chase_and_openat_full(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
    open_flags: OFlag,
) -> Result<(String, OwnedFd)> {
    Base::At(root_fd, dir_fd).open(path, flags, open_flags, true)
}

pub fn chase_and_opendirat(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
) -> Result<Dir> {
    Ok(Base::At(root_fd, dir_fd).opendir(path, flags, false)?.1)
}

pub fn chase_and_opendirat_full(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
) -> Result<(String, Dir)> {
    Base::At(root_fd, dir_fd).opendir(path, flags, true)
}

pub fn chase_and_statat(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
) -> Result<FileStat> {
    Ok(Base::At(root_fd, dir_fd).stat(path, flags, false)?.1)
}

pub fn chase_and_statat_full(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
) -> Result<(String, FileStat)> {
    Base::At(root_fd, dir_fd).stat(path, flags, true)
}

pub fn chase_and_accessat(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
    access_mode: i32,
) -> Result {
    Base::At(root_fd, dir_fd)
        .access(path, flags, access_mode, false)
        .map(drop)
}

pub fn chase_and_accessat_full(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
    access_mode: i32,
) -> Result<String> {
    Base::At(root_fd, dir_fd).access(path, flags, access_mode, true)
}

pub fn chase_and_unlinkat(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
    how: UnlinkatFlags,
) -> Result<String> {
    Base::At(root_fd, dir_fd).unlink(path, flags, how)
}

pub fn chase_and_open_parent_at(
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    flags: ChaseFlags,
) -> Result<(String, OwnedFd)> {
    Base::At(root_fd, dir_fd).open_parent(path, flags)
}

#[cfg(test)]
#[path = "tests/chase.rs"]
mod tests;
