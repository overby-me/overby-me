//! `src/udev/udev-spawn.c`: running the programs of `PROGRAM=`, `IMPORT{program}=` and `RUN=`.

use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::OFlag;
use nix::unistd::pipe2;
use sd_basic::build_path::pin_callout_binary;
use sd_basic::config::UDEVLIBEXECDIR;
use sd_basic::exec_util::fexecve_or_execve;
use sd_basic::extract_word::ExtractFlags;
use sd_basic::log::{LOG_DEBUG, LOG_INFO, LOG_WARNING, log_get_max_level};
use sd_basic::path_util::{path_is_absolute, path_join};
use sd_basic::pidref::{PidRef, WaitStatus, pidref_kill_and_sigcont, waitid_status};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full};
use sd_basic::signal_util::signal_to_string;
use sd_basic::strv::{strv_split_full, strv_split_newlines_full};
use sd_basic::time::{
    USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan, now, usec_add, usec_sub_unsigned,
    usleep_safe,
};
use sd_basic::{Errno, Result};
use sd_device::{
    Device, log_device_debug, log_device_debug_errno, log_device_error, log_device_error_errno,
    log_device_full, log_device_full_errno, log_device_warning, log_device_warning_errno,
};
use sd_event::{Enabled, EventLoop, Fired, HasEventLoop, SourceId};

use crate::udev_builtin::udev_builtin_run;
use crate::udev_def::EventMode;
use crate::udev_event::{RunCommand, UdevEvent};
use crate::udev_trace::device_trace_point;
use crate::udev_worker::DEFAULT_WORKER_TIMEOUT_USEC;

/// The programs that `udevadm test` may run, as they only look at the device.
const HARMLESS_PROGRAMS: [&str; 6] = [
    "ata_id",
    "cdrom_id",
    "dmi_memory_id",
    "fido_id",
    "mtd_probe",
    "scsi_id",
];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SpawnResult {
    /// The exit status.
    pub status: i32,
    /// What the program wrote to standard output, if the caller wants it.
    pub output: Vec<u8>,
    pub truncated: bool,
}

struct Spawn {
    event: EventLoop<Self>,
    exit: Option<Result<i32>>,
    device: Device,
    cmd: String,
    pidref: PidRef,
    timeout_warn_usec: Usec,
    timeout_usec: Usec,
    timeout_signal: i32,
    accept_failure: bool,
    fd_stdout: Option<OwnedFd>,
    fd_stderr: Option<OwnedFd>,
    /// The size of the buffer for the output, including the NUL that ends it in C.
    result_size: Option<usize>,
    result: Vec<u8>,
    truncated: bool,
}

