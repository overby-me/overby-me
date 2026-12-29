//! `src/nspawn/nspawn-mount.c`: what is mounted into the container.

use std::cmp::Ordering;
use std::os::fd::{AsFd, BorrowedFd};

use nix::mount::{MntFlags, MsFlags};
use nix::sched::{CloneFlags, setns};
use nix::sys::stat::{Mode, fstat, lstat, stat};
use nix::unistd::{Gid, Uid, chown, mkdir};
use sd_basic::chase::{ChaseFlags, chase, chase_and_stat_full};
use sd_basic::config::HAVE_SELINUX;
use sd_basic::escape::shell_escape;
use sd_basic::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use sd_basic::filesystems::SYSFS_MAGIC;
use sd_basic::fs_util::touch;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::missing_syscall::{
    MOVE_MOUNT_F_EMPTY_PATH, OPEN_TREE_CLOEXEC, OPEN_TREE_CLONE, move_mount, open_tree,
};
use sd_basic::mkdir::{
    MkdirFlags, mkdir_label, mkdir_p, mkdir_p_label, mkdir_p_safe, mkdir_parents_safe,
    mkdir_parents_safe_label,
};
use sd_basic::mount_util::{
    RemountIdmapping, bind_remount_recursive, mode_to_inaccessible_node, mount_follow_verbose,
    mount_nofollow_verbose, mount_verbose_full, open_tree_try_drop_idmap, remount_idmap,
    umount_verbose,
};
use sd_basic::mountpoint_util::{
    NESTED_TMPFS_LIMITS, TMPFS_LIMITS_PRIVATE_DEV, TMPFS_LIMITS_ROOTFS, TMPFS_LIMITS_RUN,
    TMPFS_LIMITS_SYS, TMPFS_LIMITS_VOLATILE_STATE, mount_option_supported, path_is_mount_point,
};
use sd_basic::namespace_util::{NamespaceType, namespace_open_by_type};
use sd_basic::path_util::{
    path_compare, path_equal, path_is_absolute, path_is_normalized, path_join,
    path_make_absolute_cwd, path_startswith,
};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::stat_util::path_is_fs_type;
use sd_basic::strv::strv_split_full;
use sd_basic::tmpfile_util::{mkdtemp_malloc, tempfn_random};
use sd_basic::user_util::{UID_INVALID, uid_is_valid};
use sd_basic::volatile_util::VolatileMode;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno, log_warning_errno,
};
use sd_shared::log_error_synthetic;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct MountSettingsMask: u32 {
        /// A mount error is fatal.
        const FATAL = 1 << 0;
        /// Consider UID/GID shifts in a user namespace.
        const USE_USERNS = 1 << 1;
        /// Done by the inner child, otherwise by the outer child.
        const IN_USERNS = 1 << 2;
        /// /proc/sys and /sys are read-only.
        const APPLY_APIVFS_RO = 1 << 3;
        /// /proc/sys/net is writable, only together with `APPLY_APIVFS_RO`.
        const APPLY_APIVFS_NETNS = 1 << 4;
        /// /tmp is a tmpfs.
        const APPLY_TMPFS_TMP = 1 << 5;
        const ROOT_ONLY = 1 << 6;
        const NON_ROOT_ONLY = 1 << 7;
        const MKDIR = 1 << 8;
        const TOUCH = 1 << 9;
        /// The source is in the root directory of the container.
        const PREFIX_ROOT = 1 << 10;
        const FOLLOW_SYMLINKS = 1 << 11;
        /// Only mounted by the outer child if we are privileged.
        const UNMANAGED = 1 << 12;
        /// Only with full privileges.
        const PRIVILEGED = 1 << 13;
        /// Add "usrquota" if the tmpfs of the kernel supports it.
        const USRQUOTA_GRACEFUL = 1 << 14;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CustomMountType {
    Bind,
    Tmpfs,
    Overlay,
    Inaccessible,
    Arbitrary,
}

#[derive(Clone, Debug)]
pub struct CustomMount {
    pub type_: CustomMountType,
    pub read_only: bool,
    /// For overlayfs this is the upper directory.
    pub source: Option<String>,
    pub destination: String,
    pub destination_uid: libc::uid_t,
    pub options: Option<String>,
    pub work_dir: Option<String>,
    pub lower: Vec<String>,
    pub rm_rf_tmpdir: Option<String>,
    /// Only for `Arbitrary`.
    pub type_argument: Option<String>,
    pub graceful: bool,
    pub in_userns: bool,
}

impl CustomMount {
    pub fn new(type_: CustomMountType, destination: String) -> Self {
        Self {
            type_,
            read_only: false,
            source: None,
            destination,
            destination_uid: UID_INVALID,
            options: None,
            work_dir: None,
            lower: Vec::new(),
            rm_rf_tmpdir: None,
            type_argument: None,
            graceful: false,
            in_userns: false,
        }
    }
}

/// Removes the temporary directories. Not a destructor, since the forked children have copies.
pub fn custom_mount_free_all(l: Vec<CustomMount>) {
    for m in l {
        for d in [m.work_dir, m.rm_rf_tmpdir].into_iter().flatten() {
            let _ = rm_rf(&d, RemoveFlags::ROOT | RemoveFlags::PHYSICAL);
        }
    }
}

fn custom_mount_compare(a: &CustomMount, b: &CustomMount) -> Ordering {
    path_compare(&a.destination, &b.destination).then(a.type_.cmp(&b.type_))
}

fn source_path_parse(p: &str) -> Result<String> {
    if p.is_empty() {
        return Err(Errno::EINVAL);
    }
    if let Some(relative) = p.strip_prefix('+') {
        if !path_is_absolute(relative) {
            return Err(Errno::EINVAL);
        }
        return Ok(p.to_string());
    }
    path_make_absolute_cwd(p)
}

fn source_path_parse_nullable(p: &str) -> Result<Option<String>> {
    if p.is_empty() {
        Ok(None)
    } else {
        source_path_parse(p).map(Some)
    }
}

fn resolve_source_path(dest: Option<&str>, source: &str) -> String {
    match source.strip_prefix('+') {
        Some(source) => path_join(&[dest.unwrap_or_default(), source]),
        None => source.to_string(),
    }
}

fn allocate_temporary_source(m: &mut CustomMount) -> Result {
    let tmpdir = mkdtemp_malloc(Some("/var/tmp/nspawn-temp-XXXXXX"))
        .map_err(|e| log_error_errno!(e, "Failed to acquire temporary directory"))?;
    let source = path_join(&[&tmpdir, "src"]);
    m.rm_rf_tmpdir = Some(tmpdir);
    mkdir(source.as_str(), Mode::from_bits_retain(0o755))
        .map_err(|e| log_error_errno!(e, "Failed to create {source}"))?;
    m.source = Some(source);
    Ok(())
}

/// Finds out about all temporary directories. This is called in the parent, so that it knows what to
/// remove on exit before it forks off the children.
pub fn custom_mount_prepare_all(dest: Option<&str>, l: &mut [CustomMount]) -> Result {
    l.sort_by(custom_mount_compare);

    for m in l {
        // /proc is mounted by the inner child, i.e. in the new PID namespace. All other mounts are
        // established by the outer child already, before there are new PID and user namespaces. So
        // mounts below /proc are up to the inner child as well.
        m.in_userns = path_startswith(&m.destination, "/proc").is_some();

        if m.type_ == CustomMountType::Bind {
            match &mut m.source {
                Some(source) => *source = resolve_source_path(dest, source),
                None => allocate_temporary_source(m)?,
            }
        }

        if m.type_ == CustomMountType::Overlay {
            for j in &mut m.lower {
                *j = resolve_source_path(dest, j);
            }

            match &mut m.source {
                Some(source) => *source = resolve_source_path(dest, source),
                None => allocate_temporary_source(m)?,
            }

            let work_dir = match &m.work_dir {
                Some(work_dir) => resolve_source_path(dest, work_dir),
                None => tempfn_random(m.source.as_deref().unwrap_or_default(), None)
                    .map_err(|e| log_error_errno!(e, "Failed to acquire working directory"))?,
            };
            let _ = mkdir_label(&work_dir, 0o700);
            m.work_dir = Some(work_dir);
        }
    }

    Ok(())
}

pub fn bind_mount_parse(l: &mut Vec<CustomMount>, s: &str, read_only: bool) -> Result {
    let mut p = Some(s);
    let [source, destination] =
        extract_many_words(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)?;
    let source = source.ok_or(Errno::EINVAL)?;
    let (destination, opts) = match destination {
        None => (
            source.strip_prefix('+').unwrap_or(&source).to_string(),
            None,
        ),
        Some(destination) => (destination, p.filter(|p| !p.is_empty()).map(str::to_string)),
    };

    let source = source_path_parse_nullable(&source)?;

    if !path_is_absolute(&destination) {
        return Err(Errno::EINVAL);
    }

    l.push(CustomMount {
        source,
        read_only,
        options: opts,
        ..CustomMount::new(CustomMountType::Bind, destination)
    });
    Ok(())
}

pub fn tmpfs_mount_parse(l: &mut Vec<CustomMount>, s: &str) -> Result {
    let mut p = Some(s);
    let path = extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
        .ok_or(Errno::EINVAL)?;
    let opts = p
        .filter(|p| !p.is_empty())
        .unwrap_or("mode=0755")
        .to_string();

    if !path_is_absolute(&path) {
        return Err(Errno::EINVAL);
    }

    l.push(CustomMount {
        options: Some(opts),
        ..CustomMount::new(CustomMountType::Tmpfs, path)
    });
    Ok(())
}

pub fn overlay_mount_parse(l: &mut Vec<CustomMount>, s: &str, read_only: bool) -> Result {
    let mut lower = strv_split_full(s, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)?;
    let k = lower.len();
    if k < 2 {
        return Err(Errno::EADDRNOTAVAIL);
    }

    let (upper, destination);
    if k == 2 {
        // The first one is the lower, the second one the upper directory and the mount point.
        lower[0] = source_path_parse(&lower[0])?;
        let u = source_path_parse(&lower[1])?;
        lower.truncate(1);
        destination = u.strip_prefix('+').unwrap_or(&u).to_string();
        upper = Some(u);
    } else {
        // The last one is the destination, the one before it the upper, and all others the lower
        // directories.
        destination = lower.pop().unwrap_or_default();
        let u = lower.pop().unwrap_or_default();
        for i in &mut lower {
            *i = source_path_parse(i)?;
        }

        // Without an upper directory a throw-away one in /var/tmp is created.
        upper = source_path_parse_nullable(&u)?;

        if !path_is_absolute(&destination) {
            return Err(Errno::EINVAL);
        }
    }

    l.push(CustomMount {
        source: upper,
        lower,
        read_only,
        ..CustomMount::new(CustomMountType::Overlay, destination)
    });
    Ok(())
}

pub fn inaccessible_mount_parse(l: &mut Vec<CustomMount>, s: &str) -> Result {
    if !path_is_absolute(s) {
        return Err(Errno::EINVAL);
    }
    l.push(CustomMount::new(
        CustomMountType::Inaccessible,
        s.to_string(),
    ));
    Ok(())
}

/// `None` if there are no options at all.
pub fn tmpfs_patch_options(
    options: Option<&str>,
    uid_shift: libc::uid_t,
    selinux_apifs_context: Option<&str>,
) -> Option<String> {
    let mut buf = options.map(str::to_string);
    let mut append = |option: String| {
        buf = Some(match buf.take() {
            Some(b) if !b.is_empty() => format!("{b},{option}"),
            _ => option,
        });
    };
    if uid_shift != UID_INVALID {
        append(format!("uid={uid_shift},gid={uid_shift}"));
    }
    if let Some(context) = selinux_apifs_context.filter(|_| HAVE_SELINUX) {
        append(format!("context=\"{context}\""));
    }
    buf
}

const PROC_DEFAULT_MOUNT_FLAGS: MsFlags = MsFlags::MS_NOSUID
    .union(MsFlags::MS_NOEXEC)
    .union(MsFlags::MS_NODEV);
const SYS_DEFAULT_MOUNT_FLAGS: MsFlags = MsFlags::MS_RDONLY.union(PROC_DEFAULT_MOUNT_FLAGS);

pub fn mount_sysfs(dest: &str, mount_settings: MountSettingsMask) -> Result {
    let top = path_join(&[dest, "/sys"]);

    let mounted = path_is_mount_point(&top)
        .map_err(|e| log_error_errno!(e, "Failed to determine if '{top}' is a mountpoint"))?;
    if !mounted {
        mount_nofollow_verbose(
            LOG_ERR,
            Some("tmpfs"),
            &top,
            Some("tmpfs"),
            PROC_DEFAULT_MOUNT_FLAGS,
            Some(&format!("mode=0555{TMPFS_LIMITS_SYS}")),
        )?;
    } else if path_is_fs_type(&top, SYSFS_MAGIC)
        .map_err(|e| log_error_errno!(e, "Failed to determine filesystem type of {top}"))?
    {
        // Without a network namespace the outer child has mounted a sysfs, and we do not have the
        // right to touch that, see https://github.com/systemd/systemd/issues/1555.
        return Ok(());
    }

    let full = path_join(&[&top, "/full"]);
    match mkdir(full.as_str(), Mode::from_bits_retain(0o755)) {
        Ok(()) | Err(Errno::EEXIST) => {}
        Err(e) => return Err(log_error_errno!(e, "Failed to create directory '{full}'")),
    }

    let mut flags = PROC_DEFAULT_MOUNT_FLAGS;
    if mount_settings.contains(MountSettingsMask::APPLY_APIVFS_RO) {
        flags |= MsFlags::MS_RDONLY;
    }

    mount_nofollow_verbose(LOG_ERR, Some("sysfs"), &full, Some("sysfs"), flags, None)?;

    for x in ["block", "bus", "class", "dev", "devices", "kernel"] {
        let from = path_join(&[&full, x]);
        let to = path_join(&[&top, x]);
        let _ = mkdir(to.as_str(), Mode::from_bits_retain(0o755));
        mount_nofollow_verbose(LOG_ERR, Some(&from), &to, None, MsFlags::MS_BIND, None)?;
        mount_nofollow_verbose(
            LOG_ERR,
            None,
            &to,
            None,
            MsFlags::MS_BIND | MsFlags::MS_REMOUNT | flags,
            None,
        )?;
    }

    umount_verbose(LOG_ERR, &full, MntFlags::UMOUNT_NOFOLLOW)?;
    std::fs::remove_dir(&full).map_err(|e| log_error_errno!(e, "Failed to remove {full}"))?;

    // Mount points have to be there before /sys/ becomes read-only.
    for p in ["/fs/cgroup", "/fs/bpf"] {
        let _ = mkdir_p(&path_join(&[&top, p]), 0o755);
    }

    mount_nofollow_verbose(
        LOG_ERR,
        None,
        &top,
        None,
        MsFlags::MS_BIND | MsFlags::MS_REMOUNT | flags,
        None,
    )
}

struct MountPoint {
    what: Option<&'static str>,
    where_: &'static str,
    type_: Option<&'static str>,
    options: Option<String>,
    flags: MsFlags,
    mount_settings: MountSettingsMask,
}

#[expect(
    clippy::too_many_lines,
    reason = "this is a table, mount_table[] of nspawn-mount.c"
)]
fn mount_table() -> Vec<MountPoint> {
    type M = MountSettingsMask;
    const BIND: MsFlags = MsFlags::MS_BIND;
    const BIND_RO: MsFlags = MsFlags::MS_BIND
        .union(SYS_DEFAULT_MOUNT_FLAGS)
        .union(MsFlags::MS_REMOUNT);
    const TMP: MsFlags = MsFlags::MS_NOSUID
        .union(MsFlags::MS_NODEV)
        .union(MsFlags::MS_STRICTATIME);

    let mut table = Vec::new();
    let mut add =
        |what, where_, type_, options: Option<&str>, limits: &str, flags, mount_settings| {
            let options = options.map(|o| format!("{o}{limits}"));
            table.push(MountPoint {
                what,
                where_,
                type_,
                options,
                flags,
                mount_settings,
            });
        };

    // The inner child, after entering the user namespace when we are privileged. We follow symlinks
    // for /proc/ since not following them requires /proc/ to be mounted already.
    let inner = M::FATAL | M::IN_USERNS;
    let ro = inner | M::APPLY_APIVFS_RO;
    add(
        Some("proc"),
        "/proc",
        Some("proc"),
        None,
        "",
        PROC_DEFAULT_MOUNT_FLAGS,
        inner | M::MKDIR | M::FOLLOW_SYMLINKS,
    );
    add(Some("/proc/sys"), "/proc/sys", None, None, "", BIND, ro);
    add(
        Some("/proc/sys/net"),
        "/proc/sys/net",
        None,
        None,
        "",
        BIND,
        ro | M::APPLY_APIVFS_NETNS,
    );
    add(None, "/proc/sys", None, None, "", BIND_RO, ro);

    // These potentially leak information about kernel internals or the environment of the host.
    let ro = M::IN_USERNS | M::APPLY_APIVFS_RO;
    for path in [
        "/proc/kallsyms",
        "/proc/kcore",
        "/proc/keys",
        "/proc/sysrq-trigger",
        "/proc/timer_list",
    ] {
        add(
            Some("/run/host/inaccessible/reg"),
            path,
            None,
            None,
            "",
            BIND,
            ro,
        );
        add(None, path, None, None, "", BIND_RO, ro);
    }
    // These show hardware information, and in some cases have tunables a container should not touch.
    for path in [
        "/proc/acpi",
        "/proc/apm",
        "/proc/asound",
        "/proc/bus",
        "/proc/fs",
        "/proc/irq",
        "/proc/scsi",
    ] {
        add(Some(path), path, None, None, "", BIND, ro);
        add(None, path, None, None, "", BIND_RO, ro);
    }

    add(
        Some("mqueue"),
        "/dev/mqueue",
        Some("mqueue"),
        None,
        "",
        PROC_DEFAULT_MOUNT_FLAGS,
        M::IN_USERNS | M::MKDIR,
    );

    // The outer child, before entering the user namespace when we are privileged. Of the three
    // entries for /sys only the first one that applies is mounted.
    let outer = M::FATAL | M::MKDIR;
    let tmpfs = Some("tmpfs");
    add(
        tmpfs,
        "/tmp",
        tmpfs,
        Some("mode=01777"),
        NESTED_TMPFS_LIMITS,
        TMP,
        outer | M::APPLY_TMPFS_TMP | M::USRQUOTA_GRACEFUL,
    );
    add(
        tmpfs,
        "/sys",
        tmpfs,
        Some("mode=0555"),
        TMPFS_LIMITS_SYS,
        PROC_DEFAULT_MOUNT_FLAGS,
        outer | M::APPLY_APIVFS_NETNS | M::UNMANAGED,
    );
    let sysfs = Some("sysfs");
    add(
        sysfs,
        "/sys",
        sysfs,
        None,
        "",
        SYS_DEFAULT_MOUNT_FLAGS,
        outer | M::APPLY_APIVFS_RO | M::UNMANAGED,
    );
    add(
        sysfs,
        "/sys",
        sysfs,
        None,
        "",
        PROC_DEFAULT_MOUNT_FLAGS,
        outer | M::UNMANAGED,
    );
    add(
        tmpfs,
        "/dev",
        tmpfs,
        Some("mode=0755"),
        TMPFS_LIMITS_PRIVATE_DEV,
        MsFlags::MS_NOSUID | MsFlags::MS_STRICTATIME,
        outer,
    );
    add(
        tmpfs,
        "/dev/shm",
        tmpfs,
        Some("mode=01777"),
        NESTED_TMPFS_LIMITS,
        TMP,
        outer | M::USRQUOTA_GRACEFUL,
    );
    add(
        tmpfs,
        "/run",
        tmpfs,
        Some("mode=0755"),
        TMPFS_LIMITS_RUN,
        TMP,
        outer,
    );
    // A mount of its own, so that it can be made read-only when we are done.
    add(
        Some("/run/host"),
        "/run/host",
        None,
        None,
        "",
        BIND,
        outer | M::PREFIX_ROOT,
    );
    // The one in /usr/lib is the fallback if that in /etc does not exist.
    add(
        Some("/etc/os-release"),
        "/run/host/os-release",
        None,
        None,
        "",
        BIND,
        M::TOUCH,
    );
    add(
        Some("/usr/lib/os-release"),
        "/run/host/os-release",
        None,
        None,
        "",
        BIND,
        M::FATAL,
    );
    add(
        None,
        "/run/host/os-release",
        None,
        None,
        "",
        BIND_RO,
        M::FATAL,
    );
    // Propagation is only wanted for the directory that is a tunnel for mounts.
    add(
        None,
        "/run/host/os-release",
        None,
        None,
        "",
        MsFlags::MS_PRIVATE,
        M::FATAL,
    );
    add(
        None,
        "/run/host",
        None,
        None,
        "",
        BIND_RO,
        M::FATAL | M::IN_USERNS,
    );

    if HAVE_SELINUX {
        // Only the first one makes the mount point, in case /sys/ is just the skeleton on a tmpfs.
        const SELINUXFS: &str = "/sys/fs/selinux";
        let unmanaged = M::UNMANAGED | M::PRIVILEGED;
        add(
            Some(SELINUXFS),
            SELINUXFS,
            None,
            None,
            "",
            BIND,
            M::MKDIR | M::PRIVILEGED,
        );
        add(None, SELINUXFS, None, None, "", BIND_RO, unmanaged);
        add(
            None,
            SELINUXFS,
            None,
            None,
            "",
            MsFlags::MS_PRIVATE,
            unmanaged,
        );
    }

    table
}

