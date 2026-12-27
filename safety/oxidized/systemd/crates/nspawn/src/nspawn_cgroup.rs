//! `src/nspawn/nspawn-cgroup.c`: the control groups of the container and of ourselves.

use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::{AtFlags, OFlag, open};
use nix::mount::MsFlags;
use nix::sys::stat::Mode;
use nix::unistd::{AccessFlags, Gid, Uid, faccessat, fchownat};
use sd_basic::cgroup_util::{
    cg_create, cg_create_and_attach, cg_enable, cg_fd_attach, cg_get_path, cg_mask_supported,
    cg_path_open, cg_pid_get_path, cg_pidref_get_path,
};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::mount_setup::mount_cgroupfs;
use sd_basic::mount_util::mount_nofollow_verbose;
use sd_basic::mountpoint_util::is_mount_point_at;
use sd_basic::path_util::{path_equal, path_join};
use sd_basic::pidref::PidRef;
use sd_basic::{Errno, Result, log_error_errno, log_full_errno};
use sd_dissect::nsresource::nsresource_add_cgroup;
use sd_shared::log_error_synthetic;

fn chown_cgroup_path(path: &str, uid_shift: libc::uid_t) -> Result {
    let fd = open(
        path,
        OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY,
        Mode::empty(),
    )?;
    for name in [
        ".",
        "cgroup.controllers",
        "cgroup.events",
        "cgroup.procs",
        "cgroup.stat",
        "cgroup.subtree_control",
        "cgroup.threads",
        "memory.oom.group",
        "memory.reclaim",
    ] {
        let owner = (
            Some(Uid::from_raw(uid_shift)),
            Some(Gid::from_raw(uid_shift)),
        );
        if let Err(e) = fchownat(&fd, name, owner.0, owner.1, AtFlags::empty()) {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to chown \"{path}/{name}\", ignoring");
        }
    }
    Ok(())
}

/// Moves the container into a control group of its own, and with `keep_unit` also ourselves.
/// `userns_fd` is the namespace in managed mode.
///
/// Inner nodes may only have subgroups, but no processes, so if there is no scope unit for the
/// container both need a group. Besides, payloads such as systemd manage the attributes of the group
/// they run in, while the service manager of the host only delegates the children of the unit's group.
/// So there is a group in between even if there is a scope.
pub fn create_subcgroup(
    pid: &PidRef,
    keep_unit: bool,
    uid_shift: libc::uid_t,
    userns_fd: Option<BorrowedFd>,
) -> Result {
    let supported = cg_mask_supported()
        .map_err(|e| log_error_errno!(e, "Failed to determine supported controllers"))?;

    let cgroup = if keep_unit {
        cg_pid_get_path(0)
    } else {
        cg_pidref_get_path(pid)
    }
    .map_err(|e| log_error_errno!(e, "Failed to get our control group"))?;
    // The service manager may have put us there already.
    let cgroup = cgroup.strip_suffix("/supervisor").unwrap_or(&cgroup);

    let payload = path_join(&[cgroup, "payload"]);
    if userns_fd.is_none() {
        cg_create_and_attach(&payload, pid.pid)
    } else {
        cg_create(&payload)
    }
    .map_err(|e| log_error_errno!(e, "Failed to create {payload} subcgroup"))?;

    if userns_fd.is_some() {
        let cgroup_fd = cg_path_open(&payload)
            .map_err(|e| log_error_errno!(e, "Failed to open cgroup {payload}"))?;
        cg_fd_attach(cgroup_fd.as_fd(), pid.pid).map_err(|e| {
            log_error_errno!(e, "Failed to add process {} to cgroup {payload}", pid.pid)
        })?;
        nsresource_add_cgroup(None, userns_fd, cgroup_fd.as_fd())
            .map_err(|e| log_error_errno!(e, "Failed to add cgroup {payload} to userns"))?;
    } else {
        let fs = cg_get_path(&payload, None);
        chown_cgroup_path(&fs, uid_shift)
            .map_err(|e| log_error_errno!(e, "Failed to chown() cgroup {fs}"))?;
    }

    if keep_unit {
        let supervisor = path_join(&[cgroup, "supervisor"]);
        cg_create_and_attach(&supervisor, 0)
            .map_err(|e| log_error_errno!(e, "Failed to create {supervisor} subcgroup"))?;
    }

    // As many controllers as possible for the payload.
    let _ = cg_enable(supported, supported, cgroup);
    Ok(())
}

pub fn mount_cgroups(dest: Option<&str>, accept_existing: bool) -> Result {
    let chased = chase(
        "/sys/fs/cgroup",
        dest,
        ChaseFlags::PREFIX_ROOT | ChaseFlags::MKDIR_0755,
    )
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to chase {}/sys/fs/cgroup",
            dest.unwrap_or_default()
        )
    })?;
    let p = chased.path.clone();
    let fd = chased.into_fd()?;

    if !is_mount_point_at(fd.as_fd(), "", 0)
        .map_err(|e| log_error_errno!(e, "Failed to determine if {p} is mounted already"))?
    {
        return mount_cgroupfs(&p);
    }
    if !accept_existing {
        return Err(log_error_synthetic!(
            Errno::EEXIST,
            "Refusing existing cgroupfs mount: {p}"
        ));
    }
    match faccessat(&fd, "cgroup.procs", AccessFlags::F_OK, AtFlags::empty()) {
        Ok(()) => Ok(()),
        Err(Errno::ENOENT) => Err(log_error_synthetic!(
            Errno::EINVAL,
            "{p} is already mounted but not a unified cgroup hierarchy. Refusing."
        )),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to determine if mount point {p} contains the unified cgroup hierarchy"
        )),
    }
}

/// Makes everything read-only but our own control group. Called by the inner child, when
/// /sys/fs/cgroup/ is a mount point.
pub fn bind_mount_cgroup_hierarchy() -> Result {
    let own_cgroup_path = cg_pid_get_path(0)
        .map_err(|e| log_error_errno!(e, "Failed to determine our own cgroup path"))?;
    if path_equal(&own_cgroup_path, "/") {
        return Ok(());
    }

    let p = format!("/sys/fs/cgroup{own_cgroup_path}");
    mount_nofollow_verbose(LOG_ERR, Some(&p), &p, None, MsFlags::MS_BIND, None)?;

    let flags = MsFlags::MS_BIND
        | MsFlags::MS_REMOUNT
        | MsFlags::MS_NOSUID
        | MsFlags::MS_NOEXEC
        | MsFlags::MS_NODEV
        | MsFlags::MS_RDONLY;
    mount_nofollow_verbose(LOG_ERR, None, "/sys/fs/cgroup", None, flags, None)
}
