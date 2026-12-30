//! What the child processes of nspawn set up in the root directory of the container.

use std::os::fd::{AsFd, BorrowedFd, IntoRawFd};

use nix::fcntl::{AT_FDCWD, AtFlags, OFlag, open};
use nix::mount::MsFlags;
use nix::sys::stat::{Mode, SFlag, major, makedev, minor, mknod, stat};
use nix::unistd::{AccessFlags, Gid, Uid, access, fchownat, mkdir, mkfifo, unlink};
use sd_basic::capability_util::{
    CAP_MASK_UNSET, CapabilityQuintet, capability_quintet_enforce, capability_quintet_mangle,
};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::config::HAVE_SELINUX;
use sd_basic::config::{LIBEXECDIR, TTY_GID, ZONEINFO_DIR};
use sd_basic::const_concat;
use sd_basic::copy::{CopyFlags, copy_file, copy_file_atomic};
use sd_basic::errno::{errno_is_fs_write_refused, errno_is_privilege};
use sd_basic::fd_util::rearrange_stdio;
use sd_basic::fileio::{WriteStringFileFlags, read_virtual_file, write_string_file};
use sd_basic::fs_util::{
    chmod_and_chown, open_mkdir_at, readlink_and_make_absolute, readlink_malloc, touch,
};
use sd_basic::hostname_setup::sethostname_idempotent;
use sd_basic::id128::{
    Id128Flags, errno_is_machine_id_unset, id128_get_machine, id128_write, sd_id128_get_machine,
    sd_id128_randomize,
};
use sd_basic::io_util::loop_write;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING, log_dup_console};
use sd_basic::mkdir::mkdir_p;
use sd_basic::mount_util::{mount_follow_verbose, mount_nofollow_verbose};
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::path_util::{
    path_equal, path_extract_directory, path_join, path_make_relative, path_startswith_set,
};
use sd_basic::shift_uid::path_patch_uid;
use sd_basic::socket_util::send_one_fd;
use sd_basic::stat_util::{dir_is_empty, stat_verify_device_node};
use sd_basic::terminal_util::{TTY_MODE, open_terminal};
use sd_basic::umask_util::UmaskGuard;
use sd_basic::user_util::{GID_INVALID, UID_INVALID, uid_is_valid};
use sd_basic::volatile_util::VolatileMode;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error, log_error_errno,
    log_error_errno_field, log_full, log_full_errno, log_notice, log_warning, log_warning_errno,
};
use sd_bus::Bus;
use sd_bus::bus_util::bus_name_has_owner;
use sd_bus_shared::bus_locator::{BUS_RESOLVE_MGR, bus_get_property_value};
use sd_shared::log_error_synthetic;

use super::options::Args;
use crate::nspawn_mount::{CustomMount, CustomMountType, MountSettingsMask, mount_custom};
use crate::nspawn_settings::{
    LinkJournal, ResolvConfMode, StartMode, TimezoneMode, UserNamespaceMode, UserNamespaceOwnership,
};

pub const NSPAWN_MOUNT_TUNNEL: &str = "/run/host/incoming";

const PRIVATE_UPLINK_RESOLV_CONF: &str = "/run/systemd/resolve/resolv.conf";
const PRIVATE_STUB_RESOLV_CONF: &str = "/run/systemd/resolve/stub-resolv.conf";
const PRIVATE_STATIC_RESOLV_CONF: &str = const_concat!(LIBEXECDIR, "/resolv.conf");

const REMOUNT_RO: MsFlags = MsFlags::MS_BIND
    .union(MsFlags::MS_REMOUNT)
    .union(MsFlags::MS_RDONLY)
    .union(MsFlags::MS_NOSUID)
    .union(MsFlags::MS_NODEV);

impl Args {
    /// Whether what the outer child creates has to be given to the users of the container. If there
    /// is no user namespace they are the same, and in managed mode we are in it already.
    pub fn in_child_chown(&self) -> bool {
        matches!(
            self.userns_mode,
            UserNamespaceMode::Pick | UserNamespaceMode::Fixed
        )
    }

    /// `path` can be empty for `fd` itself.
    pub fn userns_chown_at(
        &self,
        fd: BorrowedFd,
        path: &str,
        uid: libc::uid_t,
        gid: libc::gid_t,
        mut flags: AtFlags,
    ) -> Result {
        if !self.in_child_chown() || (uid == UID_INVALID && gid == GID_INVALID) {
            return Ok(());
        }
        let shift = |id: u32| {
            if id == u32::MAX {
                return Ok(None);
            }
            id.checked_add(self.uid_shift)
                .filter(|_| id < self.uid_range)
                .map(Some)
                .ok_or(Errno::EOVERFLOW)
        };
        let uid = shift(uid)?.map(Uid::from_raw);
        let gid = shift(gid)?.map(Gid::from_raw);
        if path.is_empty() {
            flags |= AtFlags::AT_EMPTY_PATH;
        }
        fchownat(fd, path, uid, gid, flags)
    }

    pub fn userns_lchown(&self, path: &str, uid: libc::uid_t, gid: libc::gid_t) -> Result {
        self.userns_chown_at(AT_FDCWD, path, uid, gid, AtFlags::AT_SYMLINK_NOFOLLOW)
    }