pub fn mount_all(
    dest: Option<&str>,
    mount_settings: MountSettingsMask,
    uid_shift: libc::uid_t,
    selinux_apifs_context: Option<&str>,
) -> Result {
    type M = MountSettingsMask;
    let in_userns = mount_settings.contains(M::IN_USERNS);
    let shown = |path: &str| format!("{}{path}", dest.unwrap_or_default());

    for m in &mount_table() {
        let has = |f| m.mount_settings.contains(f);
        let fatal = has(M::FATAL);

        // What is to be mounted outside of the user namespace, but not in managed mode.
        if !mount_settings.contains(M::UNMANAGED) && has(M::UNMANAGED) && !has(M::IN_USERNS) {
            continue;
        }
        if in_userns != has(M::IN_USERNS) {
            continue;
        }
        if [
            M::APPLY_APIVFS_NETNS,
            M::APPLY_APIVFS_RO,
            M::APPLY_TMPFS_TMP,
            M::PRIVILEGED,
        ]
        .into_iter()
        .any(|f| has(f) && !mount_settings.contains(f))
        {
            continue;
        }

        let where_ = chase(
            m.where_,
            dest,
            ChaseFlags::NONEXISTENT | ChaseFlags::PREFIX_ROOT,
        )
        .map_err(|e| log_error_errno!(e, "Failed to resolve {}", shown(m.where_)))?
        .path;

        // A remount has no source.
        if m.what.is_some() {
            match path_is_mount_point(&where_) {
                Ok(true) => continue,
                Ok(false) | Err(Errno::ENOENT) => {}
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to detect whether {where_} is a mount point"
                    ));
                }
            }
        }

        if m.mount_settings.intersects(M::MKDIR | M::TOUCH) {
            let u = if mount_settings.contains(M::USE_USERNS) && !in_userns {
                uid_shift
            } else {
                UID_INVALID
            };
            let r = if has(M::TOUCH) {
                mkdir_parents_safe(dest, &where_, 0o755, u, u, MkdirFlags::empty())
            } else {
                mkdir_p_safe(dest, &where_, 0o755, u, u, MkdirFlags::empty())
            };
            if let Err(e) = r
                && e != Errno::EEXIST
            {
                if fatal && e != Errno::EROFS {
                    return Err(log_error_errno!(e, "Failed to create directory {where_}"));
                }
                log_debug_errno!(e, "Failed to create directory {where_}");
                // If the root directory is read-only try to mount anyway, and let that log errors.
                if e != Errno::EROFS {
                    continue;
                }
            }
        }

        if has(M::TOUCH)
            && let Err(e) = touch(&where_)
            && e != Errno::EEXIST
        {
            if fatal && e != Errno::EROFS {
                return Err(log_error_errno!(e, "Failed to create file {where_}"));
            }
            log_debug_errno!(e, "Failed to create file {where_}");
            if e != Errno::EROFS {
                continue;
            }
        }

        let mut o = m.options.clone();
        if m.type_ == Some("tmpfs") {
            let owner = if in_userns { 0 } else { uid_shift };
            o = tmpfs_patch_options(o.as_deref(), owner, selinux_apifs_context);
        }

        if has(M::USRQUOTA_GRACEFUL) {
            let type_ = m.type_.unwrap_or_default();
            match mount_option_supported(type_, "usrquota", None) {
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to determine if '{type_}' supports 'usrquota', assuming it doesn't"
                    );
                }
                Ok(false) => log_debug!(
                    "Kernel doesn't support 'usrquota' on '{type_}', not including in mount options for '{}'.",
                    m.where_
                ),
                Ok(true) => {
                    o = Some(match o {
                        Some(o) => format!("{o},usrquota"),
                        None => "usrquota".to_string(),
                    });
                }
            }
        }

        let prefixed = match m.what {
            Some(what) if has(M::PREFIX_ROOT) => Some(
                chase(what, dest, ChaseFlags::PREFIX_ROOT)
                    .map_err(|e| log_error_errno!(e, "Failed to resolve {}", shown(what)))?
                    .path,
            ),
            _ => None,
        };

        let r = mount_verbose_full(
            if fatal { LOG_ERR } else { LOG_DEBUG },
            prefixed.as_deref().or(m.what),
            &where_,
            m.type_,
            m.flags,
            o.as_deref(),
            has(M::FOLLOW_SYMLINKS),
        );
        if fatal {
            r?;
        }
    }

    Ok(())
}

