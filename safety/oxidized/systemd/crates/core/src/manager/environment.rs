//! The environment of what we start, and the generators.

use nix::mount::MsFlags;
use sd_basic::architecture::uname_architecture;
use sd_basic::confidential_virt::{ConfidentialVirtualization, detect_confidential_virtualization};
use sd_basic::constants::DEFAULT_TIMEOUT_USEC;
use sd_basic::env_util::{
    strv_env_assign, strv_env_delete, strv_env_merge, strv_env_replace, strv_env_unset_many,
};
use sd_basic::errno::errno_is_privilege;
use sd_basic::exec_util::{ExecDirFlags, GatherEnvironment, execute_directories};
use sd_basic::initrd_util::in_initrd;
use sd_basic::locale_setup::locale_setup;
use sd_basic::mount_util::bind_remount_recursive;
use sd_basic::path_lookup::{env_generator_binary_paths, generator_binary_paths};
use sd_basic::path_util::{default_path, default_user_path};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use sd_basic::stat_util::is_dir;
use sd_basic::string_util::one_zero;
use sd_basic::umask_util::UmaskGuard;
use sd_basic::virt::{Virtualization, detect_virtualization};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_warning_errno};

use super::{Manager, ManagerTestRunFlags};
use crate::generator_setup::{lookup_paths_mkdir_generator, lookup_paths_trim_generator};

/// Variables through which we talk to our children, or that are about ourselves.
const PRIVATE_VARIABLES: [&str; 40] = [
    "CACHE_DIRECTORY",
    "CONFIGURATION_DIRECTORY",
    "CPU_PRESSURE_WATCH",
    "CPU_PRESSURE_WRITE",
    "CREDENTIALS_DIRECTORY",
    "EXIT_CODE",
    "EXIT_STATUS",
    "IO_PRESSURE_WATCH",
    "IO_PRESSURE_WRITE",
    "INVOCATION_ID",
    "JOURNAL_STREAM",
    "LISTEN_FDNAMES",
    "LISTEN_FDS",
    "LISTEN_PID",
    "LISTEN_PIDFDID",
    "LOGS_DIRECTORY",
    "LOG_NAMESPACE",
    "MAINPID",
    "MANAGERPID",
    "MEMORY_PRESSURE_WATCH",
    "MEMORY_PRESSURE_WRITE",
    "MONITOR_EXIT_CODE",
    "MONITOR_EXIT_STATUS",
    "MONITOR_INVOCATION_ID",
    "MONITOR_SERVICE_RESULT",
    "MONITOR_UNIT",
    "NOTIFY_SOCKET",
    "PIDFILE",
    "REMOTE_ADDR",
    "REMOTE_PORT",
    "RUNTIME_DIRECTORY",
    "SERVICE_RESULT",
    "STATE_DIRECTORY",
    "SYSTEMD_EXEC_PID",
    "TRIGGER_PATH",
    "TRIGGER_TIMER_MONOTONIC_USEC",
    "TRIGGER_TIMER_REALTIME_USEC",
    "TRIGGER_UNIT",
    "WATCHDOG_PID",
    "WATCHDOG_USEC",
];

/// About the session of the user manager itself. The graphical session is
/// likely to set these on its own.
const SESSION_VARIABLES: [&str; 7] = [
    "XDG_SESSION_ID",
    "XDG_SESSION_CLASS",
    "XDG_SESSION_TYPE",
    "XDG_SESSION_DESKTOP",
    "XDG_SESSION_EXTRA_DEVICE_ACCESS",
    "XDG_SEAT",
    "XDG_VTNR",
];

fn sanitize_environment(l: &mut Vec<String>) {
    strv_env_unset_many(l, &PRIVATE_VARIABLES);
    l.sort();
}

pub fn manager_default_environment(m: &mut Manager) {
    let mut env;
    if m.is_system() {
        // Neither the kernel's nor the parent's variables are passed on.
        env = vec![format!("PATH={}", default_path())];
        let _ = locale_setup(&mut env);
    } else {
        env = std::env::vars_os()
            .filter_map(|(k, v)| Some(format!("{}={}", k.to_str()?, v.to_str()?)))
            .collect::<Vec<_>>();
        let _ = strv_env_replace(&mut env, &format!("PATH={}", default_user_path()));
        strv_env_unset_many(&mut env, &SESSION_VARIABLES);
    }
    sanitize_environment(&mut env);
    m.transient_environment = env;
}

