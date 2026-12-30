//! The process that becomes process 1 of the container, forked off by the outer child.

use std::convert::Infallible;
use std::ffi::{CStr, CString};
use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::OFlag;
use nix::mount::MsFlags;
use nix::sched::{CloneFlags, unshare};
use nix::unistd::{chdir, execve, execvpe, getuid, setsid};
use sd_basic::ansi_color::terminal_is_dumb;
use sd_basic::architecture::{ARCHITECTURE_SECONDARY, native_architecture};
use sd_basic::barrier::Barrier;
use sd_basic::env_util::{getenv, strv_env_assign, strv_env_get, strv_env_merge};
use sd_basic::fdset::FdSet;
use sd_basic::log::{LOG_ERR, log_close, log_set_open_when_needed, log_settle_target};
use sd_basic::loopback_setup::loopback_setup;
use sd_basic::mount_util::mount_follow_verbose;
use sd_basic::namespace_util::{NamespaceType, namespace_open_by_type};
use sd_basic::path_util::DEFAULT_PATH_COMPAT;
use sd_basic::pidfd_util::pidfd_get_inode_id_self_cached;
use sd_basic::process_util::{
    PER_LINUX32, PERSONALITY_INVALID, prctl_safe, proc_set_nnp, safe_personality,
    set_oom_score_adjust,
};
use sd_basic::rlimit_util::{rlimit_to_string, setrlimit_closest_all};
use sd_basic::seccomp_util::{is_seccomp_available, seccomp_suppress_sync};
use sd_basic::selinux::setexeccon;
use sd_basic::selinux_util::mac_selinux_use;
use sd_basic::socket_util::send_one_fd;
use sd_basic::sysctl_util::sysctl_write;
use sd_basic::terminal_util::openpt_allocate;
use sd_basic::user_util::{DEFAULT_USER_SHELL, gid_is_valid, reset_uid_gid, uid_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_notice,
    log_warning_errno,
};
use sd_shared::log_error_synthetic;

use super::options::Args;
use super::setup::{
    drop_capabilities, setup_boot_id, setup_dev_console, setup_hostname, setup_kmsg,
    setup_stdio_as_dev_console,
};
use crate::nspawn_cgroup::{bind_mount_cgroup_hierarchy, mount_cgroups};
use crate::nspawn_expose_ports::expose_port_send_rtnl;
use crate::nspawn_mount::{MountSettingsMask, mount_all, mount_custom, mount_sysfs};
use crate::nspawn_seccomp::setup_seccomp;
use crate::nspawn_settings::{ConsoleMode, StartMode, UserNamespaceMode};
use crate::nspawn_setuid::{change_uid_gid, change_uid_gid_raw};
use crate::nspawn_stub_pid1::stub_pid1;

/// Where the container finds the socket for sd_notify().
pub const NSPAWN_NOTIFY_SOCKET_PATH: &str = "/run/host/notify";

const SYSTEMD_NSPAWN_LOCALE: &str = "C.UTF-8";

fn effective_clone_ns_flags(args: &Args) -> i32 {
    let mut flags = args.clone_ns_flags;
    if args.private_network {
        flags |= libc::CLONE_NEWNET;
    }
    if args.use_cgns {
        flags |= libc::CLONE_NEWCGROUP;
    }
    if args.userns_mode != UserNamespaceMode::No {
        flags |= libc::CLONE_NEWUSER;
    }
    flags
}

/// Like runc's sysctl(): a dot at the end is for everything below.
const SAFE_SYSCTL: [(&str, i32); 11] = [
    ("kernel.hostname", libc::CLONE_NEWUTS),
    ("kernel.domainname", libc::CLONE_NEWUTS),
    ("kernel.msgmax", libc::CLONE_NEWIPC),
    ("kernel.msgmnb", libc::CLONE_NEWIPC),
    ("kernel.msgmni", libc::CLONE_NEWIPC),
    ("kernel.sem", libc::CLONE_NEWIPC),
    ("kernel.shmall", libc::CLONE_NEWIPC),
    ("kernel.shmmax", libc::CLONE_NEWIPC),
    ("kernel.shmmni", libc::CLONE_NEWIPC),
    ("fs.mqueue.", libc::CLONE_NEWIPC),
    ("net.", libc::CLONE_NEWNET),
];