const AT_RECURSIVE: u32 = libc::AT_RECURSIVE as u32;

fn parse_mount_bind_options(
    options: &str,
    open_tree_flags: &mut u32,
    idmapping: &mut RemountIdmapping,
) -> Result {
    let mut p = Some(options);
    while let Some(word) = extract_first_word(&mut p, Some(","), ExtractFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to extract mount option"))?
    {
        match word.as_str() {
            "rbind" => *open_tree_flags |= AT_RECURSIVE,
            "norbind" => *open_tree_flags &= !AT_RECURSIVE,
            "idmap" => *idmapping = RemountIdmapping::HostRoot,
            "noidmap" => *idmapping = RemountIdmapping::None,
            "rootidmap" => *idmapping = RemountIdmapping::HostOwner,
            "owneridmap" => *idmapping = RemountIdmapping::HostOwnerToTargetOwner,
            _ => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Invalid bind mount option: {word}"
                ));
            }
        }
    }
    Ok(())
}

fn is_dir(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

fn chown_path(path: &str, uid: libc::uid_t) -> Result {
    chown(path, Some(Uid::from_raw(uid)), Some(Gid::from_raw(uid)))
}

fn mount_bind(
    dest: &str,
    m: &CustomMount,
    uid_shift: libc::uid_t,
    uid_range: libc::uid_t,
) -> Result {
    let source = m.source.as_deref().unwrap_or_default();
    let mut open_tree_flags = OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC | AT_RECURSIVE;
    let mut idmapping = RemountIdmapping::None;
    if let Some(options) = &m.options {
        parse_mount_bind_options(options, &mut open_tree_flags, &mut idmapping)?;
    }

    // There is nothing to map to without a user namespace.
    if idmapping != RemountIdmapping::None && !uid_is_valid(uid_shift) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "ID remapping requested for {source}, but user namespacing is not enabled."
        ));
    }

    let chown_uid = if uid_is_valid(uid_shift) {
        uid_shift
    } else {
        0
    };

    // A temporary source is given to root of the container, otherwise it would show up as "nobody".
    if m.rm_rf_tmpdir.is_some() {
        chown_path(source, chown_uid)
            .map_err(|e| log_error_errno!(e, "Failed to chown {source}"))?;
    }

    // The users of ID-mapped mounts are always those of the caller's user namespace, i.e. they do
    // not nest: mapping a mount that is ID-mapped already replaces the old mapping. So the source
    // user has to be the one without any mapping, which is what a clone without one tells.
    let fd_clone = if idmapping == RemountIdmapping::None {
        open_tree(nix::fcntl::AT_FDCWD, source, open_tree_flags)
    } else {
        open_tree_try_drop_idmap(nix::fcntl::AT_FDCWD, source, open_tree_flags)
    }
    .map_err(|e| log_error_errno!(e, "Failed to clone {source}"))?;

    let source_st = fstat(&fd_clone).map_err(|e| log_error_errno!(e, "Failed to stat {source}"))?;

    let chased = chase(
        &m.destination,
        Some(dest),
        ChaseFlags::PREFIX_ROOT | ChaseFlags::NONEXISTENT,
    )
    .map_err(|e| log_error_errno!(e, "Failed to resolve {dest}/{}", m.destination))?;
    let where_ = chased.path;
    let dest_uid = if chased.exists {
        let dest_st =
            stat(where_.as_str()).map_err(|e| log_error_errno!(e, "Failed to stat {where_}"))?;
        if is_dir(&source_st) && !is_dir(&dest_st) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Cannot bind mount directory {source} on file {where_}."
            ));
        }
        if !is_dir(&source_st) && is_dir(&dest_st) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Cannot bind mount file {source} on directory {where_}."
            ));
        }
        if uid_is_valid(m.destination_uid) {
            chown_uid + m.destination_uid
        } else {
            dest_st.st_uid
        }
    } else {
        mkdir_parents_safe_label(
            Some(dest),
            &where_,
            0o755,
            chown_uid,
            chown_uid,
            MkdirFlags::IGNORE_EXISTING,
        )
        .map_err(|e| log_error_errno!(e, "Failed to make parents of {where_}"))?;

        // Everything but a directory can be mounted on a regular file.
        if is_dir(&source_st) {
            mkdir_label(&where_, 0o755)
        } else {
            touch(&where_)
        }
        .map_err(|e| log_error_errno!(e, "Failed to create mount point {where_}"))?;
        chown_path(&where_, chown_uid)
            .map_err(|e| log_error_errno!(e, "Failed to chown {where_}"))?;

        chown_uid
            + if uid_is_valid(m.destination_uid) {
                m.destination_uid
            } else {
                0
            }
    };

    move_mount(
        fd_clone.as_fd(),
        "",
        nix::fcntl::AT_FDCWD,
        &where_,
        MOVE_MOUNT_F_EMPTY_PATH,
    )
    .map_err(|e| log_error_errno!(e, "Failed to mount {source} to {where_}"))?;
    drop(fd_clone);

    if m.read_only {
        bind_remount_recursive::<&str>(&where_, MsFlags::MS_RDONLY, MsFlags::MS_RDONLY, &[])
            .map_err(|e| log_error_errno!(e, "Read-only bind mount failed"))?;
    }

    if idmapping != RemountIdmapping::None {
        remount_idmap(
            &[&where_],
            uid_shift,
            uid_range,
            source_st.st_uid,
            dest_uid,
            idmapping,
        )
        .map_err(|e| log_error_errno!(e, "Failed to map ids for bind mount {where_}"))?;
    }

    Ok(())
}

