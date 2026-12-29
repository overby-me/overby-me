//! systemd-user-runtime-dir: `src/login/user-runtime-dir.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

use std::ffi::OsString;
use std::fs::File;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::process::ExitCode;

use libc::{gid_t, uid_t};
use nix::mount::{MntFlags, MsFlags, umount2};
use sd_basic::errno::{errno_is_not_supported, errno_is_privilege, errno_of};
use sd_basic::filesystems::TMPFS_MAGIC;
use sd_basic::fs_util::chmod_and_chown;
use sd_basic::label_util::{LabelFixFlags, label_fix, mac_init};
use sd_basic::limits_util::physical_memory_scale;
use sd_basic::log::LOG_DEBUG;
use sd_basic::mkdir::{MkdirFlags, mkdir_label, mkdir_safe_label};
use sd_basic::mount_util::mount_nofollow_verbose;
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::quota_util::{QIF_DQBLKSIZE, qcmd};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::smack_util::mac_smack_use;
use sd_basic::user_util::{
    UserCredsFlags, get_user_creds_uid, gid_is_valid, parse_uid, strerror_user, uid_is_valid,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_error_errno_field,
    log_info, log_warning_errno,
};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::{BUS_LOGIN_MGR, bus_get_property_value};
use sd_shared::format_table::format_bytes;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_userdb::{UserDBFlags, UserRecord, userdb_by_name};

/// The size and the number of inodes logind wants.
fn acquire_runtime_dir_properties() -> Result<(u64, u64)> {
    let bus =
        Bus::open_system().map_err(|e| log_error_errno!(e, "Failed to connect to system bus"))?;
    let property = |name, what| {
        bus_get_property_value::<u64>(&bus, &BUS_LOGIN_MGR, name).map_err(|e| {
            sd_basic::log_warning!(
                "Failed to acquire {what}, ignoring: {}",
                e.bus_error_message()
            );
        })
    };
    let size = property("RuntimeDirectorySize", "runtime directory size")
        .unwrap_or_else(|()| physical_memory_scale(10, 100));
    let inodes = property(
        "RuntimeDirectoryInodesMax",
        "number of inodes for runtime directory",
    )
    .unwrap_or_else(|()| size.div_ceil(4096));
    Ok((size, inodes))
}

fn mount_tmpfs(runtime_path: &str, uid: uid_t, gid: gid_t, size: u64, inodes: u64) -> Result {
    let smack = if mac_smack_use() {
        ",smackfsroot=*"
    } else {
        ""
    };
    let options = format!("mode=0700,uid={uid},gid={gid},size={size},nr_inodes={inodes}{smack}");
    let flags = MsFlags::MS_NODEV | MsFlags::MS_NOSUID;
    let r = mount_nofollow_verbose(
        LOG_DEBUG,
        Some("tmpfs"),
        runtime_path,
        Some("tmpfs"),
        flags,
        Some(&options),
    );
    match r {
        Ok(()) => Ok(()),
        Err(e) if errno_is_privilege(e) => {
            log_debug_errno!(
                e,
                "Failed to mount per-user tmpfs directory {runtime_path}.\nAssuming containerized execution, ignoring"
            );
            chmod_and_chown(runtime_path, 0o700, uid, gid)
                .map(drop)
                .map_err(|e| {
                    log_error_errno!(
                        e,
                        "Failed to change ownership and mode of \"{runtime_path}\""
                    )
                })
        }
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to mount per-user tmpfs directory {runtime_path}"
        )),
    }
}

fn user_mkdir_runtime_path(
    runtime_path: &str,
    uid: uid_t,
    gid: gid_t,
    size: u64,
    inodes: u64,
) -> Result {
    mkdir_safe_label("/run/user", 0o755, 0, 0, MkdirFlags::WARN_MODE)
        .map_err(|e| log_error_errno!(e, "Failed to create /run/user"))?;

    if path_is_mount_point(runtime_path) == Ok(true) {
        log_debug!("{runtime_path} is already a mount point");
        return Ok(());
    }

    match mkdir_label(runtime_path, 0o700) {
        Ok(()) | Err(Errno::EEXIST) => (),
        Err(e) => return Err(log_error_errno!(e, "Failed to create {runtime_path}")),
    }
    mount_tmpfs(runtime_path, uid, gid, size, inodes).inspect_err(|_| {
        let _ = std::fs::remove_dir(runtime_path);
    })?;
    if let Err(e) = label_fix(runtime_path, LabelFixFlags::empty()) {
        log_warning_errno!(e, "Failed to fix label of \"{runtime_path}\", ignoring");
    }
    Ok(())
}

fn user_name(ur: &UserRecord) -> &str {
    ur.user_name.as_deref().unwrap_or("(null)")
}

