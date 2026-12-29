//! The main loop, and what follows it if we do not go down: executing ourselves again, from the
//! same root directory or another one.

use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStrExt;

use nix::fcntl::OFlag;
use sd_basic::ansi_color::{ANSI_HIGHLIGHT_RED, ANSI_NORMAL};
use sd_basic::capability_util::capability_ambient_set_apply;
use sd_basic::chase::{ChaseFlags, chase_and_access};
use sd_basic::fd_util::fd_cloexec;
use sd_basic::fdset::FdSet;
use sd_basic::fs_util::readlink_malloc;
use sd_basic::killall::broadcast_signal;
use sd_basic::log::{LOG_EMERG, LOG_WARNING, log_get_max_level, log_get_target};
use sd_basic::os_util::path_is_os_tree;
use sd_basic::rlimit_util::{rlimit_nofile_safe, setrlimit};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::runtime_scope::runtime_scope_cmdline_option_to_string;
use sd_basic::sd_messages::SD_MESSAGE_CORE_MAINLOOP_FAILED;
use sd_basic::serialize::finish_serialization_fd;
use sd_basic::signal_util::{reset_all_signal_handlers, reset_signal_mask};
use sd_basic::switch_root::{SwitchRootFlags, switch_root};
use sd_basic::terminal_util::{VTNR_MAX, chvt, make_console_stdio, open_terminal};
use sd_basic::time::{DualTimestamp, USEC_PER_MSEC, Usec, now, usec_sub_unsigned};
use sd_basic::watchdog::watchdog_close;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field,
    log_full_errno_field, log_info, log_info_errno, log_notice, log_struct_errno,
    log_warning_errno,
};
use systemd_core::bpf_restrict_fsaccess::bpf_restrict_fsaccess_close_initramfs_trust;
use systemd_core::dbus_manager::bus_manager_send_reloading;
use systemd_core::manager::{
    Manager, ManagerObjective, ManagerTimestamp, manager_loop, manager_override_log_level,
    manager_override_log_target, manager_reload, manager_send_reloading,
    manager_set_switching_root,
};
use systemd_core::manager_serialize::{manager_open_serialization, manager_serialize};
use systemd_core::show_status::{ShowStatusFlags, status_printf};

use crate::limits::{update_cpu_affinity, update_numa_policy};
use crate::{
    EXIT_FAILURE, OrMessage, SYSTEMD_BINARY_PATH, Systemd, cstring, set_manager_defaults,
    set_manager_settings,
};

const VT_DISALLOCATE: libc::Ioctl = 0x5608;

fn prepare_reexecute(m: &mut Manager, switching_root: bool) -> Result<(File, FdSet)> {
    // Nothing is really destructed when we shut down.
    m.n_reloading += 1;
    bus_manager_send_reloading(m, true);

    // Not on a plain reexecution in the initrd, after which our own program still comes from there.
    if switching_root {
        bpf_restrict_fsaccess_close_initramfs_trust(m)?;
    }

    let mut f = manager_open_serialization(m)
        .map_err(|e| log_error_errno!(e, "Failed to create serialization file"))?;
    let mut fds = FdSet::new();
    manager_serialize(m, &mut f, &mut fds, switching_root)?;
    finish_serialization_fd(f.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to finish serialization file"))?;

    fd_cloexec(f.as_fd(), false)
        .map_err(|e| log_error_errno!(e, "Failed to disable O_CLOEXEC for serialization"))?;
    fds.cloexec(false)
        .map_err(|e| log_error_errno!(e, "Failed to disable O_CLOEXEC for serialization fds"))?;
    Ok((f, fds))
}

/// The arguments for the next instance: not the ones that we put there ourselves, nor the units,
/// which we have queued jobs for already.
fn filter_args(argv: &[OsString]) -> Vec<&OsStr> {
    let mut args = Vec::new();
    let mut it = argv.iter().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_bytes() {
            b"--switched-root" | b"--system" | b"--user" => {}
            b"--deserialize" | b"--unit" => {
                it.next();
            }
            a if a.starts_with(b"--deserialize=") || a.starts_with(b"--unit=") => {}
            _ => args.push(arg.as_os_str()),
        }
    }
    args
}

/// Without waiting for them, SIGCHLD is handled by the next instance.
fn finish_remaining_processes(objective: ManagerObjective, timeout: Usec) {
    if matches!(
        objective,
        ManagerObjective::SwitchRoot | ManagerObjective::SoftReboot
    ) {
        let _ = broadcast_signal(libc::SIGTERM, false, true, timeout);
    }
    // Really make sure that nothing is left, but services with SurviveFinalKillSignal=yes.
    if objective == ManagerObjective::SoftReboot {
        let _ = broadcast_signal(libc::SIGKILL, false, false, timeout);
    }
}

