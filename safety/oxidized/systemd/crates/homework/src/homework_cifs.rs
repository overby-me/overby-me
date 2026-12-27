//! `src/home/homework-cifs.c`: a share on a server.

use std::os::fd::{AsFd, AsRawFd};

use nix::fcntl::{OFlag, open};
use nix::mount::MsFlags;
use nix::sys::stat::Mode;
use nix::unistd::{AccessFlags, access};
use sd_basic::fd_util::fd_cloexec;
use sd_basic::fs_util::{open_mkdir, parse_cifs_service};
use sd_basic::log::LOG_ERR;
use sd_basic::memfd_util::memfd_new_and_seal_string;
use sd_basic::mount_util::mount_nofollow_verbose;
use sd_basic::path_util::path_join;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, exec_path, pidref_safe_fork,
    pidref_wait_for_terminate_and_check,
};
use sd_basic::stat_util::dir_is_empty_at;
use sd_basic::{Errno, Result, log_error_errno, log_info};
use sd_home_shared::{UserBinding, user_record_add_binding};
use sd_shared::log_error_synthetic;
use sd_userdb::{UserRecord, UserRecordLoadFlags as L, UserStorage};

use crate::homework::{
    HOME_RUNTIME_WORK_DIR, HomeSetup, HomeSetupFlags, exit_child, home_populate, home_refresh,
    home_setup, home_sync_and_statfs,
};
use crate::homework_directory::mount_flags;
use crate::homework_mount::{home_move_mount, home_unshare_and_mkdir};
use crate::homework_password_cache::PasswordCache;

fn cifs_options(h: &UserRecord) -> String {
    let mode = h.access_mode();
    let mut options = format!(
        "user={},uid={},forceuid,gid={},forcegid,file_mode=0{mode:3o},dir_mode=0{mode:3o}",
        h.cifs_user_name().unwrap_or("(null)"),
        h.uid,
        h.gid()
    );
    if let Some(domain) = &h.cifs_domain {
        options.push_str(&format!(",domain={domain}"));
    }
    if let Some(extra) = &h.cifs_extra_mount_options {
        options.push_str(&format!(",{extra}"));
    }
    options
}

/// Runs mount(8) with one of the passwords. Returns whether that worked.
fn mount_with_password(what: &str, options: &str, password: &str) -> Result<bool> {
    let passwd_fd = memfd_new_and_seal_string(Some("cifspw"), password)
        .map_err(|e| log_error_errno!(e, "Failed to create data FD for password"))?;

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::LOG
        | ForkFlags::STDOUT_TO_STDERR;
    let pidref = match pidref_safe_fork("(mount)", flags)? {
        ForkResult::Parent(pidref) => pidref,
        ForkResult::Child(_) => {
            if let Err(e) = fd_cloexec(passwd_fd.as_fd(), false) {
                log_error_errno!(e, "Failed to disable CLOEXEC on password FD");
                exit_child(libc::EXIT_FAILURE);
            }
            let argv = [
                "/bin/mount",
                "-n",
                "-t",
                "cifs",
                what,
                HOME_RUNTIME_WORK_DIR,
                "-o",
                options,
            ];
            let argv: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
            let envp: Vec<String> = std::env::vars_os()
                .filter(|(k, _)| k != "PASSWD_FD")
                .filter_map(|(k, v)| Some(format!("{}={}", k.to_str()?, v.to_str()?)))
                .chain([format!("PASSWD_FD={}", passwd_fd.as_raw_fd())])
                .collect();
            let e = exec_path("/bin/mount", &argv, &envp);
            log_error_errno!(e, "Failed to execute mount");
            exit_child(libc::EXIT_FAILURE)
        }
    };
    Ok(
        pidref_wait_for_terminate_and_check(Some("mount"), &pidref, WaitFlags::LOG)?
            == libc::EXIT_SUCCESS,
    )
}