fn do_mount(ur: &UserRecord) -> Result {
    let (uid, gid) = (ur.uid, ur.gid());
    if !uid_is_valid(uid) || !gid_is_valid(gid) {
        return Err(log_error_synthetic!(
            Errno::ENOMSG,
            "User '{}' lacks UID or GID, refusing.",
            user_name(ur)
        ));
    }
    let (size, inodes) = acquire_runtime_dir_properties()?;
    let runtime_path = format!("/run/user/{uid}");
    log_debug!("Will mount {runtime_path} owned by {uid}:{gid}");
    user_mkdir_runtime_path(&runtime_path, uid, gid, size, inodes)
}

fn user_remove_runtime_path(runtime_path: &str) -> Result {
    if let Err(e) = rm_rf(runtime_path, RemoveFlags::empty()) {
        log_debug_errno!(
            e,
            "Failed to remove runtime directory {runtime_path} (before unmounting), ignoring"
        );
    }
    // It is not mounted if we were not allowed to.
    match umount2(runtime_path, MntFlags::MNT_DETACH) {
        Ok(()) | Err(Errno::EINVAL | Errno::ENOENT) => (),
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to unmount user runtime directory {runtime_path}, ignoring"
            );
        }
    }
    match rm_rf(runtime_path, RemoveFlags::ROOT) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to remove runtime directory {runtime_path} (after unmounting)"
        )),
    }
}

fn do_umount(user: &str) -> Result {
    // The user may not exist anymore, which does not matter if we have the UID.
    let uid = parse_uid(user).or_else(|_| {
        get_user_creds_uid(user, UserCredsFlags::empty())
            .map(|(_, uid)| uid)
            .map_err(|e| match e {
                Errno::ESRCH => log_error_synthetic!(e, "No such user \"{user}\""),
                Errno::ENOMSG => log_error_synthetic!(
                    e,
                    "UID \"{user}\" is invalid or has an invalid main group"
                ),
                e => log_error_errno!(e, "Failed to look up user \"{user}\""),
            })
    })?;
    let runtime_path = format!("/run/user/{uid}");
    log_debug!("Will remove {runtime_path}");
    user_remove_runtime_path(&runtime_path)
}

/// Without the detour of `sd_basic::quota_util` for file systems on block devices.
fn quotactl_fd(fd: BorrowedFd, cmd: i32, uid: uid_t, req: &mut libc::dqblk) -> Result {
    let req: *mut libc::dqblk = req;
    // SAFETY: `req` points to a dqblk, which is what both commands take.
    let r = unsafe {
        libc::syscall(
            libc::SYS_quotactl_fd,
            fd.as_raw_fd(),
            qcmd(cmd, libc::USRQUOTA),
            uid,
            req,
        )
    };
    Errno::result(r).map(drop)
}

/// The limit in blocks, from an absolute one and one relative to the size of the file system.
#[expect(
    clippy::cast_precision_loss,
    reason = "C calculates in doubles as well, other limits would differ from its"
)]
fn quota_blocks(fs_size: u64, limit: u64, scale: u32) -> u64 {
    let v = match scale {
        0 => 0,
        u32::MAX => u64::MAX,
        _ => (fs_size as f64 * f64::from(scale) / f64::from(u32::MAX)) as u64,
    };
    v.min(limit) / QIF_DQBLKSIZE
}

