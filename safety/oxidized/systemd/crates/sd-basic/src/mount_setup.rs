use crate::conf_files::{ConfFilesFlags, conf_files_list};
use crate::config::TTY_GID_STR;
use crate::const_concat;
use crate::dev_setup::{dev_setup, make_inaccessible_nodes};
use crate::efivars::is_efi_boot;
use crate::fd_util::AT_FDCWD;
use crate::fileio::read_full_file;
use crate::label_util::{LabelFixFlags, label_fix};
use crate::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use crate::mkdir::{mkdir_label, mkdir_p, mkdir_p_label};
use crate::mount_util::{mount_nofollow_verbose, mount_verbose_full};
use crate::mountpoint_util::{
    TMPFS_LIMITS_DEV, TMPFS_LIMITS_RUN, mount_option_supported, path_is_mount_point_full,
};
use crate::path_util::{
    path_equal, path_is_absolute, path_is_normalized, path_simplify, path_startswith,
    path_startswith_set,
};
use crate::recurse_dir::{RecurseDirEvent, RecurseDirFlags, RecurseDirResult, recurse_dir_at};
use crate::smack_util::mac_smack_use;
use crate::time::{format_timespan, now};
use crate::user_util::{GID_INVALID, UID_INVALID};
use crate::virt::in_container;
use crate::{Errno, Result};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::unistd::{AccessFlags, access};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    struct MountMode: u32 {
        /// Do not go on without it.
        const FATAL = 1 << 0;
        /// Also in containers, where the rest is left to the container manager.
        const IN_CONTAINER = 1 << 1;
        const CHECK_WRITABLE = 1 << 2;
        const FOLLOW_SYMLINK = 1 << 3;
    }
}

struct MountPoint {
    what: &'static str,
    target: &'static str,
    fstype: &'static str,
    options: Option<String>,
    /// More options, if the kernel knows about them.
    options_fn: Option<fn(priority: i32, fstype: &str) -> Option<&'static str>>,
    flags: MsFlags,
    mode: MountMode,
    condition_fn: Option<fn() -> bool>,
}

fn cgroupfs_mount_options(priority: i32, _fstype: &str) -> Option<&'static str> {
    match mount_option_supported("cgroup2", "memory_hugetlb_accounting", None) {
        Ok(true) => return Some("memory_hugetlb_accounting"),
        Ok(false) => {
            log_debug!(
                "'memory_hugetlb_accounting' not supported by cgroupfs, not using mount option."
            );
        }
        Err(e) => {
            log_full_errno!(
                priority,
                e,
                "Failed to determine whether cgroupfs supports 'memory_hugetlb_accounting' mount option, assuming not"
            );
        }
    }
    None
}

const CGROUPFS_OPTIONS: &str = "nsdelegate,memory_recursiveprot";
const CGROUPFS_FLAGS: MsFlags = MsFlags::MS_NOSUID
    .union(MsFlags::MS_NOEXEC)
    .union(MsFlags::MS_NODEV);

/// Mounts another instance with the options we use. Without a cgroup namespace the options of the
/// latest one apply to all of them.
pub fn mount_cgroupfs(path: &str) -> Result {
    let mut opts = CGROUPFS_OPTIONS.to_owned();
    if let Some(o) = cgroupfs_mount_options(LOG_WARNING, "cgroup2") {
        opts = format!("{opts},{o}");
    }
    mount_nofollow_verbose(
        LOG_ERR,
        Some("cgroup2"),
        path,
        Some("cgroup2"),
        CGROUPFS_FLAGS,
        Some(&opts),
    )
}

fn usrquota_mount_option(priority: i32, fstype: &str) -> Option<&'static str> {
    match mount_option_supported(fstype, "usrquota", None) {
        Ok(true) => return Some("usrquota"),
        Ok(false) => {
            log_debug!("Not enabling 'usrquota' for '{fstype}' as kernel lacks support for it.")
        }
        Err(e) => {
            log_full_errno!(
                priority,
                e,
                "Unable to determine whether {fstype} supports 'usrquota' mount option, assuming not"
            );
        }
    }
    None
}