    /// Does nothing if the directory exists.
    pub fn userns_mkdir(
        &self,
        root: Option<&str>,
        path: &str,
        mode: libc::mode_t,
        uid: libc::uid_t,
        gid: libc::gid_t,
    ) -> Result {
        let parent = chase(
            path,
            root,
            ChaseFlags::PARENT | ChaseFlags::PREFIX_ROOT | ChaseFlags::EXTRACT_FILENAME,
        )?;
        let dname = parent.path.clone();
        let parent_fd = parent.into_fd()?;
        match open_mkdir_at(
            parent_fd.as_fd(),
            &dname,
            OFlag::O_EXCL | OFlag::O_CLOEXEC,
            mode,
        ) {
            Err(Errno::EEXIST) => Ok(()),
            Err(e) => Err(e),
            Ok(dir_fd) => {
                self.userns_chown_at(dir_fd.as_fd(), "", uid, gid, AtFlags::AT_SYMLINK_NOFOLLOW)
            }
        }
    }

    pub fn make_run_host(&self, root: &str) -> Result {
        self.userns_mkdir(Some(root), "/run/host", 0o755, 0, 0)
            .map_err(|e| log_error_errno!(e, "Failed to create /run/host/"))
    }
}

fn timezone_from_path(path: &str) -> Option<&str> {
    path_startswith_set(
        path,
        &[
            const_concat!("..", ZONEINFO_DIR, "/"),
            const_concat!(ZONEINFO_DIR, "/"),
        ],
    )
}

fn etc_writable(args: &Args) -> bool {
    !args.read_only
        || matches!(
            args.volatile_mode,
            VolatileMode::Yes | VolatileMode::Overlay
        )
}

/// /etc in the container, or `None` with a warning.
fn chase_etc(dest: &str) -> Option<String> {
    match chase("/etc", Some(dest), ChaseFlags::PREFIX_ROOT) {
        Ok(c) => Some(c.path),
        Err(e) => {
            log_warning_errno!(e, "Failed to resolve /etc path in container, ignoring");
            None
        }
    }
}

fn unlink_or_warn(path: &str) {
    if let Err(e) = unlink(path) {
        let level = if e == Errno::ENOENT {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_full_errno!(level, e, "Failed to remove '{path}', ignoring");
    }
}

/// Read-only images are not worth a warning.
fn write_level(e: Errno) -> i32 {
    if errno_is_fs_write_refused(e) {
        LOG_DEBUG
    } else {
        LOG_WARNING
    }
}

/// Mounts `what` read-only on `where_` in the container. `None` if that is not possible, `Some` is
/// the final result.
fn bind_etc_file(
    dest: &str,
    what: &str,
    where_: &str,
    name: &str,
    flags: ChaseFlags,
) -> Option<Result> {
    let resolved = match chase(where_, Some(dest), ChaseFlags::NONEXISTENT | flags) {
        Ok(c) => {
            if !c.exists {
                let _ = touch(&c.path);
            }
            c.path
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to resolve {name} path in container, ignoring");
            return Some(Ok(()));
        }
    };
    mount_nofollow_verbose(
        LOG_WARNING,
        Some(what),
        &resolved,
        None,
        MsFlags::MS_BIND,
        None,
    )
    .ok()?;
    Some(mount_nofollow_verbose(
        LOG_ERR, None, &resolved, None, REMOUNT_RO, None,
    ))
}

pub fn setup_timezone(args: &Args, dest: &str) -> Result {
    use TimezoneMode as T;

    let mut p = None;
    let mut m = args.timezone;
    if matches!(m, T::Auto | T::Symlink) {
        let by_etc = |writable, read_only| {
            if etc_writable(args) {
                writable
            } else {
                read_only
            }
        };
        match readlink_malloc("/etc/localtime") {
            Err(Errno::ENOENT) if m == T::Auto => m = by_etc(T::Delete, T::Off),
            // A regular file.
            Err(Errno::EINVAL) if m == T::Auto => m = by_etc(T::Copy, T::Bind),
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to read host's /etc/localtime symlink, not updating container timezone"
                );
                return Ok(());
            }
            Ok(target) => {
                if m == T::Auto {
                    m = by_etc(T::Symlink, T::Bind);
                }
                p = Some(target);
            }
        }
    }
    if m == T::Off {
        return Ok(());
    }

    let Some(etc) = chase_etc(dest) else {
        return Ok(());
    };
    let where_ = format!("{etc}/localtime");

    if m == T::Delete {
        unlink_or_warn(&where_);
        return Ok(());
    }

    // What does not work is followed by the next best.
    let mut done = false;
    if m == T::Symlink {
        let Some(z) = p.as_deref().and_then(timezone_from_path) else {
            log_warning!(
                "/etc/localtime does not point into /usr/share/zoneinfo/, not updating container timezone."
            );
            return Ok(());
        };
        if readlink_malloc(&where_).is_ok_and(|q| timezone_from_path(&q) == Some(z)) {
            return Ok(());
        }

        let check = format!("{dest}/usr/share/zoneinfo/{z}");
        if let Err(e) = chase(&check, Some(dest), ChaseFlags::empty()) {
            log_debug_errno!(
                e,
                "Timezone {z} does not exist (or is not accessible) in container, not creating symlink"
            );
        } else {
            match unlink(where_.as_str()) {
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(e) => {
                    log_full_errno!(
                        write_level(e),
                        e,
                        "Failed to remove existing timezone info {where_} in container, ignoring"
                    );
                    return Ok(());
                }
            }
            let what = format!("../usr/share/zoneinfo/{z}");
            if let Err(e) = nix::unistd::symlinkat(what.as_str(), AT_FDCWD, where_.as_str()) {
                log_full_errno!(
                    write_level(e),
                    e,
                    "Failed to correct timezone of container, ignoring"
                );
                return Ok(());
            }
            done = true;
        }
    }
    if !done
        && m != T::Copy
        && let Some(r) = bind_etc_file(
            dest,
            "/etc/localtime",
            &where_,
            "/etc/localtime",
            ChaseFlags::empty(),
        )
    {
        return r;
    }
    if !done && let Err(e) = copy_file_atomic("/etc/localtime", &where_, 0o644, CopyFlags::REPLACE)
    {
        log_full_errno!(
            write_level(e),
            e,
            "Failed to copy /etc/localtime to {where_}, ignoring"
        );
        return Ok(());
    }

    if let Err(e) = args.userns_lchown(&where_, 0, 0) {
        log_warning_errno!(e, "Failed to chown /etc/localtime, ignoring");
    }
    Ok(())
}

