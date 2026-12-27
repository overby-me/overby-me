//! systemd-volatile-root: `src/volatile-root/volatile-root.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use nix::mount::{MntFlags, MsFlags, mount};
use nix::sys::stat::Mode;
use nix::unistd::mkdir;
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::devnum_util::device_path_make_major_minor;
use sd_basic::escape::shell_escape;
use sd_basic::log::LOG_ERR;
use sd_basic::mkdir::mkdir_p;
use sd_basic::mount_util::{
    bind_remount_recursive, mount_nofollow_verbose, umount_recursive, umount_verbose,
};
use sd_basic::mountpoint_util::{TMPFS_LIMITS_ROOTFS, path_is_mount_point_full};
use sd_basic::path_util::{path_equal, path_is_absolute};
use sd_basic::stat_util::path_is_temporary_fs;
use sd_basic::volatile_util::{VolatileMode, query_volatile_mode};
use sd_basic::{Errno, Result, log_error_errno, log_full_errno_field, log_info, log_warning_errno};
use sd_dissect::blockdev_util::get_block_device_harder;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};

const VOLATILE_SYSROOT: &str = "/run/systemd/volatile-sysroot";
const VOLATILE_SYSROOT_USR: &str = "/run/systemd/volatile-sysroot/usr";
const OVERLAY_SYSROOT: &str = "/run/systemd/overlay-sysroot";
const OVERLAY_UPPER: &str = "/run/systemd/overlay-sysroot/upper";
const OVERLAY_WORK: &str = "/run/systemd/overlay-sysroot/work";

/// Dropped after what the function mounted there is gone.
struct Rmdir(&'static str);

impl Drop for Rmdir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(self.0);
    }
}

fn mount_rootfs_tmpfs(target: &str) -> Result {
    let options = format!("mode=0755{TMPFS_LIMITS_ROOTFS}");
    mount_nofollow_verbose(
        LOG_ERR,
        Some("tmpfs"),
        target,
        Some("tmpfs"),
        MsFlags::MS_STRICTATIME,
        Some(&options),
    )
}