/// /dev/console may be the terminal that is in the foreground, and the next instance prints its
/// status there. So go back to how it is after the kernel started.
fn reduce_vt(objective: ManagerObjective) {
    if objective != ManagerObjective::SoftReboot {
        return;
    }
    if let Err(e) = chvt(1) {
        log_debug_errno!(e, "Failed to switch to VT TTY 1, ignoring");
    }
    let flags = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    let tty0 = match open_terminal("/dev/tty0", flags) {
        Ok(fd) => fd,
        Err(e) => {
            log_debug_errno!(e, "Failed to open '/dev/tty0', ignoring");
            return;
        }
    };
    for ttynr in 2..=VTNR_MAX {
        // SAFETY: the argument is a number.
        match Errno::result(unsafe { libc::ioctl(tty0.as_raw_fd(), VT_DISALLOCATE, ttynr) }) {
            Ok(_) => log_debug!("Successfully disallocated VT TTY {ttynr}."),
            Err(e) => {
                log_debug_errno!(e, "Failed to disallocate VT TTY {ttynr}, ignoring");
            }
        }
    }
}

fn execv(path: &str, args: &[CString]) -> Errno {
    let Err(e) = nix::unistd::execv(&cstring(path), args);
    e
}

impl Systemd {
    /// Only returns if there is no program to execute at all.
    #[expect(
        clippy::too_many_lines,
        reason = "mirrors do_reexecute(), which is longer, the steps depend on each other"
    )]
    pub fn do_reexecute(&mut self, objective: ManagerObjective) -> Errno {
        let fds = self.fds.take();
        let switch_root_init = self.switch_root_init.take();

        // The next instance sets it up again, but the machine must not be rebooted meanwhile.
        watchdog_close(true);

        let mut switch_root_dir = self.switch_root_dir.take();
        if switch_root_dir.is_none() && objective == ManagerObjective::SoftReboot {
            match path_is_os_tree("/run/nextroot") {
                Ok(true) => switch_root_dir = Some("/run/nextroot".into()),
                Ok(false) | Err(Errno::ENOENT) => {}
                Err(e) => {
                    log_debug_errno!(
                        e,
                        "Failed to determine if /run/nextroot/ is a valid OS tree, ignoring"
                    );
                }
            }
        }

        // Check whether there is something to execute as long as we can go back.
        if let Some(dir) = &switch_root_dir {
            let check =
                |path: &str| chase_and_access(path, Some(dir), ChaseFlags::PREFIX_ROOT, libc::X_OK);
            let r = match &switch_root_init {
                Some(init) => check(init).map_err(|e| {
                    log_warning_errno!(e, "Failed to chase configured init {dir}/{init}")
                }),
                None => check(SYSTEMD_BINARY_PATH).map_err(|e| {
                    log_debug_errno!(
                        e,
                        "Failed to chase our own binary {dir}/{SYSTEMD_BINARY_PATH}"
                    )
                }),
            };
            if r.is_err()
                && let Err(e) = check("/sbin/init")
            {
                self.error_message = Some("Switch root target contains no usable init");
                log_error_errno_field!(e, "Failed to chase {dir}/sbin/init");
                return e;
            }
        }

        // The next instance gives them to its services.
        if self.saved_rlimit_nofile.rlim_cur != 0 {
            let _ = setrlimit(libc::RLIMIT_NOFILE, &self.saved_rlimit_nofile);
        }
        if self.saved_rlimit_memlock.rlim_cur != libc::RLIM_INFINITY {
            let _ = setrlimit(libc::RLIMIT_MEMLOCK, &self.saved_rlimit_memlock);
        }

        finish_remaining_processes(objective, self.args.defaults.timeout_stop_usec);
        reduce_vt(objective);

        if let Some(dir) = &switch_root_dir {
            let flags = match objective {
                ManagerObjective::SwitchRoot => {
                    SwitchRootFlags::DESTROY_OLD_ROOT | SwitchRootFlags::RECURSIVE_RUN
                }
                ManagerObjective::SoftReboot => SwitchRootFlags::empty(),
                _ => SwitchRootFlags::RECURSIVE_RUN,
            };
            if let Err(e) = switch_root(dir, None, flags) {
                log_error_errno!(e, "Failed to switch root, trying to continue");
            }
        }

        if let Err(e) = capability_ambient_set_apply(self.saved_ambient_set, false) {
            log_warning_errno!(e, "Failed to apply the starting ambient set, ignoring");
        }

        if switch_root_init.is_none()
            && let Some(f) = &self.args.serialization
        {
            // Ours come first, since there might be a "--" on the kernel command line.
            let mut args = vec![cstring(SYSTEMD_BINARY_PATH)];
            if matches!(
                objective,
                ManagerObjective::SwitchRoot | ManagerObjective::SoftReboot
            ) {
                args.push(cstring("--switched-root"));
            }
            args.push(cstring(runtime_scope_cmdline_option_to_string(
                self.args.runtime_scope,
            )));
            args.push(cstring(format!("--deserialize={}", f.as_raw_fd())));
            args.extend(filter_args(&self.argv).into_iter().map(cstring));

            let mut path = SYSTEMD_BINARY_PATH;
            let mut e = execv(path, &args);

            if objective == ManagerObjective::Reexecute {
                // We may be installed elsewhere. The link of the kernel is good enough, no need to
                // follow it.
                if e == Errno::ENOENT {
                    match readlink_malloc("/proc/self/exe") {
                        Err(e) => {
                            log_warning_errno!(e, "Failed to read /proc/self/exe");
                        }
                        Ok(our_exe) if our_exe.ends_with(" (deleted)") => {
                            log_info!("The current binary (/proc/self/exe) has been deleted.");
                        }
                        Ok(_) => {
                            log_info_errno!(
                                e,
                                "Failed to execute our own binary {path}, trying /proc/self/exe"
                            );
                            path = "/proc/self/exe";
                            args[0] = cstring(path);
                            e = execv(path, &args);
                        }
                    }
                }
                self.error_message = Some("Failed to execute our own binary");
                return log_error_errno!(e, "Failed to execute our own binary {path}");
            }
            log_debug_errno!(
                e,
                "Failed to execute our own binary {path}, trying fallback"
            );
        }

        // Something else than us, with the original arguments and without any serialization.
        self.args.serialization = None;
        drop(fds);

        // Parts of it tell others that systemd is running. If it is again, it creates everything anew.
        if let Err(e) = rm_rf(
            "/run/systemd.pre-switch-root",
            RemoveFlags::ROOT | RemoveFlags::MISSING_OK,
        ) {
            log_warning_errno!(
                e,
                "Failed to prepare /run/systemd.pre-switch-root/, ignoring"
            );
        }
        if let Err(e) = std::fs::rename("/run/systemd", "/run/systemd.pre-switch-root") {
            log_warning_errno!(
                e,
                "Failed to move /run/systemd/ to /run/systemd.pre-switch-root/, ignoring"
            );
        }

        let _ = make_console_stdio(true);
        let _ = reset_all_signal_handlers();
        let _ = reset_signal_mask();
        let _ = rlimit_nofile_safe();

        let args_for = |path: &str| {
            let rest = self.argv.iter().skip(1).map(cstring);
            std::iter::once(cstring(path))
                .chain(rest)
                .collect::<Vec<_>>()
        };
        if let Some(init) = &switch_root_init {
            let Err(e) = nix::unistd::execve(&cstring(init), &args_for(init), &self.saved_env);
            log_warning_errno!(
                e,
                "Failed to execute configured init {init}, trying fallback"
            );
        }

        let mut e = execv("/sbin/init", &args_for("/sbin/init"));
        let mut message = "Failed to execute /sbin/init";
        if e == Errno::ENOENT {
            let status = format!("{ANSI_HIGHLIGHT_RED}  !!  {ANSI_NORMAL}");
            let _ = status_printf(Some(&status), ShowStatusFlags::ELLIPSIZE, message);
            log_full_errno_field!(LOG_WARNING, e, "No /sbin/init, trying fallback shell");

            let sh = cstring("/bin/sh");
            Err(e) = nix::unistd::execve(&sh, &[&sh], &self.saved_env);
            message = "Failed to execute fallback shell";
        }
        self.error_message = Some(message);
        log_error_errno!(e, "{message}, giving up")
    }

    fn reload(&mut self) {
        let Some(m) = self.manager.as_deref_mut() else {
            return;
        };
        manager_send_reloading(m);
        log_info!("Reloading...");

        // What was changed at runtime wins over the configuration.
        let saved_log_level = m.log_level_overridden.then(log_get_max_level);
        let saved_log_target = m.log_target_overridden.then(log_get_target);

        self.args
            .parse_configuration(&self.saved_rlimit_nofile, &self.saved_rlimit_memlock);
        set_manager_defaults(m, &self.args);
        set_manager_settings(m, &self.args);
        update_cpu_affinity(&self.args, false);
        update_numa_policy(&self.args, false);

        if let Some(level) = saved_log_level {
            manager_override_log_level(m, level);
        }
        if let Some(target) = saved_log_target {
            manager_override_log_target(m, target);
        }

        if manager_reload(m).is_err() {
            // Not past the point of no return, so go on as if nothing happened.
            m.objective = ManagerObjective::Ok;
        } else {
            let started = m.timestamps[ManagerTimestamp::UnitsLoad as usize].monotonic;
            let elapsed = usec_sub_unsigned(now(libc::CLOCK_MONOTONIC), started);
            log_info!("Reloading finished in {} ms.", elapsed / USEC_PER_MSEC);
        }
    }

    fn serialize_for_next_instance(&mut self, switching_root: bool) -> Result {
        let Some(m) = self.manager.as_deref_mut() else {
            return Ok(());
        };
        let (f, fds) = prepare_reexecute(m, switching_root)
            .or_message(&mut self.error_message, "Failed to prepare for reexecution")?;
        self.args.serialization = Some(f);
        self.fds = Some(fds);
        Ok(())
    }

    /// Returns why the loop ended for good.
    #[expect(clippy::unreachable, reason = "C has assert_not_reached() here")]
    pub fn invoke_main_loop(&mut self) -> Result<ManagerObjective> {
        use ManagerObjective as O;

        loop {
            let Some(m) = self.manager.as_deref_mut() else {
                return Err(Errno::EINVAL);
            };
            manager_loop(m)
                .map_err(|e| {
                    log_struct_errno!(
                        LOG_EMERG,
                        e,
                        ["MESSAGE_ID" => SD_MESSAGE_CORE_MAINLOOP_FAILED],
                        "Failed to run main loop"
                    )
                })
                .or_message(&mut self.error_message, "Failed to run main loop")?;
            let objective = m.objective;

            // Even if there was no job for it.
            if matches!(
                objective,
                O::SoftReboot | O::Reboot | O::Kexec | O::Halt | O::Poweroff
            ) {
                let ts = DualTimestamp::now();
                let start = &mut m.timestamps[ManagerTimestamp::ShutdownStart as usize];
                if !start.is_set() {
                    *start = ts;
                }
                m.timestamps[ManagerTimestamp::ShutdownFinish as usize] = ts;
            }

            self.retval = EXIT_FAILURE;
            match objective {
                O::Reload => {
                    self.reload();
                    continue;
                }
                O::Reexecute => {
                    // Whoever watches us cannot tell it from a reload.
                    manager_send_reloading(m);
                    self.serialize_for_next_instance(false)?;
                    log_notice!("Reexecuting.");
                }
                O::SwitchRoot => {
                    manager_send_reloading(m);
                    manager_set_switching_root(m, true);
                    let has_init = m.switch_root_init.is_some();
                    if !has_init {
                        self.serialize_for_next_instance(true)?;
                    }
                    log_notice!("Switching root.");
                    if let Some(m) = self.manager.as_deref_mut() {
                        self.switch_root_dir = m.switch_root.take();
                        self.switch_root_init = m.switch_root_init.take();
                    }
                }
                O::SoftReboot => {
                    manager_send_reloading(m);
                    manager_set_switching_root(m, true);
                    self.serialize_for_next_instance(true)?;
                    log_notice!("Soft-rebooting.");
                    if let Some(m) = self.manager.as_deref_mut() {
                        self.switch_root_dir = m.switch_root.take();
                    }
                }
                O::Exit | O::Reboot | O::Poweroff | O::Halt | O::Kexec => {
                    if objective == O::Exit && m.is_user() {
                        log_debug!("Exit.");
                    } else {
                        log_notice!("Shutting down.");
                    }
                    self.retval = m.return_value.into();
                }
                O::Ok => unreachable!("the main loop ended without an objective"),
            }
            return Ok(objective);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_arguments_are_not_passed_on() {
        let argv: Vec<OsString> = [
            "init",
            "--switched-root",
            "--system",
            "--deserialize=5",
            "--deserialize",
            "6",
            "--unit=a.target",
            "--unit",
            "b.target",
            "--log-level=debug",
            "splash",
            "--user",
            "--units",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        assert_eq!(
            filter_args(&argv),
            ["--log-level=debug", "splash", "--units"]
        );
        assert!(filter_args(&["init".into(), "--unit".into()]).is_empty());
    }
}