#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
pub fn home_setup_cifs(h: &UserRecord, flags: HomeSetupFlags, setup: &mut HomeSetup) -> Result {
    assert!(
        !setup.undo_mount && setup.root_fd.is_none(),
        "the home is set up already"
    );
    let oflags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    let open_home = |path: &str| {
        open(path, oflags, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open home directory"))
    };

    if flags.contains(HomeSetupFlags::ALREADY_ACTIVATED) {
        setup.root_fd = Some(open_home(h.home_directory())?);
        return Ok(());
    }

    let Some(service) = &h.cifs_service else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "User record lacks CIFS service, refusing."
        ));
    };
    let (chost, cservice, cdir) = parse_cifs_service(service)
        .map_err(|e| log_error_errno!(e, "Failed to parse CIFS service specification"))?;
    let chost_and_service = format!("//{chost}/{cservice}");
    let options = cifs_options(h);

    home_unshare_and_mkdir()?;
    for (i, pw) in h.password.iter().enumerate() {
        if mount_with_password(&chost_and_service, &options, pw)? {
            setup.undo_mount = true;
            break;
        }
        if i + 1 < h.password.len() {
            log_info!(
                "CIFS mount failed with password #{}, trying next password.",
                i + 1
            );
        }
    }
    if !setup.undo_mount {
        return Err(log_error_synthetic!(
            Errno::ENOKEY,
            "Failed to mount home directory, supplied password(s) possibly wrong."
        ));
    }

    let mflags = MsFlags::MS_BIND | MsFlags::MS_REMOUNT | mount_flags(h);
    mount_nofollow_verbose(LOG_ERR, None, HOME_RUNTIME_WORK_DIR, None, mflags, None)?;

    let subdir = cdir
        .as_ref()
        .map(|cdir| path_join(&[HOME_RUNTIME_WORK_DIR, cdir]));
    setup.root_fd = Some(match &subdir {
        Some(j) if flags.contains(HomeSetupFlags::CIFS_MKDIR) => {
            open_mkdir(j, OFlag::O_CLOEXEC, 0o700)
                .map_err(|e| log_error_errno!(e, "Failed to create CIFS subdirectory"))?
        }
        _ => open_home(subdir.as_deref().unwrap_or(HOME_RUNTIME_WORK_DIR))?,
    });
    setup.mount_suffix = cdir;
    Ok(())
}

pub fn home_activate_cifs(
    h: &UserRecord,
    flags: HomeSetupFlags,
    setup: &mut HomeSetup,
    cache: &mut PasswordCache,
) -> Result<UserRecord> {
    let hd = h.home_directory().to_owned();

    let header_home = home_setup(h, HomeSetupFlags::empty(), setup, cache, true)?;
    let (new_home, _) = home_refresh(h, flags, setup, header_home.as_ref(), cache)?;

    setup.root_fd = None;
    home_move_mount(setup.mount_suffix.as_deref(), &hd)?;
    setup.undo_mount = false;
    setup.do_drop_caches = false;

    log_info!("Everything completed.");
    Ok(new_home)
}

pub fn home_create_cifs(h: &UserRecord, setup: &mut HomeSetup) -> Result<UserRecord> {
    if h.cifs_service.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "User record lacks CIFS service, refusing."
        ));
    }
    access("/sbin/mount.cifs", AccessFlags::F_OK).map_err(|e| match e {
        Errno::ENOENT => log_error_synthetic!(Errno::ENOLINK, "/sbin/mount.cifs is missing."),
        _ => log_error_errno!(e, "Unable to detect whether /sbin/mount.cifs exists"),
    })?;

    home_setup_cifs(h, HomeSetupFlags::CIFS_MKDIR, setup)?;
    let empty = dir_is_empty_at(setup.root_fd(), "", false)
        .map_err(|e| log_error_errno!(e, "Failed to detect if CIFS directory is empty"))?;
    if !empty {
        return Err(log_error_synthetic!(
            Errno::ENOTEMPTY,
            "Selected CIFS directory not empty, refusing."
        ));
    }

    home_populate(h, setup.root_fd())?;
    home_sync_and_statfs(setup.root_fd())?;

    let mut new_home = h
        .clone_with(L::LOAD_MASK_SECRET | L::PERMISSIVE)
        .map_err(|e| log_error_errno!(e, "Failed to clone record"))?;
    let binding = UserBinding {
        storage: Some(UserStorage::Cifs),
        uid: h.uid,
        gid: h.uid,
        ..Default::default()
    };
    user_record_add_binding(&mut new_home, &binding)
        .map_err(|e| log_error_errno!(e, "Failed to add binding to record"))?;

    log_info!("Everything completed.");
    Ok(new_home)
}