fn have_resolv_conf(path: &str) -> bool {
    match access(path, AccessFlags::F_OK) {
        Ok(()) => true,
        Err(Errno::ENOENT) => false,
        Err(e) => {
            log_debug_errno!(e, "Failed to determine whether '{path}' is available");
            false
        }
    }
}

fn resolved_listening() -> bool {
    let bus = match Bus::open_system() {
        Ok(bus) => bus,
        Err(e) => {
            log_debug_errno!(e, "Failed to open system bus");
            return false;
        }
    };
    match bus_name_has_owner(&bus, "org.freedesktop.resolve1") {
        Ok(true) => {}
        Ok(false) => return false,
        Err(e) => {
            log_debug!(
                "Failed to check whether the 'org.freedesktop.resolve1' bus name is taken: {e}"
            );
            return false;
        }
    }
    match bus_get_property_value::<String>(&bus, &BUS_RESOLVE_MGR, "DNSStubListener") {
        Ok(mode) => matches!(mode.as_str(), "udp" | "yes"),
        Err(e) => {
            log_debug_errno_field!(e, "Failed to query DNSStubListener property: {e}");
            false
        }
    }
}

pub fn setup_resolv_conf(args: &Args, dest: &str) -> Result {
    use ResolvConfMode as R;

    let mut m = args.resolv_conf;
    if m == R::Auto {
        let by_etc = |writable, read_only| {
            if etc_writable(args) {
                writable
            } else {
                read_only
            }
        };
        m = if args.private_network {
            R::Off
        } else if have_resolv_conf(PRIVATE_STUB_RESOLV_CONF) && resolved_listening() {
            by_etc(R::CopyStub, R::BindStub)
        } else if have_resolv_conf("/etc/resolv.conf") {
            by_etc(R::CopyHost, R::BindHost)
        } else {
            by_etc(R::Delete, R::Off)
        };
    }
    if m == R::Off {
        return Ok(());
    }

    let Some(etc) = chase_etc(dest) else {
        return Ok(());
    };
    let where_ = format!("{etc}/resolv.conf");

    if m == R::Delete {
        unlink_or_warn(&where_);
        return Ok(());
    }

    let what = match m {
        R::BindStatic | R::ReplaceStatic | R::CopyStatic => PRIVATE_STATIC_RESOLV_CONF,
        R::BindUplink | R::ReplaceUplink | R::CopyUplink => PRIVATE_UPLINK_RESOLV_CONF,
        R::BindStub | R::ReplaceStub | R::CopyStub => PRIVATE_STUB_RESOLV_CONF,
        _ => "/etc/resolv.conf",
    };

    // The file is copied if mounting it does not work.
    if matches!(m, R::BindHost | R::BindStatic | R::BindUplink | R::BindStub)
        && let Some(r) = bind_etc_file(
            dest,
            what,
            &where_,
            "/etc/resolv.conf",
            ChaseFlags::NOFOLLOW,
        )
    {
        return r;
    }

    let r = if matches!(
        m,
        R::ReplaceHost | R::ReplaceStatic | R::ReplaceUplink | R::ReplaceStub
    ) {
        copy_file_atomic(what, &where_, 0o644, CopyFlags::REPLACE)
    } else {
        copy_file(
            what,
            &where_,
            OFlag::O_TRUNC | OFlag::O_NOFOLLOW,
            0o644,
            CopyFlags::empty(),
        )
        .map(drop)
    };
    if let Err(e) = r {
        // A symlink is probably there for resolved or something like it in the container.
        let level = if e == Errno::ELOOP {
            LOG_DEBUG
        } else {
            write_level(e)
        };
        log_full_errno!(
            level,
            e,
            "Failed to copy /etc/resolv.conf to {where_}, ignoring"
        );
        return Ok(());
    }

    if let Err(e) = args.userns_lchown(&where_, 0, 0) {
        log_warning_errno!(e, "Failed to chown /etc/resolv.conf, ignoring");
    }
    Ok(())
}