/// What is needed before the policies of the security modules are loaded: the first three for
/// SELinux, securityfs for IMA and smackfs for SMACK.
const N_EARLY_MOUNT: usize = 5;

/// If a path is there twice, the first entry whose condition holds is the one that counts, since
/// after that it is a mount point.
fn mount_table() -> Vec<MountPoint> {
    use MountMode as Mode;
    let point = |what, target, fstype, options: Option<&str>, flags, mode| MountPoint {
        what,
        target,
        fstype,
        options: options.map(String::from),
        options_fn: None,
        flags,
        mode,
        condition_fn: None,
    };
    let strict = MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV;
    let writable = MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_STRICTATIME;
    let always = Mode::FATAL | Mode::IN_CONTAINER;
    let dev_options = format!("mode=0755{TMPFS_LIMITS_DEV}");
    let run_options = |smack| format!("mode=0755{smack}{TMPFS_LIMITS_RUN}");
    vec![
        point(
            "proc",
            "/proc",
            "proc",
            None,
            strict,
            always | Mode::FOLLOW_SYMLINK,
        ),
        point("sysfs", "/sys", "sysfs", None, strict, always),
        point(
            "devtmpfs",
            "/dev",
            "devtmpfs",
            Some(&dev_options),
            MsFlags::MS_NOSUID | MsFlags::MS_STRICTATIME,
            always,
        ),
        point(
            "securityfs",
            "/sys/kernel/security",
            "securityfs",
            None,
            strict,
            Mode::empty(),
        ),
        MountPoint {
            condition_fn: Some(mac_smack_use),
            ..point(
                "smackfs",
                "/sys/fs/smackfs",
                "smackfs",
                Some("smackfsdef=*"),
                strict,
                Mode::FATAL,
            )
        },
        MountPoint {
            options_fn: Some(usrquota_mount_option),
            condition_fn: Some(mac_smack_use),
            ..point(
                "tmpfs",
                "/dev/shm",
                "tmpfs",
                Some("mode=01777,smackfsroot=*"),
                writable,
                Mode::FATAL,
            )
        },
        MountPoint {
            options_fn: Some(usrquota_mount_option),
            ..point(
                "tmpfs",
                "/dev/shm",
                "tmpfs",
                Some("mode=01777"),
                writable,
                always,
            )
        },
        point(
            "devpts",
            "/dev/pts",
            "devpts",
            Some(const_concat!("mode=0600,gid=", TTY_GID_STR)),
            MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
            Mode::IN_CONTAINER,
        ),
        MountPoint {
            condition_fn: Some(mac_smack_use),
            ..point(
                "tmpfs",
                "/run",
                "tmpfs",
                Some(&run_options(",smackfsroot=*")),
                writable,
                Mode::FATAL,
            )
        },
        point(
            "tmpfs",
            "/run",
            "tmpfs",
            Some(&run_options("")),
            writable,
            always,
        ),
        MountPoint {
            options_fn: Some(cgroupfs_mount_options),
            ..point(
                "cgroup2",
                "/sys/fs/cgroup",
                "cgroup2",
                Some(CGROUPFS_OPTIONS),
                CGROUPFS_FLAGS,
                always | Mode::CHECK_WRITABLE,
            )
        },
        point(
            "pstore",
            "/sys/fs/pstore",
            "pstore",
            None,
            strict,
            Mode::empty(),
        ),
        MountPoint {
            condition_fn: Some(is_efi_boot),
            ..point(
                "efivarfs",
                "/sys/firmware/efi/efivars",
                "efivarfs",
                None,
                strict,
                Mode::empty(),
            )
        },
        point(
            "bpf",
            "/sys/fs/bpf",
            "bpf",
            Some("mode=0700"),
            strict,
            Mode::empty(),
        ),
    ]
}

/// Whether it is one of ours, for which there is no unit.
pub fn mount_point_is_api(path: &str) -> bool {
    mount_table().iter().any(|i| path_equal(path, i.target))
        || path_startswith(path, "/sys/fs/cgroup/").is_some()
}