/// The path of the mount point, which `make` creates if it does not exist.
fn chase_mount_point(
    dest: &str,
    m: &CustomMount,
    what: &str,
    make: fn(&str, libc::mode_t) -> Result,
) -> Result<String> {
    let chased = chase(
        &m.destination,
        Some(dest),
        ChaseFlags::PREFIX_ROOT | ChaseFlags::NONEXISTENT,
    )
    .map_err(|e| log_error_errno!(e, "Failed to resolve {dest}/{}", m.destination))?;
    if !chased.exists {
        make(&chased.path, 0o755).map_err(|e| {
            log_error_errno!(e, "Creating mount point for {what} {} failed", chased.path)
        })?;
    }
    Ok(chased.path)
}

fn mount_tmpfs(
    dest: &str,
    m: &CustomMount,
    uid_shift: libc::uid_t,
    selinux_apifs_context: Option<&str>,
) -> Result {
    let where_ = chase_mount_point(dest, m, "tmpfs", mkdir_p_label)?;
    let options = tmpfs_patch_options(
        m.options.as_deref(),
        if uid_shift == 0 {
            UID_INVALID
        } else {
            uid_shift
        },
        selinux_apifs_context,
    );
    mount_nofollow_verbose(
        LOG_ERR,
        Some("tmpfs"),
        &where_,
        Some("tmpfs"),
        MsFlags::MS_NODEV | MsFlags::MS_STRICTATIME,
        options.as_deref(),
    )
}