/// Creates the file with a boot ID for every start of the container. The outer child does that, since
/// /run/host/ is read-only for the inner one. It stays there on purpose: unlinked files cannot be
/// mounted in other mount namespaces, and mount_private_apivfs() has to do that for a fresh /proc.
pub fn setup_boot_id_file(args: &Args, directory: &str) -> Result {
    let p = path_join(&[directory, "/run/host/proc-sys-kernel-random-boot-id"]);
    id128_write(&p, Id128Flags::FORMAT_UUID, sd_id128_randomize())
        .map_err(|e| log_error_errno!(e, "Failed to write boot id"))?;
    args.userns_lchown(&p, 0, 0)
}

pub fn setup_boot_id() -> Result {
    let target = "/proc/sys/kernel/random/boot_id";
    let source = "/run/host/proc-sys-kernel-random-boot-id";
    mount_nofollow_verbose(LOG_ERR, Some(source), target, None, MsFlags::MS_BIND, None)?;
    mount_nofollow_verbose(
        LOG_ERR,
        None,
        target,
        None,
        REMOUNT_RO | MsFlags::MS_NOEXEC,
        None,
    )
}

fn bind_mount_devnode(from: &str, to: &str) -> Result {
    touch(to).map_err(|e| log_debug_errno!(e, "Failed to touch {to}"))?;
    mount_nofollow_verbose(LOG_DEBUG, Some(from), to, None, MsFlags::MS_BIND, None).map_err(|e| {
        let _ = unlink(to);
        log_error_errno!(e, "Failed to bind mount {from} to {to}")
    })
}