pub fn manager_transient_environment_add(m: &mut Manager, plus: &[String]) -> Result {
    if !plus.is_empty() {
        let mut env = strv_env_merge(&[&m.transient_environment, plus]);
        sanitize_environment(&mut env);
        m.transient_environment = env;
    }
    Ok(())
}

/// Drops the variables in `minus`, which may have values to match, and then
/// sets those in `plus`.
pub fn manager_client_environment_modify(
    m: &mut Manager,
    minus: &[String],
    plus: &[String],
) -> Result {
    if minus.is_empty() && plus.is_empty() {
        return Ok(());
    }
    let mut env = strv_env_delete(&m.client_environment, &[minus]);
    if !plus.is_empty() {
        env = strv_env_merge(&[&env, plus]);
    }
    sanitize_environment(&mut env);
    m.client_environment = env;
    Ok(())
}

pub fn manager_get_effective_environment(m: &Manager) -> Vec<String> {
    strv_env_merge(&[&m.transient_environment, &m.client_environment])
}

/// Without any generator there is no need for their output directories.
fn generator_path_any(paths: &[String]) -> bool {
    paths.iter().any(
        |p| match nix::unistd::access(p.as_str(), nix::unistd::AccessFlags::F_OK) {
            Ok(()) => true,
            Err(Errno::ENOENT) => false,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to check if generator dir '{p}' exists, assuming not"
                );
                false
            }
        },
    )
}

pub(super) fn manager_run_environment_generators(m: &mut Manager) -> Result {
    if m.is_test_run()
        && !m
            .test_run_flags
            .contains(ManagerTestRunFlags::ENV_GENERATORS)
    {
        return Ok(());
    }
    let paths = env_generator_binary_paths(m.runtime_scope).map_err(|e| {
        log_error_errno!(e, "Failed to initialize environment generator search paths")
    })?;
    if !generator_path_any(&paths) {
        return Ok(());
    }

    let mut gather = GatherEnvironment(m.transient_environment.clone());
    let _umask = UmaskGuard::new(0o022);
    let r = execute_directories(
        "environment-generators",
        &paths,
        DEFAULT_TIMEOUT_USEC,
        Some(&mut gather),
        &[],
        &m.transient_environment,
        ExecDirFlags::PARALLEL | ExecDirFlags::IGNORE_ERRORS | ExecDirFlags::SET_SYSTEMD_EXEC_PID,
    );
    m.transient_environment = gather.0;
    r.map(drop)
}

/// Tells generators what is easy for us to know, but not for a script.
fn build_generator_environment(m: &Manager) -> Result<Vec<String>> {
    let mut env = m.transient_environment.clone();
    let mut assign = |key: &str, value: &str| strv_env_assign(&mut env, key, Some(value)).map(drop);

    assign("SYSTEMD_SCOPE", m.runtime_scope.as_str())?;
    if m.is_system() {
        // Our own tools in generators take this for granted, instead of
        // detecting it, but that would have the same result.
        assign("SYSTEMD_IN_INITRD", one_zero(in_initrd()))?;
        if m.soft_reboots_count > 0 {
            assign(
                "SYSTEMD_SOFT_REBOOTS_COUNT",
                &m.soft_reboots_count.to_string(),
            )?;
        }
        if let Some(first_boot) = m.first_boot {
            assign("SYSTEMD_FIRST_BOOT", one_zero(first_boot))?;
        }
    }

    match detect_virtualization() {
        Err(e) => drop(log_debug_errno!(
            e,
            "Failed to detect virtualization, ignoring"
        )),
        Ok(Virtualization::None) => {}
        Ok(v) => {
            let kind = if v.is_vm() {
                "vm"
            } else if v.is_container() {
                "container"
            } else {
                ""
            };
            assign("SYSTEMD_VIRTUALIZATION", &format!("{kind}:{v}"))?;
        }
    }
    let cv = detect_confidential_virtualization();
    if cv != ConfidentialVirtualization::None {
        assign("SYSTEMD_CONFIDENTIAL_VIRTUALIZATION", cv.as_str())?;
    }
    assign("SYSTEMD_ARCHITECTURE", uname_architecture().as_str())?;
    Ok(env)
}