fn sysctl_is_safe(k: &str, flags: i32) -> bool {
    SAFE_SYSCTL.iter().any(|(key, clone_flag)| {
        flags & clone_flag != 0
            && if key.ends_with('.') {
                k.starts_with(key)
            } else {
                k == *key
            }
    })
}

fn patch_sysctl(args: &Args) -> Result {
    let flags = effective_clone_ns_flags(args);

    // The default of sysctl.d/50-default.conf, as far as the groups are mapped.
    let both = libc::CLONE_NEWUSER | libc::CLONE_NEWNET;
    if flags & both == both && args.network_namespace_path.is_none() {
        let range = format!("0 {}", (args.uid_range - 1).min(i32::MAX as u32));
        if let Err(e) = sysctl_write("net/ipv4/ping_group_range", &range) {
            log_warning_errno!(
                e,
                "Failed to set sysctl 'net.ipv4.ping_group_range', ignoring"
            );
        }
    }

    for [k, v] in args.sysctl.as_chunks().0 {
        if !sysctl_is_safe(k, flags) {
            return Err(log_error_synthetic!(
                Errno::EPERM,
                "Refusing to write to sysctl '{k}', as it is not safe in the selected namespaces."
            ));
        }
        sysctl_write(k, v).map_err(|e| log_error_errno!(e, "Failed to write sysctl '{k}'"))?;
    }
    Ok(())
}

fn parent_died() -> Errno {
    log_error_synthetic!(Errno::ESRCH, "Parent died too early")
}

fn apply_personality(args: &Args) -> Result {
    let set = |p| {
        safe_personality(p)
            .map(drop)
            .map_err(|e| log_error_errno!(e, "personality() failed"))
    };
    if args.personality != PERSONALITY_INVALID {
        return set(args.personality);
    }
    match args.architecture {
        Some(a) if Some(a) == ARCHITECTURE_SECONDARY => set(PER_LINUX32),
        Some(a) if !args.quiet && a != native_architecture() => {
            log_notice!(
                "Selected architecture '{a}' not supported natively on the local CPU, assuming invocation with qemu \
                 userspace emulator (or equivalent) in effect."
            );
            Ok(())
        }
        _ => Ok(()),
    }
}

fn install_seccomp(args: &Args) -> Result {
    if let Some(seccomp) = &args.seccomp {
        if is_seccomp_available() {
            match seccomp.load() {
                Ok(()) => {}
                Err(e @ (Errno::EPERM | Errno::EACCES | Errno::ENOMEM | Errno::EFAULT)) => {
                    return Err(log_error_errno!(e, "Failed to install seccomp filter"));
                }
                Err(e) => {
                    log_debug_errno!(e, "Failed to install seccomp filter");
                }
            }
        }
    } else {
        setup_seccomp(
            args.caps_retain,
            &args.syscall_allow_list,
            &args.syscall_deny_list,
            args.restrict_address_families.as_ref(),
            args.restrict_address_families_is_allowlist,
        )?;
    }

    if args.suppress_sync
        && let Err(e) = seccomp_suppress_sync()
    {
        log_debug_errno!(
            e,
            "Failed to install sync() suppression seccomp filter, ignoring"
        );
    }
    Ok(())
}