fn copy_devnode_one(args: &Args, dest: &str, node: &str, check: bool) -> Result {
    let _umask = UmaskGuard::new(0);
    let from = path_join(&["/dev/", node]);

    // Services that run nspawn may have a DevicePolicy= without a DeviceAllow= for the device.
    if check
        && let Err(e) = open(
            from.as_str(),
            OFlag::O_CLOEXEC | OFlag::O_RDWR,
            Mode::empty(),
        )
    {
        log_debug_errno!(
            e,
            "Failed to open {from}, skipping creation of the device node in the container, ignoring"
        );
        return Ok(());
    }

    let to = path_join(&[dest, &from]);
    let st = match stat(from.as_str()) {
        Ok(st) => st,
        Err(Errno::ENOENT) => {
            log_debug_errno_field!(
                Errno::ENOENT,
                "Device node {from} does not exist, ignoring."
            );
            return Ok(());
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to stat {from}")),
    };
    stat_verify_device_node(&st).inspect_err(|r| {
        log_error_errno_field!(r, "'{from}' is not a device node.");
    })?;

    // There is at most one directory below /dev/, as in /dev/net/tun.
    let parent = path_extract_directory(&from)
        .map_err(|e| log_error_errno!(e, "Failed to extract directory from {from}"))?;
    args.userns_mkdir(Some(dest), &parent, 0o755, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to create directory {parent}"))?;

    let kind = SFlag::from_bits_truncate(st.st_mode & libc::S_IFMT);
    match mknod(
        to.as_str(),
        kind,
        Mode::from_bits_truncate(st.st_mode),
        st.st_rdev,
    ) {
        Ok(()) => args
            .userns_lchown(&to, 0, 0)
            .map_err(|e| log_error_errno!(e, "chown() of device node {to} failed"))?,
        Err(e) => {
            if e == Errno::EEXIST {
                log_notice!(
                    "{dest}/dev/ is pre-mounted and pre-populated. If a pre-mounted /dev/ is provided it needs to \
                     be an unpopulated file system."
                );
            }

            // The owner of a mounted device cannot be shifted.
            let unshifted = args.userns_mode == UserNamespaceMode::No
                || (args.userns_mode == UserNamespaceMode::Fixed && args.uid_shift == 0);
            if !unshifted {
                if args.userns_mode != UserNamespaceMode::Managed || !errno_is_privilege(e) {
                    return Err(log_error_errno!(e, "Failed to mknod({to})"));
                }
                log_debug_errno!(
                    e,
                    "Failed to create device node '{to}' and running in managed mode, resorting to bind mount"
                );
            }

            // Some systems restrict mknod() but allow bind mounts.
            bind_mount_devnode(&from, &to).map_err(|_of_mount| {
                log_error_errno!(e, "Both mknod() and bind mount {to} failed")
            })?;
        }
    }

    let dn = path_join(&[
        "/dev",
        if kind == SFlag::S_IFCHR {
            "char"
        } else {
            "block"
        },
    ]);
    args.userns_mkdir(Some(dest), &dn, 0o755, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to create '{dn}'"))?;
    let prefixed = path_join(&[
        dest,
        &dn,
        &format!("{}:{}", major(st.st_rdev), minor(st.st_rdev)),
    ]);
    let t = path_join(&["..", node]);
    if let Err(e) = nix::unistd::symlinkat(t.as_str(), AT_FDCWD, prefixed.as_str()) {
        log_debug_errno!(e, "Failed to symlink '{t}' to '{prefixed}', ignoring");
    }
    Ok(())
}

pub fn copy_devnodes(args: &Args, dest: &str) -> Result {
    for node in ["null", "zero", "full", "random", "urandom", "tty"] {
        copy_devnode_one(args, dest, node, false)?;
    }
    for node in ["fuse", "net/tun"] {
        copy_devnode_one(args, dest, node, true)?;
    }
    Ok(())
}

pub fn make_extra_nodes(args: &Args, dest: &str) -> Result {
    let _umask = UmaskGuard::new(0);
    for node in &args.extra_nodes {
        let flags = ChaseFlags::PREFIX_ROOT | ChaseFlags::NONEXISTENT | ChaseFlags::NOFOLLOW;
        let path = chase(&node.path, Some(dest), flags)
            .map_err(|e| log_error_errno!(e, "Failed to resolve device node path '{}'", node.path))?
            .path;

        let kind = SFlag::from_bits_truncate(node.mode & libc::S_IFMT);
        let dev = if matches!(kind, SFlag::S_IFCHR | SFlag::S_IFBLK) {
            makedev(node.major.into(), node.minor.into())
        } else {
            0
        };
        mknod(
            path.as_str(),
            kind,
            Mode::from_bits_truncate(node.mode),
            dev,
        )
        .map_err(|e| log_error_errno!(e, "Failed to create device node '{path}'"))?;
        chmod_and_chown(&path, node.mode, node.uid, node.gid).map_err(|e| {
            log_error_errno!(e, "Failed to adjust device node ownership of '{path}'")
        })?;
    }
    Ok(())
}

pub fn setup_pts(args: &Args, dest: &str, chown_uid: libc::uid_t) -> Result {
    let mut options = format!(
        "newinstance,ptmxmode=0666,mode={TTY_MODE:04o},gid={}",
        chown_uid.wrapping_add(TTY_GID)
    );
    if let Some(context) = args
        .selinux_apifs_context
        .as_deref()
        .filter(|_| HAVE_SELINUX)
    {
        options.push_str(&format!(",context=\"{context}\""));
    }

    let p = path_join(&[dest, "/dev/pts"]);
    mkdir(p.as_str(), Mode::from_bits_retain(0o755))
        .map_err(|e| log_error_errno!(e, "Failed to create /dev/pts"))?;
    let flags = MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC;
    mount_nofollow_verbose(
        LOG_ERR,
        Some("devpts"),
        &p,
        Some("devpts"),
        flags,
        Some(&options),
    )?;
    args.userns_lchown(&p, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to chown /dev/pts"))?;

    let p = path_join(&[dest, "/dev/ptmx"]);
    nix::unistd::symlinkat("pts/ptmx", AT_FDCWD, p.as_str())
        .map_err(|e| log_error_errno!(e, "Failed to create /dev/ptmx symlink"))?;
    args.userns_lchown(&p, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to chown /dev/ptmx"))?;

    let p = path_join(&[dest, "/dev/pts/ptmx"]);
    args.userns_lchown(&p, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to chown /dev/pts/ptmx"))
}

/// Messages still go to the original standard error.
pub fn setup_stdio_as_dev_console() -> Result {
    // It does not become our controlling terminal yet.
    let terminal = open_terminal("/dev/console", OFlag::O_RDWR | OFlag::O_NOCTTY)
        .map_err(|e| log_error_errno!(e, "Failed to open console"))?;
    log_dup_console().map_err(|e| log_error_errno!(e, "Failed to duplicate stderr"))?;
    let terminal = terminal.into_raw_fd();
    // SAFETY: it is ours.
    unsafe { rearrange_stdio(terminal, terminal, terminal) }
        .map_err(|e| log_error_errno!(e, "Failed to move console to stdin/stdout/stderr"))
}

pub fn setup_dev_console(console: &str) -> Result {
    let p = path_make_relative("/dev", console)
        .map_err(|e| log_error_errno!(e, "Failed to create relative path"))?;
    nix::unistd::symlinkat(p.as_str(), AT_FDCWD, "/dev/console")
        .map_err(|e| log_error_errno!(e, "Failed to create /dev/console symlink"))
}

/// A new session keyring, so that the one nspawn was called with does not leak into the container.
/// By default the container cannot get at it anyway, but system calls can be allowed.
pub fn setup_keyring() -> Result {
    const KEYCTL_JOIN_SESSION_KEYRING: libc::c_long = 1;
    // SAFETY: a null pointer stands for no name.
    match Errno::result(unsafe {
        libc::syscall(libc::SYS_keyctl, KEYCTL_JOIN_SESSION_KEYRING, 0, 0, 0, 0)
    }) {
        Ok(_) => Ok(()),
        Err(Errno::ENOSYS) => {
            log_debug_errno_field!(Errno::ENOSYS, "Kernel keyring not supported, ignoring.");
            Ok(())
        }
        Err(e) if errno_is_privilege(e) => {
            log_debug_errno_field!(e, "Kernel keyring access prohibited, ignoring.");
            Ok(())
        }
        Err(e) => Err(log_error_errno!(e, "Setting up kernel keyring failed")),
    }
}

pub fn setup_credentials(args: &Args, root: &str) -> Result {
    use nix::sys::stat::{FchmodatFlags, fchmod, fchmodat};

    if args.credentials.credentials.is_empty() {
        return Ok(());
    }

    // Who a single process runs as is only known to the inner child, when this is read-only already.
    // So that it can use its credentials they are readable for everybody, which is only itself and its
    // children, provided that it cannot gain privileges.
    let world_readable = args.no_new_privileges
        && args.start_mode == StartMode::Pid1
        && args
            .user
            .as_deref()
            .is_some_and(|u| !matches!(u, "" | "root" | "0"));
    let mode = |world, private| if world_readable { world } else { private };

    args.make_run_host(root)?;
    args.userns_mkdir(
        Some(root),
        "/run/host/credentials",
        mode(0o777, 0o700),
        0,
        0,
    )
    .map_err(|e| log_error_errno!(e, "Failed to create /run/host/credentials"))?;

    let q = path_join(&[root, "/run/host/credentials"]);
    let flags = MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV;
    mount_nofollow_verbose(LOG_ERR, None, &q, Some("ramfs"), flags, Some("mode=0700"))?;

    for cred in &args.credentials.credentials {
        let j = path_join(&[&q, &cred.id]);
        let oflags =
            OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        let fd = open(
            j.as_str(),
            oflags,
            Mode::from_bits_retain(mode(0o666, 0o600)),
        )
        .map_err(|e| log_error_errno!(e, "Failed to create credential file {j}"))?;
        loop_write(fd.as_fd(), &cred.data[..])
            .map_err(|e| log_error_errno!(e, "Failed to write credential to file {j}"))?;
        fchmod(&fd, Mode::from_bits_retain(mode(0o444, 0o400)))
            .map_err(|e| log_error_errno!(e, "Failed to adjust access mode of {j}"))?;
        args.userns_chown_at(fd.as_fd(), "", 0, 0, AtFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to adjust ownership of {j}"))?;
    }

    let m = Mode::from_bits_retain(mode(0o555, 0o500));
    fchmodat(AT_FDCWD, q.as_str(), m, FchmodatFlags::FollowSymlink)
        .map_err(|e| log_error_errno!(e, "Failed to adjust access mode of {q}"))?;
    args.userns_lchown(&q, 0, 0)?;

    // First the mount, then the file system itself.
    let flags = flags | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY;
    mount_nofollow_verbose(LOG_ERR, None, &q, None, flags | MsFlags::MS_BIND, None)?;
    mount_nofollow_verbose(LOG_ERR, None, &q, None, flags, Some("mode=0500"))
}

pub fn setup_kmsg_fifo(args: &Args, directory: &str) -> Result {
    let p = path_join(&[directory, "/run/host/proc-kmsg"]);
    let _umask = UmaskGuard::new(0);
    mkfifo(p.as_str(), Mode::from_bits_retain(0o600))
        .map_err(|e| log_error_errno!(e, "mkfifo() for /run/host/proc-kmsg failed"))?;
    args.userns_lchown(&p, 0, 0)
}

/// Mounts the FIFO on /proc/kmsg, where reading behaves much the same. Writing to it would block, so
/// there is no /dev/kmsg in the container.
pub fn setup_kmsg(fd_inner_socket: BorrowedFd) -> Result {
    let fifo = "/run/host/proc-kmsg";
    mount_nofollow_verbose(
        LOG_ERR,
        Some(fifo),
        "/proc/kmsg",
        None,
        MsFlags::MS_BIND,
        None,
    )?;
    let fd = open(
        fifo,
        OFlag::O_RDWR | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to open fifo"))?;
    // It stays open in the socket as long as the container runs.
    send_one_fd(fd_inner_socket, fd.as_fd(), 0)
        .map_err(|e| log_error_errno!(e, "Failed to send FIFO fd"))
}

pub fn setup_hostname(args: &Args) -> Result {
    if args.clone_ns_flags & libc::CLONE_NEWUTS == 0 {
        return Ok(());
    }
    let hostname = args
        .hostname
        .as_deref()
        .or(args.machine.as_deref())
        .unwrap_or_default();
    sethostname_idempotent(hostname).map_err(|e| log_error_errno!(e, "Failed to set hostname"))?;
    Ok(())
}

pub fn setup_journal(
    args: &Args,
    directory: &str,
    uid_shift: libc::uid_t,
    uid_range: libc::uid_t,
) -> Result {
    if args.ephemeral || args.link_journal == LinkJournal::No {
        return Ok(());
    }
    let try_ = args.link_journal_try || args.link_journal == LinkJournal::Auto;

    let this_id =
        sd_id128_get_machine().map_err(|e| log_error_errno!(e, "Failed to retrieve machine ID"))?;
    if args.uuid == this_id {
        log_full!(
            if try_ { LOG_WARNING } else { LOG_ERR },
            "Host and machine ids are equal ({}): refusing to link journals",
            args.uuid
        );
        return if try_ { Ok(()) } else { Err(Errno::EEXIST) };
    }

    for dirname in ["/var", "/var/log", "/var/log/journal"] {
        if let Err(e) = args.userns_mkdir(Some(directory), dirname, 0o755, 0, 0) {
            if e == Errno::EROFS && try_ {
                log_debug_errno!(e, "Failed to create {dirname}, ignoring");
                return Ok(());
            }
            return Err(log_error_errno!(e, "Failed to create {dirname}"));
        }
    }

    let p = path_join(&["/var/log/journal/", &args.uuid.to_string()]);
    let q = path_join(&[directory, &p]);
    for path in [&p, &q] {
        if path_is_mount_point(path) == Ok(true) {
            if try_ {
                return Ok(());
            }
            return Err(log_error_synthetic!(
                Errno::EEXIST,
                "{path}: already a mount point, refusing to use for journal"
            ));
        }
    }

    let mkdir_in_container = || args.userns_mkdir(Some(directory), &p, 0o755, 0, 0);
    let mkdir_or_warn = || {
        if let Err(e) = mkdir_in_container() {
            log_warning_errno!(e, "Failed to create directory {q}");
        }
    };

    match readlink_and_make_absolute(&p) {
        Ok(d) => {
            if matches!(args.link_journal, LinkJournal::Guest | LinkJournal::Auto)
                && path_equal(&d, &q)
            {
                mkdir_or_warn();
                return Ok(());
            }
            unlink(p.as_str()).map_err(|e| log_error_errno!(e, "Failed to remove symlink {p}"))?;
        }
        Err(Errno::EINVAL) => {
            if args.link_journal == LinkJournal::Guest
                && let Err(e) = std::fs::remove_dir(&p)
            {
                if e.raw_os_error() == Some(libc::ENOTDIR) {
                    log_error!("{p} already exists and is neither a symlink nor a directory");
                    return Err(Errno::EINVAL);
                }
                return Err(log_error_errno!(e, "Failed to remove {p}"));
            }
        }
        Err(Errno::ENOENT) => {}
        Err(e) => return Err(log_error_errno!(e, "readlink({p}) failed")),
    }

    match args.link_journal {
        LinkJournal::Guest => {
            if let Err(e) = nix::unistd::symlinkat(q.as_str(), AT_FDCWD, p.as_str()) {
                if try_ {
                    log_debug_errno!(e, "Failed to symlink {q} to {p}, skipping journal setup");
                    return Ok(());
                }
                return Err(log_error_errno!(e, "Failed to symlink {q} to {p}"));
            }
            mkdir_or_warn();
            return Ok(());
        }
        // Without parents: if the host has no persistent journal it does not get one from us.
        LinkJournal::Host => match mkdir(p.as_str(), Mode::from_bits_retain(0o755)) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(e) if try_ => {
                log_debug_errno!(e, "Failed to create {p}, skipping journal setup");
                return Ok(());
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to create {p}")),
        },
        _ => {
            if access(p.as_str(), AccessFlags::F_OK).is_err() {
                return Ok(());
            }
        }
    }

    if dir_is_empty(&q, false) == Ok(false) {
        log_warning!("{q} is not empty, proceeding anyway.");
    }
    mkdir_in_container().map_err(|e| log_error_errno!(e, "Failed to create {q}"))?;

    let mount = CustomMount {
        options: uid_is_valid(uid_shift).then(|| "rootidmap".to_string()),
        source: Some(p.clone()),
        ..CustomMount::new(CustomMountType::Bind, p.clone())
    };
    mount_custom(
        directory,
        &[mount],
        uid_shift,
        uid_range,
        None,
        MountSettingsMask::NON_ROOT_ONLY,
    )
}

pub fn drop_capabilities(args: &Args, uid: libc::uid_t) -> Result {
    let of_root = |root: u64, other: u64| if uid == 0 { root } else { other };
    let q = if args.full_capabilities.is_set() {
        // From OCI, but what is missing is filled in.
        let mut q = args.full_capabilities;
        let fill = |set: &mut u64, value: u64| {
            if *set == CAP_MASK_UNSET {
                *set = value;
            }
        };
        fill(&mut q.bounding, of_root(args.caps_retain, 0));
        let bounding = q.bounding;
        fill(&mut q.effective, of_root(bounding, 0));
        fill(&mut q.inheritable, of_root(bounding, args.caps_ambient));
        fill(&mut q.permitted, of_root(bounding, args.caps_ambient));
        fill(&mut q.ambient, args.caps_ambient);

        if capability_quintet_mangle(&mut q) {
            return Err(log_error_synthetic!(
                Errno::EPERM,
                "Cannot set capabilities that are not in the current bounding set."
            ));
        }
        q
    } else {
        let mut q = CapabilityQuintet {
            bounding: args.caps_retain,
            effective: of_root(args.caps_retain, 0),
            inheritable: of_root(args.caps_retain, args.caps_ambient),
            permitted: of_root(args.caps_retain, args.caps_ambient),
            ambient: args.caps_ambient,
        };
        // Not an error, as it was before systemd 242.
        if capability_quintet_mangle(&mut q) {
            log_full!(
                if args.quiet { LOG_DEBUG } else { LOG_WARNING },
                "Some capabilities will not be set because they are not in the current bounding set."
            );
        }
        q
    };
    capability_quintet_enforce(&q)
}

pub fn reset_audit_loginuid(args: &Args) -> Result {
    // In managed mode we are in the user namespace already and cannot do that.
    if args.clone_ns_flags & libc::CLONE_NEWPID == 0
        || args.userns_mode == UserNamespaceMode::Managed
    {
        return Ok(());
    }
    match read_virtual_file("/proc/self/loginuid", None) {
        Err(Errno::ENOENT) => return Ok(()),
        Err(e) => return Err(log_error_errno!(e, "Failed to read /proc/self/loginuid")),
        Ok((p, _)) if p == b"4294967295" => return Ok(()),
        Ok(_) => {}
    }
    write_string_file(
        "/proc/self/loginuid",
        "4294967295",
        WriteStringFileFlags::DISABLE_BUFFER,
    )
    .map_err(|e| log_error_errno!(e, "Failed to reset audit login UID"))
}

/// The directory through which mounts get into the running container.
pub fn mount_tunnel_dig(args: &Args, root: &str) -> Result {
    if args.userns_mode == UserNamespaceMode::Managed {
        log_debug!("Not digging mount tunnel, because running in managed user namespace mode.");
        return Ok(());
    }

    let _ = mkdir_p("/run/systemd/nspawn/", 0o755);
    let _ = mkdir_p("/run/systemd/nspawn/propagate", 0o600);
    let p = path_join(&[
        "/run/systemd/nspawn/propagate/",
        args.machine.as_deref().unwrap_or_default(),
    ]);
    let _ = mkdir_p(&p, 0o600);

    args.make_run_host(root)?;
    args.userns_mkdir(Some(root), NSPAWN_MOUNT_TUNNEL, 0o600, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to create {NSPAWN_MOUNT_TUNNEL}"))?;

    let q = path_join(&[root, NSPAWN_MOUNT_TUNNEL]);
    mount_nofollow_verbose(LOG_ERR, Some(&p), &q, None, MsFlags::MS_BIND, None)?;
    let flags = MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY;
    mount_nofollow_verbose(LOG_ERR, None, &q, None, flags, None)
}

pub fn mount_tunnel_open(args: &Args) -> Result {
    if args.userns_mode == UserNamespaceMode::Managed {
        log_debug!("Not opening up mount tunnel, because running in managed user namespace mode.");
        return Ok(());
    }
    mount_follow_verbose(
        LOG_ERR,
        None,
        NSPAWN_MOUNT_TUNNEL,
        None,
        MsFlags::MS_SLAVE,
        None,
    )
}

/// If the image has a machine ID that is the one we use. If not, what `--uuid=` says or a random one is
/// passed to process 1 in $container_uuid, and we assume that it writes that to /etc/machine-id. So
/// both sides agree on it.
pub fn setup_machine_id(args: &mut Args, directory: &str) -> Result {
    match id128_get_machine(Some(directory)) {
        Ok(id) => args.uuid = id,
        Err(e) if errno_is_machine_id_unset(e) => {
            if args.uuid.is_null() {
                args.uuid = sd_id128_randomize();
            }
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to read machine ID from container image"
            ));
        }
    }
    Ok(())
}

/// Makes a Varlink socket of the host available to nested containers.
pub fn setup_varlink_socket(args: &Args, directory: &str, name: &str) -> Result {
    if args.delegate_container_ranges == 0 {
        return Ok(());
    }
    args.make_run_host(directory)?;

    let src = path_join(&["/run/systemd", name]);
    let dest = path_join(&[directory, "/run/host", name]);
    touch(&dest).map_err(|e| log_error_errno!(e, "Failed to create {dest}"))?;
    args.userns_lchown(&dest, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to chown {dest}"))?;
    mount_nofollow_verbose(
        LOG_ERR,
        Some(&src),
        &dest,
        None,
        MsFlags::MS_BIND | MsFlags::MS_RDONLY,
        None,
    )
}

pub fn recursive_chown(args: &Args, directory: &str) -> Result {
    if args.userns_mode == UserNamespaceMode::No
        || args.userns_ownership != Some(UserNamespaceOwnership::Chown)
    {
        return Ok(());
    }
    match path_patch_uid(directory, args.uid_shift, args.uid_range) {
        Ok(true) => log_debug!("Patched directory tree to match UID/GID range."),
        Ok(false) => log_debug!(
            "Root directory of image is already owned by the right UID/GID range, skipping recursive chown operation."
        ),
        Err(e) => {
            return Err(match e {
                Errno::EOPNOTSUPP => log_error_errno_field!(
                    e,
                    "Automatic UID/GID adjusting is only supported for UID/GID ranges starting at multiples of 2^16 \
                     with a range of 2^16."
                ),
                Errno::EBADE => {
                    log_error_errno_field!(
                        e,
                        "Upper 16 bits of root directory UID and GID do not match."
                    )
                }
                e => log_error_errno!(e, "Failed to adjust UID/GID shift of OS tree"),
            });
        }
    }
    Ok(())
}