fn manager_execute_generators(m: &Manager, paths: &[String], remount_ro: bool) -> Result<i32> {
    let env = build_generator_environment(m)
        .map_err(|e| log_error_errno!(e, "Failed to build generator environment"))?;

    if remount_ro {
        // Not /sys/, since that being read-only is how containers are detected;
        // nor /run/, where the output goes, nor the /tmp/ of our own.
        let keep = ["/sys", "/run", "/proc", "/dev/shm", "/tmp"];
        if let Err(e) = bind_remount_recursive("/", MsFlags::MS_RDONLY, MsFlags::MS_RDONLY, &keep) {
            log_warning_errno!(e, "Read-only bind remount failed, ignoring");
        }
    }

    // The first one is replaced by the path of the generator.
    let lp = &m.lookup_paths;
    let argv: Vec<String> = [
        &Some(String::new()),
        &lp.generator,
        &lp.generator_early,
        &lp.generator_late,
    ]
    .into_iter()
    .map_while(|a| a.clone())
    .collect();
    let _umask = UmaskGuard::new(0o022);
    execute_directories(
        "generators",
        paths,
        DEFAULT_TIMEOUT_USEC,
        None,
        &argv,
        &env,
        ExecDirFlags::PARALLEL
            | ExecDirFlags::IGNORE_ERRORS
            | ExecDirFlags::SET_SYSTEMD_EXEC_PID
            | ExecDirFlags::WARN_WORLD_WRITABLE,
    )
}

/// The system manager runs them in a mount namespace, in which most is
/// read-only. User managers may lack the privileges, and are in one already.
fn manager_execute_generators_sandboxed(m: &Manager, paths: &[String]) -> Result {
    if m.is_user() {
        return manager_execute_generators(m, paths, false).map(drop);
    }

    let mut flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::WAIT
        | ForkFlags::NEW_MOUNTNS
        | ForkFlags::MOUNTNS_SLAVE;
    // On some systems there is no /tmp/, and on others it cannot be created.
    if is_dir("/tmp", false) == Ok(true) && !m.is_test_run() {
        flags |= ForkFlags::PRIVATE_TMP;
    }
    match pidref_safe_fork("(sd-gens)", flags) {
        Ok(ForkResult::Child(_)) => {
            let ok = manager_execute_generators(m, paths, true).is_ok();
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe {
                libc::_exit(if ok {
                    libc::EXIT_SUCCESS
                } else {
                    libc::EXIT_FAILURE
                })
            }
        }
        Ok(ForkResult::Parent(_)) => Ok(()),
        // In a container this may be forbidden. An emulated architecture has no
        // CLONE_NEWNS, which is EINVAL.
        Err(e) if errno_is_privilege(e) || e == Errno::EINVAL => {
            log_debug_errno!(
                e,
                "Failed to fork off sandboxing environment for executing generators. \
                 Falling back to execute generators without sandboxing"
            );
            manager_execute_generators(m, paths, false).map(drop)
        }
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to fork off sandboxing environment for executing generators"
        )),
    }
}

pub(super) fn manager_run_generators(m: &mut Manager) -> Result {
    if m.is_test_run() && !m.test_run_flags.contains(ManagerTestRunFlags::GENERATORS) {
        return Ok(());
    }
    let paths = generator_binary_paths(m.runtime_scope)
        .map_err(|e| log_error_errno!(e, "Failed to initialize generator search paths"))?;
    if !generator_path_any(&paths) {
        return Ok(());
    }

    let r = lookup_paths_mkdir_generator(&m.lookup_paths)
        .map_err(|e| log_error_errno!(e, "Failed to create generator directories"))
        .and_then(|()| manager_execute_generators_sandboxed(m, &paths));
    lookup_paths_trim_generator(&m.lookup_paths);
    r
}