/// What the payload gets, without the `LISTEN_*` variables that name its process.
fn build_environment(
    args: &Args,
    home: Option<&str>,
    fds: &FdSet,
    fdnames: &[String],
    os_release_pairs: &[String],
) -> Result<Vec<String>> {
    let mut envp = vec![format!("PATH={DEFAULT_PATH_COMPAT}")];

    // LXC sets container=lxc, this follows that scheme.
    envp.push(format!("container={}", args.container_service_name));

    if args.console_mode != Some(ConsoleMode::Pipe) && !terminal_is_dumb() {
        for v in ["TERM", "COLORTERM", "NO_COLOR"] {
            envp.extend(getenv(v).map(|value| format!("{v}={value}")));
        }
    } else {
        envp.push("TERM=dumb".to_string());
    }

    let is_root = !uid_is_valid(args.uid) || args.uid == 0;
    if home.is_some() || is_root {
        envp.push(format!("HOME={}", home.unwrap_or("/root")));
    }
    if args.user.is_some() || is_root {
        let user = args.user.as_deref().unwrap_or("root");
        envp.push(format!("USER={user}"));
        envp.push(format!("LOGNAME={user}"));
    }

    envp.push(format!("container_uuid={}", args.uuid.to_uuid_string()));

    if !fds.is_empty() {
        fds.cloexec(false).inspect_err(|e| {
            log_error_errno_field!(e, "Failed to unset O_CLOEXEC for file descriptors.");
        })?;
        envp.push(format!("LISTEN_FDS={}", fds.len()));
        if !fdnames.is_empty() {
            envp.push(format!("LISTEN_FDNAMES={}", fdnames.join(":")));
        }
    }
    envp.push(format!("NOTIFY_SOCKET={NSPAWN_NOTIFY_SOCKET_PATH}"));

    if !args.credentials.credentials.is_empty() {
        envp.push("CREDENTIALS_DIRECTORY=/run/host/credentials".to_string());
    }
    if args.start_mode != StartMode::Boot {
        envp.push(format!("LANG={SYSTEMD_NSPAWN_LOCALE}"));
    }

    Ok(strv_env_merge(&[&envp, os_release_pairs, &args.setenv]))
}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_has_nul| Errno::EINVAL)
}

/// Runs the payload. Returns what could not be executed and why.
fn exec_payload(args: &Args, home: Option<&str>, env_use: &[String]) -> Result<(String, Errno)> {
    let env = env_use
        .iter()
        .map(|e| cstring(e))
        .collect::<Result<Vec<_>>>()?;
    let parameters = args
        .parameters
        .iter()
        .map(|e| cstring(e))
        .collect::<Result<Vec<_>>>()?;
    let mut error = Errno::ENOENT;

    if args.start_mode == StartMode::Boot {
        for init in [
            c"/usr/lib/systemd/systemd",
            c"/lib/systemd/systemd",
            c"/sbin/init",
        ] {
            let argv: Vec<&CStr> = std::iter::once(init)
                .chain(parameters.iter().map(|p| p.as_c_str()))
                .collect();
            let Err(e) = execve(init, &argv, &env);
            error = e;
        }
        return Ok((
            "/usr/lib/systemd/systemd, /lib/systemd/systemd, /sbin/init".to_string(),
            error,
        ));
    }

    if let Some(target) = parameters.first() {
        // What the user set decides where to look.
        if let Some(path) = strv_env_get(env_use, "PATH") {
            // SAFETY: there is only this thread.
            unsafe { std::env::set_var("PATH", path) };
        }
        let Err(e) = execvpe(target, &parameters, &env);
        error = e;
        return Ok((args.parameters[0].clone(), error));
    }

    if args.chdir.is_none() {
        // Otherwise it is /, as is expected.
        let _ = chdir(home.unwrap_or("/root"));
    }
    let shell = cstring(DEFAULT_USER_SHELL)?;
    for (path, name) in [
        (shell.as_c_str(), c"-bash"),
        (c"/bin/bash", c"-bash"),
        (c"/bin/sh", c"-sh"),
    ] {
        let Err(e) = execve(path, &[name], &env);
        error = e;
    }
    Ok((format!("{DEFAULT_USER_SHELL}, /bin/bash, /bin/sh"), error))
}

/// For the program that this process turns into.
fn set_selinux_context(args: &Args) -> Result {
    let context = args.selinux_context.as_deref();
    let Some(context) = context.filter(|_| mac_selinux_use()) else {
        return Ok(());
    };
    setexeccon(context).map_err(|e| log_error_errno!(e, "setexeccon(\"{context}\") failed"))
}