/// Puts a tmpfs with nothing but the old /usr/ in the place of `path`.
fn replace_with_tmpfs(path: &str, old_usr: &str) -> Result {
    mkdir(VOLATILE_SYSROOT_USR, Mode::from_bits_truncate(0o755))
        .map_err(|e| log_error_errno!(e, "Failed to create /usr directory"))?;
    let bind = MsFlags::MS_BIND | MsFlags::MS_REC;
    mount_nofollow_verbose(
        LOG_ERR,
        Some(old_usr),
        VOLATILE_SYSROOT_USR,
        None,
        bind,
        None,
    )?;
    let rdonly = MsFlags::MS_RDONLY;
    bind_remount_recursive::<&str>(VOLATILE_SYSROOT_USR, rdonly, rdonly, &[])
        .map_err(|e| log_error_errno!(e, "Failed to remount /usr read-only"))?;
    umount_recursive(path, MntFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to unmount {path}"))?;

    let slave = MsFlags::MS_SLAVE | MsFlags::MS_REC;
    if let Err(e) = mount(None::<&str>, "/", None::<&str>, slave, None::<&str>) {
        log_warning_errno!(e, "Failed to remount {path} MS_SLAVE|MS_REC, ignoring");
    }
    mount_nofollow_verbose(
        LOG_ERR,
        Some(VOLATILE_SYSROOT),
        path,
        None,
        MsFlags::MS_MOVE,
        None,
    )
}

fn make_volatile(path: &str) -> Result {
    let old_usr = chase("/usr", Some(path), ChaseFlags::PREFIX_ROOT)
        .map_err(|e| log_error_errno!(e, "/usr not available in old root"))?
        .path;
    mkdir_p(VOLATILE_SYSROOT, 0o700)
        .map_err(|e| log_error_errno!(e, "Couldn't generate volatile sysroot directory"))?;
    let _directory = Rmdir(VOLATILE_SYSROOT);
    mount_rootfs_tmpfs(VOLATILE_SYSROOT)?;
    let r = replace_with_tmpfs(path, &old_usr);
    let _ = umount_recursive(VOLATILE_SYSROOT, MntFlags::empty());
    r
}

fn mount_overlay(path: &str) -> Result {
    for directory in [OVERLAY_UPPER, OVERLAY_WORK] {
        mkdir(directory, Mode::from_bits_truncate(0o755))
            .map_err(|e| log_error_errno!(e, "Failed to create {directory}"))?;
    }
    let options = format!(
        "lowerdir={},upperdir={OVERLAY_UPPER},workdir={OVERLAY_WORK}",
        shell_escape(path, ",:")
    );
    mount_nofollow_verbose(
        LOG_ERR,
        Some("overlay"),
        path,
        Some("overlay"),
        MsFlags::empty(),
        Some(&options),
    )
}

fn make_overlay(path: &str) -> Result {
    mkdir_p(OVERLAY_SYSROOT, 0o700)
        .map_err(|e| log_error_errno!(e, "Couldn't create overlay sysroot directory"))?;
    let _directory = Rmdir(OVERLAY_SYSROOT);
    mount_rootfs_tmpfs(OVERLAY_SYSROOT)?;
    let r = mount_overlay(path);
    let _ = umount_verbose(LOG_ERR, OVERLAY_SYSROOT, MntFlags::UMOUNT_NOFOLLOW);
    r
}

/// Later code may want to know what was replaced here. With an overlay nobody can ask the file system any more.
fn save_block_device(path: &str) -> Result {
    let devt = get_block_device_harder(path)
        .map_err(|e| log_error_errno!(e, "Failed to determine device major/minor of {path}"))?;
    let Some(devt) = devt else {
        return Ok(());
    };
    let dn = device_path_make_major_minor(libc::S_IFBLK, devt)
        .map_err(|e| log_error_errno!(e, "Failed to format device node path"))?;
    let link = "/run/systemd/volatile-root";
    if let Err(e) = std::os::unix::fs::symlink(&dn, link) {
        log_warning_errno!(e, "Failed to create symlink {link}");
    }
    Ok(())
}

fn check_path(path: &str) -> Result {
    let message = if path.is_empty() {
        "Directory name cannot be empty."
    } else if !path_is_absolute(path) {
        "Directory must be specified as absolute path."
    } else if path_equal(path, "/") {
        "Directory cannot be the root directory."
    } else {
        return Ok(());
    };
    Err(log_error_synthetic!(Errno::EINVAL, "{message}"))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() takes a function of this type"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    if argv.len() > 3 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Too many arguments. Expected directory and mode."
        ));
    }
    let argument = |i: usize| argv.get(i).map(|a| a.to_string_lossy());

    let queried = query_volatile_mode().map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine volatile mode from kernel command line"
        )
    })?;
    // The argument only counts if the kernel command line says nothing.
    let mode = match (queried, argument(1)) {
        (Some(mode), _) => mode,
        (None, None) => VolatileMode::No,
        (None, Some(s)) => VolatileMode::parse(&s).ok_or_else(|| {
            log_full_errno_field!(LOG_ERR, Errno::EINVAL, "Couldn't parse volatile mode: {s}")
        })?,
    };
    let path = argument(2);
    if let Some(path) = &path {
        check_path(path)?;
    }
    let path = path.as_deref().unwrap_or("/sysroot");

    if !matches!(mode, VolatileMode::Yes | VolatileMode::Overlay) {
        return Ok(0);
    }

    if !path_is_mount_point_full(path, None, libc::AT_SYMLINK_FOLLOW)
        .map_err(|e| log_error_errno!(e, "Couldn't determine whether {path} is a mount point"))?
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "{path} is not a mount point."
        ));
    }
    if path_is_temporary_fs(path).map_err(|e| {
        log_error_errno!(
            e,
            "Couldn't determine whether {path} is a temporary file system"
        )
    })? {
        log_info!("{path} already is a temporary file system.");
        return Ok(0);
    }

    save_block_device(path)?;
    if mode == VolatileMode::Yes {
        make_volatile(path)?;
    } else {
        make_overlay(path)?;
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