/// Whether somebody else mounted it below our API file systems, or it is from the container
/// manager.
pub fn mount_point_ignore(path: &str) -> bool {
    [
        "/sys/fs/selinux",
        "/dev/console",
        "/proc/kmsg",
        "/proc/sys",
        "/proc/sys/kernel/random/boot_id",
    ]
    .iter()
    .any(|i| path_equal(path, i))
        || path_startswith(path, "/run/host").is_some()
}

fn mount_one(p: &MountPoint, relabel: bool) -> Result {
    let fatal = p.mode.contains(MountMode::FATAL);
    let priority = if fatal { LOG_ERR } else { LOG_DEBUG };
    let result = |e| if fatal { Err(e) } else { Ok(()) };

    if p.condition_fn.is_some_and(|f| !f()) {
        return Ok(());
    }
    if relabel {
        let _ = label_fix(
            p.target,
            LabelFixFlags::IGNORE_ENOENT | LabelFixFlags::IGNORE_EROFS,
        );
    }
    match path_is_mount_point_full(p.target, None, libc::AT_SYMLINK_FOLLOW) {
        Ok(true) => return Ok(()),
        Ok(false) | Err(Errno::ENOENT) => {}
        Err(e) => {
            log_full_errno!(
                priority,
                e,
                "Failed to determine whether {} is a mount point",
                p.target
            );
            return result(e);
        }
    }
    if !p.mode.contains(MountMode::IN_CONTAINER) && in_container() {
        return Ok(());
    }

    // Its mode does not matter, since that of the file system takes its place.
    let _ = if relabel {
        mkdir_p_label(p.target, 0o755)
    } else {
        mkdir_p(p.target, 0o755)
    };

    let extra = p.options_fn.and_then(|f| f(priority, p.fstype));
    let options: Vec<&str> = p.options.as_deref().into_iter().chain(extra).collect();
    let options = (!options.is_empty()).then(|| options.join(","));
    let follow = p.mode.contains(MountMode::FOLLOW_SYMLINK);
    if let Err(e) = mount_verbose_full(
        priority,
        Some(p.what),
        p.target,
        Some(p.fstype),
        p.flags,
        options.as_deref(),
        follow,
    ) {
        return result(e);
    }
    if relabel {
        let _ = label_fix(p.target, LabelFixFlags::empty());
    }

    if p.mode.contains(MountMode::CHECK_WRITABLE)
        && let Err(e) = access(p.target, AccessFlags::W_OK)
    {
        let _ = umount2(p.target, MntFlags::UMOUNT_NOFOLLOW);
        let _ = std::fs::remove_dir(p.target);
        log_full_errno!(
            priority,
            e,
            "Mount point '{}' not writable after mounting, undoing",
            p.target
        );
        return result(e);
    }
    Ok(())
}

/// Mounts as many as possible and returns the first error.
fn mount_points_setup(n: usize, loaded_policy: bool) -> Result {
    let mut ret = Ok(());
    for mp in mount_table().iter().take(n) {
        ret = ret.and(mount_one(mp, loaded_policy));
    }
    ret
}

/// Only what is needed for loading security policies.
pub fn mount_setup_early() -> Result {
    mount_points_setup(N_EARLY_MOUNT, false)
}

fn relabel_tree(path: &str) {
    let flags = RecurseDirFlags::ENSURE_TYPE | RecurseDirFlags::SAME_MOUNT;
    let r = recurse_dir_at(AT_FDCWD, Some(path), 0, None, flags, &mut |event, i| {
        let path = i.path.unwrap_or_default();
        match event {
            RecurseDirEvent::Leave | RecurseDirEvent::SkipMount => {
                return Ok(RecurseDirResult::Continue);
            }
            // These are big, and their labels are right already.
            RecurseDirEvent::Enter
                if path_startswith_set(path, &["/run/initramfs", "/run/nextroot"]).is_some() =>
            {
                return Ok(RecurseDirResult::SkipEntry);
            }
            _ => {}
        }
        let _ = label_fix(path, LabelFixFlags::empty());
        Ok(RecurseDirResult::Continue)
    });
    if let Err(e) = r {
        log_debug_errno!(e, "Failed to recursively relabel '{path}'");
    }
}