/// Never returns if everything works. At this point we have mount, PID, UTS, IPC and user namespaces of
/// our own. There are two mount namespaces so that the one here is owned by the user namespace of the
/// container, that of the outer child by the one of the host.
///
/// There is no network namespace yet, we get that ourselves.
pub fn inner_child(
    args: &Args,
    barrier: &mut Barrier,
    socket: BorrowedFd,
    fds: &FdSet,
    fdnames: &[String],
    os_release_pairs: &[String],
) -> Result<Infallible> {
    log_debug!("Inner child is initializing.");

    if args.userns_mode != UserNamespaceMode::No {
        // The parent can write the UID map now.
        barrier.place(); // #1
        if !barrier.place_and_sync() {
            // #2
            return Err(parent_died());
        }

        reset_uid_gid().map_err(|e| log_error_errno!(e, "Couldn't become new root"))?;

        // In the new user namespace all shared mounts became slaves. This makes new peer groups, it
        // does not connect them to the old ones.
        mount_follow_verbose(
            LOG_ERR,
            None,
            "/",
            None,
            MsFlags::MS_SHARED | MsFlags::MS_REC,
            None,
        )?;
    }

    let mount_settings = args.mount_settings | MountSettingsMask::IN_USERNS;
    mount_all(
        None,
        mount_settings,
        args.uid_shift,
        args.selinux_apifs_context.as_deref(),
    )?;

    if args.network_namespace_path.is_none() && args.private_network {
        if args.userns_mode != UserNamespaceMode::Managed {
            unshare(CloneFlags::CLONE_NEWNET)
                .map_err(|e| log_error_errno!(e, "Failed to unshare network namespace"))?;
        }
        let netns_fd = namespace_open_by_type(NamespaceType::Net)
            .map_err(|e| log_error_errno!(e, "Failed to open newly allocate network namespace"))?;
        send_one_fd(socket, netns_fd.as_fd(), 0)
            .map_err(|e| log_error_errno!(e, "Failed to send network namespace to supervisor"))?;

        // The parent can set up the interfaces now.
        barrier.place(); // #3
    }

    if args.userns_mode != UserNamespaceMode::Managed {
        mount_sysfs("", mount_settings)?;
    }

    // Our control group has to be the right one before it is mounted.
    if !barrier.place_and_sync() {
        // #4
        return Err(parent_died());
    }

    if args.use_cgns {
        unshare(CloneFlags::CLONE_NEWCGROUP)
            .map_err(|e| log_error_errno!(e, "Failed to unshare cgroup namespace"))?;
        mount_cgroups(None, false)?;
    } else {
        bind_mount_cgroup_hierarchy()?;
    }

    setup_boot_id()?;
    setup_kmsg(socket)?;
    mount_custom(
        "/",
        &args.custom_mounts,
        0,
        0,
        args.selinux_apifs_context.as_deref(),
        MountSettingsMask::NON_ROOT_ONLY | MountSettingsMask::IN_USERNS,
    )?;

    setsid().map_err(|e| log_error_errno!(e, "setsid() failed"))?;

    if args.private_network {
        let _ = loopback_setup();
    }
    if !args.expose_ports.is_empty() {
        expose_port_send_rtnl(socket)?;
    }

    let pipe = args.console_mode == Some(ConsoleMode::Pipe);
    if !pipe {
        let (master, console) = openpt_allocate(OFlag::O_RDWR | OFlag::O_NONBLOCK)
            .map_err(|e| log_error_errno!(e, "Failed to allocate a pty"))?;
        setup_dev_console(&console)
            .map_err(|e| log_error_errno!(e, "Failed to set up /dev/console"))?;
        send_one_fd(socket, master.as_fd(), 0)
            .map_err(|e| log_error_errno!(e, "Failed to send master fd"))?;
        drop(master);
        setup_stdio_as_dev_console()?;
    }

    patch_sysctl(args)?;

    if let Some(oa) = args.oom_score_adjust {
        set_oom_score_adjust(oa).map_err(|e| log_error_errno!(e, "Failed to adjust OOM score"))?;
    }

    if args.cpu_set.is_set() {
        let words = args.cpu_set.words();
        // SAFETY: the size is that of the array.
        Errno::result(unsafe {
            libc::sched_setaffinity(0, size_of_val(words), words.as_ptr().cast())
        })
        .map_err(|e| log_error_errno!(e, "Failed to set CPU affinity"))?;
    }

    let _ = setup_hostname(args);
    apply_personality(args)?;

    setrlimit_closest_all(&args.rlimit).map_err(|(e, which_failed)| {
        let name = rlimit_to_string(which_failed).unwrap_or_default();
        log_error_errno!(e, "Failed to apply resource limit RLIMIT_{name}")
    })?;

    install_seccomp(args)?;

    set_selinux_context(args)?;

    // The capabilities have to survive the change of the user, we drop them ourselves afterwards.
    prctl_safe(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to set PR_SET_KEEPCAPS"))?;

    let home = if uid_is_valid(args.uid) || gid_is_valid(args.gid) {
        change_uid_gid_raw(args.uid, args.gid, &args.supplementary_gids, !pipe)?;
        None
    } else {
        change_uid_gid(args.user.as_deref(), !pipe)?
    };
    let home = home.as_deref();

    drop_capabilities(args, getuid().as_raw())
        .map_err(|e| log_error_errno!(e, "Dropping capabilities failed"))?;

    if args.no_new_privileges {
        proc_set_nnp().map_err(|e| log_error_errno!(e, "Failed to disable new privileges"))?;
    }

    let mut env_use = build_environment(args, home, fds, fdnames, os_release_pairs)?;

    // The parent has to know that we are ready, and be ready itself.
    if !barrier.place_and_sync() {
        // #5
        return Err(parent_died());
    }

    // Only here, when all namespaces are in effect, a path surely means what it means in the container.
    if let Some(dir) = &args.chdir {
        chdir(dir.as_str()).map_err(|e| {
            log_error_errno!(e, "Failed to change to specified working directory {dir}")
        })?;
    }

    if args.start_mode == StartMode::Pid2 {
        stub_pid1(args.uuid)?;
    }

    // Now it is known which process executes the payload. $LISTEN_PIDFDID would be about another process
    // than a $LISTEN_PID that the user has set.
    if !fds.is_empty() && strv_env_get(&args.setenv, "LISTEN_PID").is_none() {
        strv_env_assign(
            &mut env_use,
            "LISTEN_PID",
            Some(&std::process::id().to_string()),
        )
        .map_err(|e| log_error_errno!(e, "Failed to set $LISTEN_PID"))?;
        if strv_env_get(&args.setenv, "LISTEN_PIDFDID").is_none()
            && let Ok(id) = pidfd_get_inode_id_self_cached()
        {
            strv_env_assign(&mut env_use, "LISTEN_PIDFDID", Some(&id.to_string()))
                .map_err(|e| log_error_errno!(e, "Failed to set $LISTEN_PIDFDID"))?;
        }
    }

    if !pipe {
        // Nobody was controlled by our terminal so far.
        // SAFETY: the argument is an integer.
        Errno::result(unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0) })
            .map_err(|e| log_error_errno!(e, "Failed to acquire controlling TTY"))?;
    }

    log_debug!("Inner child finished, invoking payload.");

    // All descriptors are closed below, among them those of the locks and the barrier. The log is
    // opened again if it is needed.
    log_close();
    log_set_open_when_needed(true);
    log_settle_target();
    // SAFETY: we execute the payload, or exit right away.
    let _ = unsafe { fds.close_others() };

    if let Ok((exec_target, e)) = exec_payload(args, home, &env_use) {
        log_error_errno!(e, "execv({exec_target}) failed");
    }
    // Returning would close descriptors that do not exist anymore.
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(libc::EXIT_FAILURE) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysctls_need_their_namespace() {
        assert!(sysctl_is_safe("net.ipv4.ip_forward", libc::CLONE_NEWNET));
        assert!(!sysctl_is_safe("net.ipv4.ip_forward", libc::CLONE_NEWIPC));
        assert!(sysctl_is_safe("kernel.hostname", libc::CLONE_NEWUTS));
        assert!(!sysctl_is_safe("kernel.hostnamefoo", libc::CLONE_NEWUTS));
        assert!(!sysctl_is_safe("vm.swappiness", !0));
    }
}