fn joined_and_escaped_lower_dirs(lower: &[String]) -> String {
    lower
        .iter()
        .rev()
        .map(|l| shell_escape(l, ",:"))
        .collect::<Vec<_>>()
        .join(":")
}

fn mount_overlay(dest: &str, m: &CustomMount) -> Result {
    let where_ = chase_mount_point(dest, m, "overlay", mkdir_label)?;
    let source = m.source.as_deref().unwrap_or_default();
    let _ = mkdir_p_label(source, 0o755);

    let lower = joined_and_escaped_lower_dirs(&m.lower);
    let escaped_source = shell_escape(source, ",:");
    let (flags, options) = if m.read_only {
        (
            MsFlags::MS_RDONLY,
            format!("lowerdir={escaped_source}:{lower}"),
        )
    } else {
        let escaped_work_dir = shell_escape(m.work_dir.as_deref().unwrap_or_default(), ",:");
        (
            MsFlags::empty(),
            format!("lowerdir={lower},upperdir={escaped_source},workdir={escaped_work_dir}"),
        )
    };
    mount_nofollow_verbose(
        LOG_ERR,
        Some("overlay"),
        &where_,
        Some("overlay"),
        flags,
        Some(&options),
    )
}

fn mount_inaccessible(dest: &str, m: &CustomMount) -> Result {
    let level = if m.graceful { LOG_DEBUG } else { LOG_ERR };
    let ignore = |e| if m.graceful { Ok(()) } else { Err(e) };

    let (where_, st) =
        match chase_and_stat_full(&m.destination, Some(dest), ChaseFlags::PREFIX_ROOT) {
            Ok(found) => found,
            Err(e) => {
                return ignore(log_full_errno!(
                    level,
                    e,
                    "Failed to resolve {dest}/{}",
                    m.destination
                ));
            }
        };

    let source = match mode_to_inaccessible_node(None, st.st_mode) {
        Ok(source) => source,
        Err(e) => return ignore(e),
    };
    if let Err(e) =
        mount_nofollow_verbose(level, Some(&source), &where_, None, MsFlags::MS_BIND, None)
    {
        return ignore(e);
    }
    let flags = MsFlags::MS_BIND | MsFlags::MS_RDONLY | MsFlags::MS_REMOUNT;
    if let Err(e) = mount_nofollow_verbose(level, None, &where_, None, flags, None) {
        let _ = umount_verbose(level, &where_, MntFlags::UMOUNT_NOFOLLOW);
        return ignore(e);
    }
    Ok(())
}