/// Relabels what the initrd lists in /run/systemd/relabel-extra.d/*.relabel, one absolute path per
/// line, and removes the lists. Returns how many paths there were.
fn relabel_extra() -> Result<usize> {
    let flags = ConfFilesFlags::FILTER_MASKED | ConfFilesFlags::REGULAR | ConfFilesFlags::WARN;
    let files = conf_files_list(
        Some(".relabel"),
        None,
        flags,
        "/run/systemd/relabel-extra.d/",
    )
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to enumerate /run/systemd/relabel-extra.d/, ignoring"
        )
    })?;
    let mut c = 0;
    for file in files {
        let contents = match read_full_file(&file) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) => {
                log_warning_errno!(e, "Failed to open {file}, ignoring");
                continue;
            }
        };
        for line in contents.lines() {
            let line = path_simplify(line);
            if !path_is_normalized(&line) {
                log_warning!("Path to relabel is not normalized, ignoring: {line}");
                continue;
            }
            if !path_is_absolute(&line) {
                log_warning!("Path to relabel is not absolute, ignoring: {line}");
                continue;
            }
            log_debug!("Relabelling additional file/directory '{line}'.");
            let _ = label_fix(&line, LabelFixFlags::empty());
            relabel_tree(&line);
            c += 1;
        }
        if let Err(e) = nix::unistd::unlink(file.as_str()) {
            log_warning_errno!(e, "Failed to remove {file}, ignoring");
        }
    }
    match std::fs::remove_dir("/run/systemd/relabel-extra.d")
        .map_err(|e| crate::errno::errno_of(&e))
    {
        Ok(()) | Err(Errno::ENOENT) => {}
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to remove /run/systemd/relabel-extra.d/ directory"
            );
        }
    }
    Ok(c)
}

/// Mounts all API file systems and creates what has to be there early.
pub fn mount_setup(loaded_policy: bool, leave_propagation: bool) -> Result {
    mount_points_setup(usize::MAX, loaded_policy)?;

    // In devtmpfs and /run every inode has its own label, unlike in the others.
    if loaded_policy {
        let before_relabel = now(libc::CLOCK_MONOTONIC);
        for i in ["/dev", "/dev/shm", "/run"] {
            relabel_tree(i);
        }
        let extra = if relabel_extra().is_ok_and(|n| n > 0) {
            ", and additional files"
        } else {
            ""
        };
        log_info!(
            "Relabeled /dev/, /dev/shm/, /run/{extra} in {}.",
            format_timespan(now(libc::CLOCK_MONOTONIC) - before_relabel, 0)
        );
    }

    // udev creates these too, but some scripts need them earlier.
    dev_setup(None, UID_INVALID, GID_INVALID);

    // The kernel's default is private, but with shared mounts containers work out of the box. A
    // container manager knows itself what it wants.
    if !in_container()
        && !leave_propagation
        && let Err(e) = mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_REC | MsFlags::MS_SHARED,
            None::<&str>,
        )
    {
        log_warning_errno!(
            e,
            "Failed to set up the root directory for shared mount propagation"
        );
    }

    // The second one is what sd_booted() looks for, also in copies of it in other programs. The
    // third one is where sandboxes assemble their root directory, even without privileges.
    for (path, mode) in [
        ("/run/systemd", 0o755),
        ("/run/systemd/system", 0o755),
        ("/run/systemd/mount-rootfs", 0o555),
        ("/run/credentials", 0o755),
    ] {
        let _ = mkdir_label(path, mode);
    }

    // The nodes of a container manager are better than ours, since it may be allowed to create
    // device nodes, on a mount that we cannot make writable.
    match access("/run/host/inaccessible/", AccessFlags::F_OK) {
        Ok(()) => {
            let _ = std::os::unix::fs::symlink("../host/inaccessible", "/run/systemd/inaccessible");
        }
        Err(e) => {
            if e != Errno::ENOENT {
                log_debug_errno!(
                    e,
                    "Failed to check if /run/host/inaccessible exists, ignoring"
                );
            }
            let _ = make_inaccessible_nodes(Some("/run/systemd"), UID_INVALID, GID_INVALID);
        }
    }
    Ok(())
}