/// Sets the quota of one tmpfs. `processed` has the file systems that were seen already.
fn apply_tmpfs_quota_one(p: &str, uid: uid_t, limit: u64, scale: u32, processed: &mut Vec<u64>) {
    let fd = match File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(p)
    {
        Ok(fd) => fd,
        Err(e) => {
            log_warning_errno!(
                errno_of(&e),
                "Failed to open '{p}' in order to set quota, ignoring"
            );
            return;
        }
    };
    let dev = match fd.metadata() {
        Ok(st) => st.dev(),
        Err(e) => {
            log_warning_errno!(
                errno_of(&e),
                "Failed to stat '{p}' in order to set quota, ignoring"
            );
            return;
        }
    };
    // /tmp and /var/tmp may be the same one, by a bind mount or a symlink. Even if this fails there is no point in
    // trying it twice.
    if processed.contains(&dev) {
        log_debug!("Not setting quota on '{p}', since already processed.");
        return;
    }
    processed.push(dev);

    let sfs = match nix::sys::statfs::fstatfs(&fd) {
        Ok(sfs) => sfs,
        Err(e) => {
            log_warning_errno!(e, "Failed to statfs '{p}' in order to set quota, ignoring");
            return;
        }
    };
    if sfs.filesystem_type().0 != TMPFS_MAGIC {
        log_debug!("Not setting quota on '{p}', since not tmpfs.");
        return;
    }

    let fd = std::os::fd::AsFd::as_fd(&fd);
    // SAFETY: all zeroes is a valid dqblk, and what stands for "no quota".
    let mut req: libc::dqblk = unsafe { std::mem::zeroed() };
    match quotactl_fd(fd, libc::Q_GETQUOTA, uid, &mut req) {
        Ok(()) | Err(Errno::ESRCH) => (),
        Err(e) if errno_is_not_supported(e) => {
            log_debug_errno!(e, "No UID quota support on {p}, not setting quota");
            return;
        }
        Err(e) if errno_is_privilege(e) => {
            log_debug_errno!(
                e,
                "Lacking privileges to query UID quota on {p}, not setting quota"
            );
            return;
        }
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to query disk quota on {p} for UID {uid}, ignoring"
            );
            return;
        }
    }

    let v = quota_blocks(sfs.blocks() * sfs.block_size() as u64, limit, scale);
    if req.dqb_valid & libc::QIF_BLIMITS != 0 && v == req.dqb_bhardlimit {
        log_debug!(
            "Configured quota on '{p}' already matches the intended setting, not updating quota."
        );
        return;
    }
    req.dqb_valid = libc::QIF_BLIMITS;
    req.dqb_bsoftlimit = v;
    req.dqb_bhardlimit = v;

    let bytes = format_bytes(v * QIF_DQBLKSIZE).unwrap_or_else(|| "(null)".into());
    match quotactl_fd(fd, libc::Q_SETQUOTA, uid, &mut req) {
        Ok(()) => log_info!("Successfully configured disk quota for UID {uid} on {p} to {bytes}"),
        Err(e @ Errno::ESRCH) => {
            log_debug_errno!(
                e,
                "Not setting UID quota on {p} since UID quota is not supported"
            );
        }
        Err(e) if errno_is_privilege(e) => {
            log_debug_errno!(e, "Lacking privileges to set UID quota on {p}, skipping");
        }
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to set disk quota limit to {bytes} on {p} for UID {uid}, ignoring"
            );
        }
    }
}

fn apply_tmpfs_quota(paths: &[&str], uid: uid_t, limit: u64, scale: u32) {
    let mut processed = Vec::new();
    for p in paths {
        if limit == u64::MAX && scale == u32::MAX {
            log_debug!("No disk quota on '{p}' is requested.");
            continue;
        }
        apply_tmpfs_quota_one(p, uid, limit, scale, &mut processed);
    }
}

fn do_tmpfs_quota(ur: &UserRecord) -> Result {
    if ur.is_root() {
        log_debug!("Not applying tmpfs quota to root user.");
        return Ok(());
    }
    if !uid_is_valid(ur.uid) {
        return Err(log_error_synthetic!(
            Errno::ENOMSG,
            "User '{}' lacks UID, refusing.",
            user_name(ur)
        ));
    }
    apply_tmpfs_quota(
        &["/tmp", "/var/tmp"],
        ur.uid,
        ur.tmp_limit.limit,
        ur.tmp_limit_scale(),
    );
    apply_tmpfs_quota(
        &["/dev/shm"],
        ur.uid,
        ur.dev_shm_limit.limit,
        ur.dev_shm_limit_scale(),
    );
    Ok(())
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let argv: Vec<String> = argv
        .into_iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let [_, verb, user] = argv.as_slice() else {
        log_error!("This program takes two arguments.");
        return Err(Errno::EINVAL);
    };
    if !matches!(verb.as_str(), "start" | "stop") {
        log_error!("First argument must be either \"start\" or \"stop\".");
        return Err(Errno::EINVAL);
    }

    // SAFETY: only sets the mask.
    unsafe { libc::umask(0o022) };
    mac_init()?;

    if verb == "stop" {
        return do_umount(user).map(|()| 0);
    }
    let ur = userdb_by_name(
        user,
        None,
        UserDBFlags::PARSE_NUMERIC | UserDBFlags::SUPPRESS_SHADOW,
    )
    .inspect_err(|e| {
        log_error_errno_field!(e, "Failed to resolve user '{user}': {}", strerror_user(*e));
    })?;
    // The quota is set even if the directory could not be mounted. The first error counts.
    let mounted = do_mount(&ur);
    let quota = do_tmpfs_quota(&ur);
    mounted.and(quota).map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_is_the_smaller_of_both_limits() {
        const G: u64 = 1 << 30;
        assert_eq!(quota_blocks(G, u64::MAX, u32::MAX), u64::MAX / 1024);
        assert_eq!(quota_blocks(G, u64::MAX, 0), 0);
        assert_eq!(quota_blocks(G, G / 4, u32::MAX), G / 4 / 1024);
        assert_eq!(quota_blocks(G, G / 4, u32::MAX / 2), G / 4 / 1024);
        assert_eq!(quota_blocks(G, G, u32::MAX / 2), G / 2 / 1024 - 1);
    }
}