fn mount_arbitrary(dest: &str, m: &CustomMount) -> Result {
    let where_ = chase_mount_point(dest, m, "mount", mkdir_p_label)?;
    mount_nofollow_verbose(
        LOG_ERR,
        m.source.as_deref(),
        &where_,
        m.type_argument.as_deref(),
        MsFlags::empty(),
        m.options.as_deref(),
    )
}

pub fn mount_custom(
    dest: &str,
    mounts: &[CustomMount],
    uid_shift: libc::uid_t,
    uid_range: libc::uid_t,
    selinux_apifs_context: Option<&str>,
    mount_settings: MountSettingsMask,
) -> Result {
    for m in mounts {
        if mount_settings.contains(MountSettingsMask::IN_USERNS) != m.in_userns {
            continue;
        }
        let is_root = path_equal(&m.destination, "/");
        if mount_settings.contains(MountSettingsMask::ROOT_ONLY) && !is_root {
            continue;
        }
        if mount_settings.contains(MountSettingsMask::NON_ROOT_ONLY) && is_root {
            continue;
        }

        match m.type_ {
            CustomMountType::Bind => mount_bind(dest, m, uid_shift, uid_range)?,
            CustomMountType::Tmpfs => mount_tmpfs(dest, m, uid_shift, selinux_apifs_context)?,
            CustomMountType::Overlay => mount_overlay(dest, m)?,
            CustomMountType::Inaccessible => mount_inaccessible(dest, m)?,
            CustomMountType::Arbitrary => mount_arbitrary(dest, m)?,
        }
    }
    Ok(())
}

pub fn has_custom_root_mount(mounts: &[CustomMount]) -> bool {
    mounts.iter().any(|m| path_equal(&m.destination, "/"))
}

fn volatile_tmpfs_options(
    limits: &str,
    uid_shift: libc::uid_t,
    selinux_apifs_context: Option<&str>,
) -> Option<String> {
    let options = format!("mode=0755{limits}");
    tmpfs_patch_options(
        Some(&options),
        if uid_shift == 0 {
            UID_INVALID
        } else {
            uid_shift
        },
        selinux_apifs_context,
    )
}

/// `--volatile=state`: everything is read-only, and there will be a tmpfs on /var.
fn setup_volatile_state(directory: &str) -> Result {
    bind_remount_recursive::<&str>(directory, MsFlags::MS_RDONLY, MsFlags::MS_RDONLY, &[])
        .map_err(|e| log_error_errno!(e, "Failed to remount {directory} read-only"))
}

fn setup_volatile_state_after_remount_idmap(
    directory: &str,
    uid_shift: libc::uid_t,
    selinux_apifs_context: Option<&str>,
) -> Result {
    let p = path_join(&[directory, "/var"]);
    match mkdir(p.as_str(), Mode::from_bits_retain(0o755)) {
        Ok(()) | Err(Errno::EEXIST) => {}
        Err(e) => return Err(log_error_errno!(e, "Failed to create {directory}")),
    }
    let options = volatile_tmpfs_options(
        TMPFS_LIMITS_VOLATILE_STATE,
        uid_shift,
        selinux_apifs_context,
    );
    mount_nofollow_verbose(
        LOG_ERR,
        Some("tmpfs"),
        &p,
        Some("tmpfs"),
        MsFlags::MS_STRICTATIME,
        options.as_deref(),
    )
}