impl HasEventLoop for Spawn {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

/// Every third of the timeout is worth a warning.
pub fn udev_warn_timeout(timeout_usec: Usec) -> Usec {
    if timeout_usec == USEC_INFINITY {
        USEC_INFINITY
    } else {
        timeout_usec.div_ceil(3)
    }
}

fn on_spawn_io(spawn: &mut Spawn, source: SourceId, is_stdout: bool) -> Result {
    let fd = if is_stdout {
        &spawn.fd_stdout
    } else {
        &spawn.fd_stderr
    };
    let Some(fd) = fd else { return Ok(()) };
    let what = if is_stdout { "stdout" } else { "stderr" };

    // One byte more than fits, to detect truncation.
    let room = spawn
        .result_size
        .filter(|_| is_stdout && !spawn.truncated)
        .map(|size| size - spawn.result.len());
    let mut buf = vec![0; room.unwrap_or(4095)];
    let mut l = match nix::unistd::read(fd, &mut buf) {
        Err(e) => {
            let level = if matches!(e, Errno::EAGAIN | Errno::EINTR) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_device_full_errno!(
                &spawn.device,
                level,
                e,
                "Failed to read {what} of '{}', ignoring",
                spawn.cmd
            );
            return Ok(());
        }
        Ok(0) => return spawn.event.set_enabled(source, Enabled::Off),
        Ok(l) => l,
    };

    if let Some(size) = room {
        if l == size {
            log_device_warning!(
                &spawn.device,
                "Truncating stdout of '{}' up to {} byte.",
                spawn.cmd,
                spawn.result_size.map_or(0, |n| n - 1)
            );
            l -= 1;
            spawn.truncated = true;
        }
        spawn.result.extend_from_slice(&buf[..l]);
    }

    // Without a pipe for stderr nobody is interested.
    if l > 0 && spawn.fd_stderr.is_some() {
        let out = if is_stdout { "out" } else { "err" };
        let text = String::from_utf8_lossy(&buf[..l]);
        match strv_split_newlines_full(&text, ExtractFlags::RETAIN_ESCAPE) {
            Ok(lines) => {
                for line in lines {
                    log_device_debug!(&spawn.device, "'{}'({out}) '{line}'", spawn.cmd);
                }
            }
            Err(e) => {
                log_device_debug_errno!(
                    &spawn.device,
                    e,
                    "Failed to split output from '{}'({out}), ignoring",
                    spawn.cmd
                );
            }
        }
    }
    Ok(())
}

fn on_spawn_timeout(spawn: &mut Spawn) {
    device_trace_point!(spawn_timeout, &spawn.device, spawn.cmd);

    log_device_error!(
        &spawn.device,
        "Spawned process '{}' [{}] timed out after {}, killing.",
        spawn.cmd,
        spawn.pidref.pid,
        format_timespan(spawn.timeout_usec, USEC_PER_SEC)
    );
    let _ = pidref_kill_and_sigcont(&spawn.pidref, spawn.timeout_signal);
}

fn on_spawn_timeout_warning(spawn: &mut Spawn) {
    log_device_warning!(
        &spawn.device,
        "Spawned process '{}' [{}] is taking longer than {} to complete.",
        spawn.cmd,
        spawn.pidref.pid,
        format_timespan(spawn.timeout_warn_usec, USEC_PER_SEC)
    );
}

fn on_spawn_exit(spawn: &mut Spawn, si: WaitStatus) {
    let (dev, cmd) = (&spawn.device, &spawn.cmd);
    spawn.exit = Some(match si.code {
        libc::CLD_EXITED => {
            if si.status == 0 {
                log_device_debug!(dev, "Process '{cmd}' succeeded.");
            } else {
                let level = if spawn.accept_failure {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                };
                log_device_full!(
                    dev,
                    level,
                    "Process '{cmd}' failed with exit code {}.",
                    si.status
                );
            }
            Ok(si.status)
        }
        libc::CLD_KILLED | libc::CLD_DUMPED => {
            log_device_error!(
                dev,
                "Process '{cmd}' terminated by signal {}.",
                signal_to_string(si.status)
            );
            Err(Errno::EIO)
        }
        _ => {
            log_device_error!(dev, "Process '{cmd}' failed due to unknown reason.");
            Err(Errno::EIO)
        }
    });

    device_trace_point!(spawn_exit, &spawn.device, spawn.cmd);
}

fn spawn_wait(spawn: &mut Spawn, cmd_birth_usec: Usec) -> Result<i32> {
    let dev = spawn.device.clone();
    let failed = |what: &str| {
        let message = format!("Failed to create {what} event source");
        move |e| log_device_debug_errno!(&dev, e, "{message}")
    };

    if spawn.timeout_usec != USEC_INFINITY {
        if spawn.timeout_warn_usec < spawn.timeout_usec {
            spawn
                .event
                .add_time(
                    libc::CLOCK_MONOTONIC,
                    usec_add(cmd_birth_usec, spawn.timeout_warn_usec),
                    USEC_PER_SEC,
                    Rc::new(|spawn, _, _| {
                        on_spawn_timeout_warning(spawn);
                        Ok(())
                    }),
                )
                .map_err(failed.clone()("timeout warning"))?;
        }
        spawn
            .event
            .add_time(
                libc::CLOCK_MONOTONIC,
                usec_add(cmd_birth_usec, spawn.timeout_usec),
                USEC_PER_SEC,
                Rc::new(|spawn, _, _| {
                    on_spawn_timeout(spawn);
                    Ok(())
                }),
            )
            .map_err(failed.clone()("timeout"))?;
    }

    for is_stdout in [true, false] {
        let fd = if is_stdout {
            &spawn.fd_stdout
        } else {
            &spawn.fd_stderr
        };
        let Some(fd) = fd.as_ref().map(AsRawFd::as_raw_fd) else {
            continue;
        };
        spawn
            .event
            .add_io(
                fd,
                libc::EPOLLIN as u32,
                Rc::new(move |spawn, id, _| on_spawn_io(spawn, id, is_stdout)),
            )
            .map_err(failed.clone()(if is_stdout { "stdio" } else { "stderr" }))?;
    }

    let Some(pidfd) = spawn.pidref.pidfd().map(|fd| fd.as_raw_fd()) else {
        return Err(failed("sigchild")(Errno::EOPNOTSUPP));
    };
    let child = spawn
        .event
        .add_io(
            pidfd,
            libc::EPOLLIN as u32,
            Rc::new(|spawn, _, fired| {
                let Fired::Io { fd, .. } = fired else {
                    return Ok(());
                };
                if let Some(si) = waitid_status(libc::P_PIDFD, fd as libc::id_t, libc::WNOHANG)? {
                    on_spawn_exit(spawn, si);
                }
                Ok(())
            }),
        )
        .map_err(failed.clone()("sigchild"))?;
    // After all output was read.
    spawn
        .event
        .set_priority(child, sd_event::PRIORITY_NORMAL + 1)?;

    loop {
        if let Some(r) = spawn.exit {
            return r;
        }
        sd_event::run(spawn, USEC_INFINITY)?;
    }
}

/// Runs a program and waits for it. The output is only collected if there is a `result_size`, and is shorter than that.
pub fn udev_event_spawn(
    event: &UdevEvent,
    accept_failure: bool,
    cmd: &str,
    result_size: Option<usize>,
) -> Result<SpawnResult> {
    let dev = &event.dev;
    if event.event_mode == EventMode::UdevadmTest
        && !HARMLESS_PROGRAMS.iter().any(|p| cmd.starts_with(p))
    {
        log_device_debug!(dev, "Running in test mode, skipping execution of '{cmd}'.");
        return Ok(SpawnResult::default());
    }

    let (timeout_signal, timeout_usec) = event
        .worker
        .as_ref()
        .map_or((libc::SIGKILL, DEFAULT_WORKER_TIMEOUT_USEC), |w| {
            (w.config.timeout_signal, w.config.timeout_usec)
        });
    let now_usec = now(libc::CLOCK_MONOTONIC);
    let age_usec = usec_sub_unsigned(now_usec, event.birth_usec);
    let cmd_timeout_usec = usec_sub_unsigned(timeout_usec, age_usec);
    if cmd_timeout_usec == 0 {
        log_device_warning!(
            dev,
            "The event already takes longer ({}) than the timeout ({}), skipping execution of '{cmd}'.",
            format_timespan(age_usec, 1),
            format_timespan(timeout_usec, 1)
        );
        return Err(Errno::ETIME);
    }

    let is_verbose = log_get_max_level() >= LOG_INFO;
    let new_pipe = || {
        pipe2(OFlag::O_NONBLOCK | OFlag::O_CLOEXEC)
            .map(|(r, w)| (Some(r), Some(w)))
            .map_err(|e| {
                log_device_error_errno!(dev, e, "Failed to create pipe for command '{cmd}'")
            })
    };
    let (out_read, out_write) = if result_size.is_some() || is_verbose {
        new_pipe()?
    } else {
        (None, None)
    };
    let (err_read, err_write) = if is_verbose {
        new_pipe()?
    } else {
        (None, None)
    };

    let flags = ExtractFlags::UNQUOTE | ExtractFlags::RELAX | ExtractFlags::RETAIN_ESCAPE;
    let mut argv = strv_split_full(cmd, None, flags)
        .map_err(|e| log_device_error_errno!(dev, e, "Failed to split command"))?;
    if argv.first().is_none_or(String::is_empty) {
        log_device_error!(dev, "Invalid command '{cmd}'");
        return Err(Errno::EINVAL);
    }

    // Programs in /usr/lib/udev/ can be called without the path.
    if !path_is_absolute(&argv[0]) {
        argv[0] = path_join(&[UDEVLIBEXECDIR, &argv[0]]);
    }
    let (found, fd_executable) = pin_callout_binary(&argv[0]).map_err(|e| {
        log_device_error_errno!(
            dev,
            e,
            "Failed to find and pin callout binary \"{}\"",
            argv[0]
        )
    })?;
    log_device_debug!(dev, "Found callout binary: \"{found}\".");
    argv[0] = found;

    let envp = dev.properties_strv();
    log_device_debug!(dev, "Starting '{cmd}'");

    let raw = |fd: &Option<OwnedFd>| fd.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    let executable = fd_executable.as_raw_fd();
    let r = pidref_safe_fork_full(
        "(spawn)",
        Some([-1, raw(&out_write), raw(&err_write)]),
        &mut [executable],
        ForkFlags::RESET_SIGNALS
            | ForkFlags::CLOSE_ALL_FDS
            | ForkFlags::DEATHSIG_SIGTERM
            | ForkFlags::REARRANGE_STDIO
            | ForkFlags::LOG
            | ForkFlags::RLIMIT_NOFILE_SAFE,
    )
    .map_err(|e| log_device_error_errno!(dev, e, "Failed to fork() to execute command '{cmd}'"))?;
    let pidref = match r {
        ForkResult::Child(_) => {
            device_trace_point!(spawn_exec, dev, cmd);
            // SAFETY: the descriptor is among those that stay open in the child.
            let executable = unsafe { BorrowedFd::borrow_raw(executable) };
            fexecve_or_execve(Some(executable), &argv[0], &argv, &envp);
            // SAFETY: only ends the child, without what the parent has registered for its own end.
            unsafe { libc::_exit(libc::EXIT_FAILURE) }
        }
        ForkResult::Parent(pidref) => pidref,
    };
    drop((out_write, err_write));

    let mut spawn = Spawn {
        event: EventLoop::new()
            .map_err(|e| log_device_debug_errno!(dev, e, "Failed to allocate sd-event object"))?,
        exit: None,
        device: dev.clone(),
        cmd: cmd.to_owned(),
        pidref,
        timeout_warn_usec: udev_warn_timeout(cmd_timeout_usec),
        timeout_usec: cmd_timeout_usec,
        timeout_signal,
        accept_failure,
        fd_stdout: out_read,
        fd_stderr: err_read,
        result_size,
        result: Vec::new(),
        truncated: false,
    };
    let status = spawn_wait(&mut spawn, now_usec).map_err(|e| {
        log_device_error_errno!(dev, e, "Failed to wait for spawned command '{cmd}'")
    })?;
    Ok(SpawnResult {
        status,
        output: spawn.result,
        truncated: spawn.truncated,
    })
}

/// Processes `RUN=`.
pub fn udev_event_execute_run(event: &mut UdevEvent) {
    let dev = event.dev.clone();
    for (command, kind) in event.run_list.clone() {
        if let RunCommand::Builtin(cmd) = kind {
            log_device_debug!(&dev, "Running built-in command \"{command}\"");
            if let Err(e) = udev_builtin_run(event, cmd, &command) {
                log_device_debug_errno!(
                    &dev,
                    e,
                    "Failed to run built-in command \"{command}\", ignoring"
                );
            }
            continue;
        }

        if let Some(config) = event
            .worker
            .as_ref()
            .map(|w| &w.config)
            .filter(|c| c.exec_delay_usec > 0)
        {
            let age_usec = usec_sub_unsigned(now(libc::CLOCK_MONOTONIC), event.birth_usec);
            let delay = format_timespan(config.exec_delay_usec, USEC_PER_SEC);
            if config.exec_delay_usec >= usec_sub_unsigned(config.timeout_usec, age_usec) {
                log_device_warning!(
                    &dev,
                    "Cannot delay execution of \"{command}\" for {delay}, skipping."
                );
                continue;
            }
            log_device_debug!(&dev, "Delaying execution of \"{command}\" for {delay}.");
            let _ = usleep_safe(config.exec_delay_usec);
        }

        log_device_debug!(&dev, "Running command \"{command}\"");
        match udev_event_spawn(event, false, &command, None) {
            Err(e) => {
                log_device_warning_errno!(&dev, e, "Failed to execute '{command}', ignoring");
            }
            Ok(r) if r.status != 0 => {
                log_device_debug!(
                    &dev,
                    "Command \"{command}\" returned {} (error), ignoring.",
                    r.status
                );
            }
            Ok(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use sd_basic::log::{log_set_max_level, log_set_target};
    use sd_basic::path_util::find_executable;

    use super::*;

    /// `src/udev/test-udev-spawn.c`. The programs are those of a shell, not the test itself.
    fn spawn(cmd: &str, size: usize) -> SpawnResult {
        let dev = Device::new_from_syspath("/sys/class/net/lo").unwrap();
        let event = UdevEvent::new(&dev, None, EventMode::TestSpawn);
        udev_event_spawn(&event, false, cmd, Some(size)).unwrap()
    }

    fn shell(script: &str) -> String {
        format!("{} -c '{script}'", find_executable("sh").unwrap())
    }

    fn lines(r: &SpawnResult) -> Vec<&str> {
        std::str::from_utf8(&r.output).unwrap().lines().collect()
    }

    #[test]
    fn output_of_a_program() {
        let cat = format!(
            "{} /sys/class/net/lo/uevent",
            find_executable("cat").unwrap()
        );
        let r = spawn(&cat, 1024);
        assert!(lines(&r).contains(&"INTERFACE=lo") && lines(&r).contains(&"IFINDEX=1"));
        assert_eq!((r.status, r.truncated), (0, false));

        // One byte is for the NUL that C needs.
        let r = spawn(&cat, 5);
        assert_eq!((r.output.len(), r.status, r.truncated), (4, 0, true));
    }

    #[test]
    fn standard_error_does_not_get_in_the_way() {
        log_set_target(sd_basic::log::LogTarget::Null);
        let old = log_set_max_level(LOG_DEBUG);
        let r = spawn(&shell(r#"printf "aaa\nbbb"; printf "ccc\nddd" >&2"#), 1024);
        assert_eq!(lines(&r), ["aaa", "bbb"]);
        // More than fits into the buffer for one read.
        let r = spawn(&shell(r#"printf "aaa\nbbb"; printf "%16383s" x >&2"#), 1024);
        assert_eq!(lines(&r), ["aaa", "bbb"]);
        log_set_max_level(old);
    }

    #[test]
    fn exit_status_and_signals() {
        assert_eq!(spawn(&shell("exit 7"), 1024).status, 7);
        let dev = Device::new_from_syspath("/sys/class/net/lo").unwrap();
        let event = UdevEvent::new(&dev, None, EventMode::TestSpawn);
        assert_eq!(
            udev_event_spawn(&event, true, &shell("kill -9 $$"), None),
            Err(Errno::EIO)
        );
        assert_eq!(udev_event_spawn(&event, true, "", None), Err(Errno::EINVAL));
        assert_eq!(
            udev_event_spawn(&event, true, "no-such-program", None),
            Err(Errno::ENOENT)
        );
    }
}