/// `--volatile=yes`: the root directory is a tmpfs, with the original /usr read-only in it.
fn setup_volatile_yes(
    directory: &str,
    uid_shift: libc::uid_t,
    selinux_apifs_context: Option<&str>,
) -> Result {
    let bindir = path_join(&[directory, "/bin"]);
    match lstat(bindir.as_str()) {
        // Without /bin the image is probably just a naked /usr, and we can create the rest.
        Err(Errno::ENOENT) => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to stat /bin directory below image"
            ));
        }
        Ok(st) if is_dir(&st) => {
            return Err(log_error_synthetic!(
                Errno::EISDIR,
                "Sorry, --volatile=yes mode is not supported with OS images that have not merged /bin/, /sbin/, \
                 /lib/, /lib64/ into /usr/. Please work with your distribution and help them adopt the merged \
                 /usr scheme."
            ));
        }
        Ok(st) if st.st_mode & libc::S_IFMT != libc::S_IFLNK => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Error starting image: if --volatile=yes is used /bin must be a symlink (for merged /usr support) \
                 or non-existent (in which case a symlink is created automatically)."
            ));
        }
        Ok(_) => {}
    }

    let template = mkdtemp_malloc(Some("/tmp/nspawn-volatile-XXXXXX"))
        .map_err(|e| log_error_errno!(e, "Failed to create temporary directory"))?;
    let t = path_join(&[&template, "/usr"]);
    let mut tmpfs_mounted = false;
    let mut bind_mounted = false;
    let mut setup = || -> Result {
        let options = volatile_tmpfs_options(TMPFS_LIMITS_ROOTFS, uid_shift, selinux_apifs_context);
        mount_nofollow_verbose(
            LOG_ERR,
            Some("tmpfs"),
            &template,
            Some("tmpfs"),
            MsFlags::MS_STRICTATIME,
            options.as_deref(),
        )?;
        tmpfs_mounted = true;

        let f = path_join(&[directory, "/usr"]);
        match mkdir(t.as_str(), Mode::from_bits_retain(0o755)) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to create {t}")),
        }

        mount_nofollow_verbose(
            LOG_ERR,
            Some(&f),
            &t,
            None,
            MsFlags::MS_BIND | MsFlags::MS_REC,
            None,
        )?;
        bind_mounted = true;

        bind_remount_recursive::<&str>(&t, MsFlags::MS_RDONLY, MsFlags::MS_RDONLY, &[])
            .map_err(|e| log_error_errno!(e, "Failed to remount {t} read-only"))?;
        mount_nofollow_verbose(
            LOG_ERR,
            Some(&template),
            directory,
            None,
            MsFlags::MS_MOVE,
            None,
        )
    };
    let r = setup();
    if r.is_err() {
        if bind_mounted {
            let _ = umount_verbose(LOG_ERR, &t, MntFlags::UMOUNT_NOFOLLOW);
        }
        if tmpfs_mounted {
            let _ = umount_verbose(LOG_ERR, &template, MntFlags::UMOUNT_NOFOLLOW);
        }
    }
    let _ = std::fs::remove_dir(&template);
    r
}

/// `--volatile=overlay`: an overlayfs on top of the root directory, with that as lower directory.
fn setup_volatile_overlay(
    directory: &str,
    uid_shift: libc::uid_t,
    selinux_apifs_context: Option<&str>,
) -> Result {
    let template = mkdtemp_malloc(Some("/tmp/nspawn-volatile-XXXXXX"))
        .map_err(|e| log_error_errno!(e, "Failed to create temporary directory"))?;
    let mut tmpfs_mounted = false;
    let mut setup = || -> Result {
        let options = volatile_tmpfs_options(TMPFS_LIMITS_ROOTFS, uid_shift, selinux_apifs_context);
        mount_nofollow_verbose(
            LOG_ERR,
            Some("tmpfs"),
            &template,
            Some("tmpfs"),
            MsFlags::MS_STRICTATIME,
            options.as_deref(),
        )?;
        tmpfs_mounted = true;

        let upper = format!("{template}/upper");
        let work = format!("{template}/work");
        for d in [&upper, &work] {
            mkdir(d.as_str(), Mode::from_bits_retain(0o755))
                .map_err(|e| log_error_errno!(e, "Failed to create {d}"))?;
        }

        let options = format!(
            "lowerdir={},upperdir={},workdir={}",
            shell_escape(directory, ",:"),
            shell_escape(&upper, ",:"),
            shell_escape(&work, ",:")
        );
        mount_nofollow_verbose(
            LOG_ERR,
            Some("overlay"),
            directory,
            Some("overlay"),
            MsFlags::empty(),
            Some(&options),
        )
    };
    let r = setup();
    if tmpfs_mounted {
        let _ = umount_verbose(LOG_ERR, &template, MntFlags::UMOUNT_NOFOLLOW);
    }
    let _ = std::fs::remove_dir(&template);
    r
}

pub fn setup_volatile_mode(
    directory: &str,
    mode: VolatileMode,
    uid_shift: libc::uid_t,
    selinux_apifs_context: Option<&str>,
) -> Result {
    match mode {
        VolatileMode::Yes => setup_volatile_yes(directory, uid_shift, selinux_apifs_context),
        VolatileMode::State => setup_volatile_state(directory),
        VolatileMode::Overlay => {
            setup_volatile_overlay(directory, uid_shift, selinux_apifs_context)
        }
        VolatileMode::No => Ok(()),
    }
}

pub fn setup_volatile_mode_after_remount_idmap(
    directory: &str,
    mode: VolatileMode,
    uid_shift: libc::uid_t,
    selinux_apifs_context: Option<&str>,
) -> Result {
    match mode {
        VolatileMode::State => {
            setup_volatile_state_after_remount_idmap(directory, uid_shift, selinux_apifs_context)
        }
        _ => Ok(()),
    }
}

/// The new root and the place for the old one.
pub fn pivot_root_parse(s: &str) -> Result<(String, Option<String>)> {
    let mut p = Some(s);
    let root_new = extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
        .ok_or(Errno::EINVAL)?;
    let root_old = p.filter(|p| !p.is_empty());

    let valid = |p: &str| path_is_absolute(p) && path_is_normalized(p);
    if !valid(&root_new) || !root_old.is_none_or(valid) {
        return Err(Errno::EINVAL);
    }
    Ok((root_new, root_old.map(str::to_string)))
}

/// Pivots `pivot_root_new` to / and the existing / to `pivot_root_old`, or makes that disappear.
///
/// This is typically used for OSTree-style containers, where the root partition has several sysroots
/// that could be run, and the boot loader and the initrd would choose one. Then `pivot_root_new` is
/// /ostree/deploy/$os/deploy/$checksum and `pivot_root_old` is /sysroot. (The mount of /var that
/// OSTree expects is up to --bind=.)
///
/// All file systems at and below `directory` have to be private or slave mounts, so that they can be
/// moved.
pub fn setup_pivot_root(
    directory: &str,
    pivot_root_new: Option<&str>,
    pivot_root_old: Option<&str>,
) -> Result {
    let Some(pivot_root_new) = pivot_root_new else {
        return Ok(());
    };
    let directory_pivot_root_new = path_join(&[directory, pivot_root_new]);
    let move_ = |from: &str, to: &str| {
        mount_nofollow_verbose(LOG_ERR, Some(from), to, None, MsFlags::MS_MOVE, None)
    };

    // Makes it movable.
    mount_nofollow_verbose(
        LOG_ERR,
        Some(&directory_pivot_root_new),
        &directory_pivot_root_new,
        None,
        MsFlags::MS_BIND,
        None,
    )?;

    let Some(pivot_root_old) = pivot_root_old else {
        return move_(&directory_pivot_root_new, directory);
    };

    // This directory has to be a child of neither of them.
    let pivot_tmp = mkdtemp_malloc(Some("/tmp/nspawn-pivot-XXXXXX"))
        .map_err(|e| log_error_errno!(e, "Failed to create temporary directory"))?;
    let r = move_(&directory_pivot_root_new, &pivot_tmp)
        .and_then(|()| move_(directory, &path_join(&[&pivot_tmp, pivot_root_old])))
        .and_then(|()| move_(&pivot_tmp, directory));
    let _ = std::fs::remove_dir(&pivot_tmp);
    r
}

const NSPAWN_PRIVATE_FULLY_VISIBLE_PROCFS: &str = "/run/host/proc";
const NSPAWN_PRIVATE_FULLY_VISIBLE_SYSFS: &str = "/run/host/sys";

pub fn pin_fully_visible_api_fs() -> Result {
    log_debug!("Pinning fully visible API FS");

    for (type_, path, flags) in [
        (
            "proc",
            NSPAWN_PRIVATE_FULLY_VISIBLE_PROCFS,
            PROC_DEFAULT_MOUNT_FLAGS,
        ),
        (
            "sysfs",
            NSPAWN_PRIVATE_FULLY_VISIBLE_SYSFS,
            SYS_DEFAULT_MOUNT_FLAGS,
        ),
    ] {
        let _ = mkdir_p(path, 0o755);
        mount_follow_verbose(LOG_ERR, Some(type_), path, Some(type_), flags, None)?;
    }
    Ok(())
}

fn do_wipe_fully_visible_api_fs() -> Result {
    for (what, path) in [
        ("proc", NSPAWN_PRIVATE_FULLY_VISIBLE_PROCFS),
        ("sys", NSPAWN_PRIVATE_FULLY_VISIBLE_SYSFS),
    ] {
        nix::mount::umount2(path, MntFlags::MNT_DETACH)
            .map_err(|e| log_error_errno!(e, "Failed to unmount temporary {what}"))?;
        std::fs::remove_dir(path)
            .map_err(|e| log_error_errno!(e, "Failed to remove temporary {what} mountpoint"))?;
    }
    Ok(())
}

pub fn wipe_fully_visible_api_fs(mntns_fd: BorrowedFd) -> Result {
    log_debug!("Wiping fully visible API FS");

    let orig_mntns_fd = namespace_open_by_type(NamespaceType::Mount)
        .map_err(|e| log_error_errno!(e, "Failed to pin originating mount namespace"))?;
    setns(mntns_fd, CloneFlags::CLONE_NEWNS)
        .map_err(|e| log_error_errno!(e, "Failed to enter mount namespace"))?;

    let r = do_wipe_fully_visible_api_fs();

    setns(&orig_mntns_fd, CloneFlags::CLONE_NEWNS)
        .map_err(|e| log_error_errno!(e, "Failed to enter original mount namespace"))?;
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_mounts_with_and_without_destination() {
        let mut l = Vec::new();
        bind_mount_parse(&mut l, "/foo:/bar:norbind,idmap", true).unwrap();
        bind_mount_parse(&mut l, "+/foo", false).unwrap();
        bind_mount_parse(&mut l, ":/tmpdir", false).unwrap();
        bind_mount_parse(&mut l, "/a\\:b:/c", false).unwrap();
        let shown: Vec<_> = l
            .iter()
            .map(|m| {
                (
                    m.source.as_deref(),
                    m.destination.as_str(),
                    m.options.as_deref(),
                    m.read_only,
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (Some("/foo"), "/bar", Some("norbind,idmap"), true),
                (Some("+/foo"), "/foo", None, false),
                (None, "/tmpdir", None, false),
                (Some("/a:b"), "/c", None, false),
            ]
        );
        for bad in ["", "/foo:bar", "+foo:/bar"] {
            assert_eq!(
                bind_mount_parse(&mut l, bad, false),
                Err(Errno::EINVAL),
                "{bad}"
            );
        }
    }

    #[test]
    fn overlay_mounts() {
        let mut l = Vec::new();
        overlay_mount_parse(&mut l, "/lower:+/upper", false).unwrap();
        overlay_mount_parse(&mut l, "/a:+/b:/upper:/dest", true).unwrap();
        overlay_mount_parse(&mut l, "/a::/dest", false).unwrap();
        let shown: Vec<_> = l
            .iter()
            .map(|m| {
                (
                    m.lower.join(" "),
                    m.source.as_deref(),
                    m.destination.as_str(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("/lower".to_string(), Some("+/upper"), "/upper"),
                ("/a +/b".to_string(), Some("/upper"), "/dest"),
                ("/a".to_string(), None, "/dest"),
            ]
        );
        assert_eq!(
            overlay_mount_parse(&mut l, "/lower", false),
            Err(Errno::EADDRNOTAVAIL)
        );
        assert_eq!(
            joined_and_escaped_lower_dirs(&["/a,b".into(), "/c:d".into()]),
            "/c\\:d:/a\\,b"
        );
    }

    #[test]
    fn pivot_roots() {
        assert_eq!(pivot_root_parse("/new"), Ok(("/new".into(), None)));
        assert_eq!(
            pivot_root_parse("/new:/old"),
            Ok(("/new".into(), Some("/old".into())))
        );
        assert_eq!(pivot_root_parse("/new/../x"), Err(Errno::EINVAL));
        assert_eq!(pivot_root_parse("new"), Err(Errno::EINVAL));
        assert_eq!(pivot_root_parse(""), Err(Errno::EINVAL));
    }
}
