//! systemd-shutdown: `src/shutdown/shutdown.c`, what PID 1 becomes for the last phase of a shutdown.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

mod detach_dm;
mod detach_loopback;
mod detach_md;
mod detach_swap;
mod luo_util;
mod umount;

use std::ffi::{CString, OsString};
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::process::ExitCode;

use nix::mount::MsFlags;
use nix::unistd::{AccessFlags, access};

use sd_basic::async_util::{asynchronous_fsync, asynchronous_sync_pidref};
use sd_basic::binfmt_util::disable_binfmt;
use sd_basic::cgroup_util::{cg_get_root_path, cg_trim};
use sd_basic::config::SYSTEM_SHUTDOWN_PATH;
use sd_basic::constants::DEFAULT_TIMEOUT_USEC;
use sd_basic::coredump_util::disable_coredumps;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_is_privilege;
use sd_basic::exec_util::{ExecDirFlags, execute_directories};
use sd_basic::fd_util::{close_all_fds, fd_get_path};
use sd_basic::initrd_util::in_initrd;
use sd_basic::killall::broadcast_signal;
use sd_basic::log::{
    LOG_EMERG, LOG_WARNING, LogTarget, log_get_target, log_open, log_parse_environment,
    log_set_always_reopen_console, log_set_max_level_from_string, log_set_prohibit_ipc,
    log_set_target, log_set_target_from_string, log_show_color, log_show_location, log_show_time,
};
use sd_basic::parse_util::{parse_boolean, parse_pid, safe_atou8, safe_atou64};
use sd_basic::pidref::{pidref_kill, pidref_wait_for_terminate_full};
use sd_basic::printk_util::{sysctl_printk_read, sysctl_printk_write};
use sd_basic::process_util::{freeze, getpid_cached, safe_mlockall};
use sd_basic::reboot_util::{RebootFlags, kexec, read_reboot_parameter, reboot_with_parameter};
use sd_basic::rlimit_util::rlimit_nofile_safe;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::sd_messages::SD_MESSAGE_SHUTDOWN_ERROR;
use sd_basic::string_util::first_word;
use sd_basic::switch_root::{SwitchRootFlags, switch_root};
use sd_basic::terminal_util::make_console_stdio;
use sd_basic::time::{
    DualTimestamp, USEC_PER_SEC, Usec, format_timespan, now, parse_sec, usleep_safe,
};
use sd_basic::virt::{Virtualization, detect_container, detect_virtualization};
use sd_basic::watchdog::{watchdog_close, watchdog_ping, watchdog_set_device, watchdog_setup};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_info, log_notice,
    log_struct, log_struct_errno, log_warning, log_warning_errno, log_warning_errno_field,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::main_function_with_positive_failure;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, LOG_COLOR, LOG_LEVEL, LOG_LOCATION, LOG_TARGET, LOG_TIME, Opt,
    OptionParserMode, POSITIONAL, VERSION, option_long,
};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

use crate::detach_dm::dm_detach_all;
use crate::detach_loopback::loopback_detach_all;
use crate::detach_md::md_detach_all;
use crate::detach_swap::swapoff_all;
use crate::luo_util::{
    LuoSerialization, luo_parse_serialization, luo_preserve_fd_stores,
    luo_serialization_add_shutdown_timestamps,
};
use crate::umount::umount_all;

const SYNC_PROGRESS_ATTEMPTS: u32 = 3;
const SYNC_TIMEOUT_USEC: Usec = 10 * USEC_PER_SEC;
const DEFAULT_MINIMUM_UPTIME_USEC: Usec = 15 * USEC_PER_SEC;

struct Args {
    verb: String,
    exit_code: u8,
    timeout: Usec,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-shutdown"],
    abstract_: "Execute the final phase of system shutdown.",
    argspec: &["reboot|poweroff|halt|kexec|exit"],
    man_pages: &["systemd-shutdown(8)"],
    ..CommandDescription::EMPTY
})];

// Note: when new options are added here, also add them to the exclusion list in proc_cmdline.rs!
const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    INTROSPECT_CLI,
    LOG_LEVEL,
    LOG_TARGET,
    LOG_COLOR.optional_arg(),
    LOG_LOCATION.optional_arg(),
    LOG_TIME.optional_arg(),
    option_long("exit-code", "N", "Exit code for reboot/kexec"),
    option_long("timeout", "TIME", "Overall shutdown timeout"),
    sd_shared::options::option_positional(),
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// A switch of the log, which is turned on without an argument.
fn parse_log_switch(arg: Option<&str>, what: &str, set: fn(bool)) {
    match arg.map(|arg| (arg, parse_boolean(arg))) {
        Some((arg, Err(e))) => {
            log_warning_errno!(e, "Failed to parse {what} setting {arg}, ignoring");
        }
        Some((_, Ok(b))) => set(b),
        None => set(true),
    }
}

/// None if there is nothing left to do. The interface is that the verb must stay in `argv[1]`, any
/// extra positional arguments are warned about and ignored.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Args, Vec<OsString>)>> {
    let mut verb = None;
    let mut exit_code = 0;
    let mut timeout = DEFAULT_TIMEOUT_USEC;

    let mut opts = CLI
        .option_parser(argv)
        .mode(OptionParserMode::ReturnPositionalArgs);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            "log-level" => {
                if let Err(e) = log_set_max_level_from_string(opts.arg()) {
                    log_warning_errno!(e, "Failed to parse log level {}, ignoring", opts.arg());
                }
            }
            "log-target" => {
                if let Err(e) = log_set_target_from_string(opts.arg()) {
                    log_warning_errno!(e, "Failed to parse log target {}, ignoring", opts.arg());
                }
            }
            "log-color" => parse_log_switch(opts.optional_arg(), "log color", log_show_color),
            "log-location" => {
                parse_log_switch(opts.optional_arg(), "log location", log_show_location);
            }
            "log-time" => parse_log_switch(opts.optional_arg(), "log time", log_show_time),
            "exit-code" => match safe_atou8(opts.arg()) {
                Ok(n) => exit_code = n,
                Err(e) => {
                    log_warning_errno!(e, "Failed to parse exit code {}, ignoring", opts.arg());
                }
            },
            "timeout" => match parse_sec(opts.arg()) {
                Ok(t) => timeout = t,
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse shutdown timeout {}, ignoring",
                        opts.arg()
                    );
                }
            },
            POSITIONAL => {
                if verb.is_none() {
                    verb = Some(opts.arg().to_owned());
                } else {
                    log_warning!("Got extraneous argument, ignoring.");
                }
            }
            _ => {} // The table has nothing else.
        }
    }

    let Some(verb) = verb else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Verb argument missing."
        ));
    };
    let args = Args {
        verb,
        exit_code,
        timeout,
    };
    Ok(Some((args, opts.into_argv())))
}

fn switch_root_initramfs() -> Result {
    // Do not detach the old root, because /run/initramfs/shutdown needs to access it.
    //
    // Disable sync() during switch-root, we after all sync'ed here plenty, and a dumb sync (as
    // opposed to the one here that looks at progress) would defeat much of our efforts here. As the
    // new root will be /run/initramfs/, it is not necessary to mount /run/ recursively.
    switch_root(
        "/run/initramfs",
        Some("/oldroot"),
        SwitchRootFlags::DONT_SYNC,
    )
}

/// Whether less is dirty than before, according to /proc/meminfo.
fn sync_making_progress(prev_dirty: &mut u64) -> Result<bool> {
    let text = std::fs::read_to_string("/proc/meminfo")
        .map_err(|e| log_warning_errno!(e, "Failed to open /proc/meminfo"))?;

    let mut val: u64 = 0;
    for line in text.lines() {
        if !["NFS_Unstable:", "Writeback:", "Dirty:"]
            .iter()
            .any(|field| first_word(line, field).is_some())
        {
            continue;
        }
        let n: u64 = line
            .split_ascii_whitespace()
            .nth(1)
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| log_warning_errno!(Errno::EIO, "Failed to parse /proc/meminfo field"))?;
        val = val.wrapping_add(n);
    }

    let r = *prev_dirty > val;
    *prev_dirty = val;
    Ok(r)
}

/// Syncs one file system or device, or everything, unless that stalls. The sync can hang, hence it
/// happens in a child process whose progress we monitor.
pub(crate) fn sync_with_progress(fd: Option<BorrowedFd<'_>>) -> Result {
    let mut path = None;
    let pidref = match fd {
        Some(fd) => {
            let pidref = asynchronous_fsync(fd)
                .map_err(|e| log_error_errno!(e, "Failed to fork fsync()"))?;
            path = fd_get_path(fd).ok();
            pidref
        }
        None => {
            asynchronous_sync_pidref().map_err(|e| log_error_errno!(e, "Failed to fork sync()"))?
        }
    };

    let what = path.as_deref().unwrap_or("filesystems and block devices");
    log_info!("Syncing {what}.");

    let mut dirty = u64::MAX;
    let mut checks = 0;
    while checks < SYNC_PROGRESS_ATTEMPTS {
        let e = match pidref_wait_for_terminate_full(&pidref, SYNC_TIMEOUT_USEC) {
            Ok(si) if si.code == libc::CLD_EXITED && si.status == libc::EXIT_SUCCESS => {
                return Ok(());
            }
            Ok(_) => Errno::EPROTO,
            Err(e) => e,
        };
        if e != Errno::ETIMEDOUT {
            return Err(log_error_errno!(e, "Failed to sync {what}"));
        }

        if sync_making_progress(&mut dirty) == Ok(true) {
            checks = 0;
        }
        checks += 1;
    }

    let e = log_error_synthetic!(
        Errno::ETIMEDOUT,
        "Syncing {what} - timed out, issuing SIGKILL to PID {}.",
        pidref.pid
    );
    let _ = pidref_kill(&pidref, libc::SIGKILL);
    Err(e)
}

/// Makes the kernel show messages of this and more important levels on the console.
fn bump_sysctl_printk_log_level(min_level: i32) {
    if sysctl_printk_read().is_ok_and(|current| current < min_level + 1) {
        let _ = sysctl_printk_write(min_level + 1);
    }
}

fn init_watchdog() {
    // We do not insist on $WATCHDOG_PID being set because old versions didn't set it at all, and we
    // want to retain some basic compatibility between an old service manager and a new shutdown
    // binary. If it is set we'll insist on it being set to 1 however.
    if let Some(s) = secure_getenv("WATCHDOG_PID") {
        match parse_pid(&s) {
            Err(e) => {
                log_warning_errno_field!(e, "Failed to parse $WATCHDOG_PID, ignoring: {s}");
            }
            Ok(pid) if pid != getpid_cached() => {
                log_warning!(
                    "$WATCHDOG_PID set, but not to {}, skipping watchdog logic.",
                    getpid_cached()
                );
                return;
            }
            Ok(_) => {}
        }
    }

    if let Some(s) = secure_getenv("WATCHDOG_DEVICE") {
        watchdog_set_device(Some(&s));
    }

    if let Some(s) = secure_getenv("WATCHDOG_USEC") {
        match safe_atou64(&s) {
            Err(e) => {
                log_warning_errno!(e, "Failed to parse watchdog timeout '{s}', ignoring");
            }
            Ok(usec) => {
                let _ = watchdog_setup(usec);
            }
        }
    }
}

/// Notifies the VMM or container manager of the desired mode of reboot and the boot parameter.
fn notify_supervisor(args: &Args) {
    let reboot_parameter = read_reboot_parameter().unwrap_or_else(|e| {
        if e != Errno::ENOENT {
            log_debug_errno!(e, "Failed to read reboot parameter, ignoring");
        }
        None
    });

    let mut state = format!(
        "EXIT_STATUS={}\nX_SYSTEMD_SHUTDOWN={}",
        args.exit_code, args.verb
    );
    if let Some(p) = reboot_parameter {
        state.push_str("\nX_SYSTEMD_REBOOT_PARAMETER=");
        state.push_str(&p);
    }
    let _ = sd_notify(false, &state);
}

fn sleep_until_minimum_uptime() {
    let mut minimum_uptime_usec = DEFAULT_MINIMUM_UPTIME_USEC;

    if let Some(e) = secure_getenv("MINIMUM_UPTIME_USEC") {
        match safe_atou64(&e) {
            Ok(usec) => minimum_uptime_usec = usec,
            Err(r) => {
                log_warning_errno_field!(r, "Failed to parse $MINIMUM_UPTIME_USEC, ignoring: {e}");
            }
        }
    } else if detect_virtualization() != Ok(Virtualization::None) {
        // Unlike in containers and VMs, on bare metal the screen output isn't flushed out before we
        // reboot, as real PC firmwares don't do that. An explicit configuration overrides this.
        return;
    }

    if minimum_uptime_usec == 0 {
        return;
    }

    loop {
        let n = now(libc::CLOCK_BOOTTIME);
        if n >= minimum_uptime_usec {
            break;
        }

        let m = minimum_uptime_usec - n;
        log_notice!(
            "Delaying shutdown for {}, in order to reach minimum uptime of {}.",
            format_timespan(m, USEC_PER_SEC),
            format_timespan(minimum_uptime_usec, USEC_PER_SEC)
        );

        // Show the message again every 3s, as a progress indicator.
        let _ = usleep_safe(m.min(3 * USEC_PER_SEC));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Command {
    Reboot,
    PowerOff,
    Halt,
    Kexec,
    Exit,
}

impl Command {
    fn from_verb(verb: &str) -> Option<Self> {
        Some(match verb {
            "reboot" => Self::Reboot,
            "poweroff" => Self::PowerOff,
            "halt" => Self::Halt,
            "kexec" => Self::Kexec,
            "exit" => Self::Exit,
            _ => return None,
        })
    }
}

/// What still pins resources.
#[derive(Clone, Copy)]
struct Needs {
    umount: bool,
    swapoff: bool,
    loop_detach: bool,
    dm_detach: bool,
    md_detach: bool,
}

impl Needs {
    fn any(&self) -> bool {
        self.umount || self.swapoff || self.loop_detach || self.dm_detach || self.md_detach
    }

    fn describe(&self) -> String {
        [
            (self.umount, " file systems,"),
            (self.swapoff, " swap devices,"),
            (self.loop_detach, " loop devices,"),
            (self.dm_detach, " DM devices,"),
            (self.md_detach, " MD devices,"),
        ]
        .into_iter()
        .filter_map(|(need, what)| need.then_some(what))
        .collect()
    }
}

/// The words for one kind of resource in the messages about it.
struct Words {
    start: &'static str,
    done: &'static str,
    left: (&'static str, &'static str),
    failed: &'static str,
}

/// Reports how many things of a kind are left, and forgets about it if there is none.
fn detach(need: &mut bool, words: &Words, f: impl FnOnce() -> Result<usize>) {
    if !*need {
        return;
    }
    log_info!("{}", words.start);
    match f() {
        Ok(0) => {
            *need = false;
            log_info!("{}", words.done);
        }
        Ok(n) => {
            let (what, verb) = words.left;
            log_info!("Not all {what} {verb}, {n} left.");
        }
        Err(e) => {
            log_error_errno!(e, "{}", words.failed);
        }
    }
}

/// Unmounts all mount points, and detaches swaps, loopback, MD and DM devices, as long as that gets
/// us anywhere.
fn detach_everything(cgroup: Option<&str>, in_container: bool, can_exitrd: bool) -> Needs {
    let mut need = Needs {
        umount: !in_container,
        swapoff: !in_container,
        loop_detach: !in_container,
        dm_detach: !in_container,
        md_detach: !in_container,
    };
    let mut last_try = false;

    loop {
        let mut changed = false;

        let _ = watchdog_ping();

        // Trim the cgroup tree on each iteration so that we leave an empty cgroup tree around, so
        // that container managers get a nice notify event when we are down.
        if let Some(cgroup) = cgroup {
            let _ = cg_trim(cgroup, false);
        }

        let words = Words {
            start: "Unmounting file systems.",
            done: "All filesystems unmounted.",
            left: ("file systems", "unmounted"),
            failed: "Unable to unmount file systems",
        };
        detach(&mut need.umount, &words, || {
            umount_all(&mut changed, last_try)
        });
        let words = Words {
            start: "Deactivating swaps.",
            done: "All swaps deactivated.",
            left: ("swaps", "deactivated"),
            failed: "Unable to deactivate swaps",
        };
        detach(&mut need.swapoff, &words, || swapoff_all(&mut changed));
        let words = Words {
            start: "Detaching loop devices.",
            done: "All loop devices detached.",
            left: ("loop devices", "detached"),
            failed: "Unable to detach loop devices",
        };
        detach(&mut need.loop_detach, &words, || {
            loopback_detach_all(&mut changed, last_try)
        });
        let words = Words {
            start: "Stopping MD devices.",
            done: "All MD devices stopped.",
            left: ("MD devices", "stopped"),
            failed: "Unable to stop MD devices",
        };
        detach(&mut need.md_detach, &words, || {
            md_detach_all(&mut changed, last_try)
        });
        let words = Words {
            start: "Detaching DM devices.",
            done: "All DM devices detached.",
            left: ("DM devices", "detached"),
            failed: "Unable to detach DM devices",
        };
        detach(&mut need.dm_detach, &words, || {
            dm_detach_all(&mut changed, last_try)
        });

        if !need.any() {
            log_info!("All filesystems, swaps, loop devices, MD devices and DM devices detached.");
            return need;
        }

        if !changed && !last_try && !can_exitrd {
            // There are things we cannot get rid of. Loop one more time in which we will log with
            // higher priority to inform the user. We don't need to do this if there is an exitrd to
            // switch to, because that one is likely to get rid of the remaining mounts. If not, it
            // will log about them.
            last_try = true;
            continue;
        }

        if !changed {
            log_info!("Cannot finalize remaining{} continuing.", need.describe());
            return need;
        }

        log_debug!(
            "Couldn't finalize remaining {} trying again.",
            need.describe()
        );
    }
}

/// Continues in the exitrd, and only returns if that fails.
fn enter_exitrd(mut argv: Vec<OsString>) {
    if let Err(e) = switch_root_initramfs() {
        log_error_errno!(e, "Failed to switch root to \"/run/initramfs\"");
        return;
    }

    if let Some(first) = argv.first_mut() {
        *first = "/shutdown".into();
    }
    // An argument with a NUL byte in it cannot come from execve().
    let argv: Vec<_> = argv
        .into_iter()
        .filter_map(|a| CString::new(a.into_vec()).ok())
        .collect();

    let _ = nix::unistd::setsid();
    // Preserve a graphical splash retained across the exitrd handoff.
    let _ = make_console_stdio(false);

    log_info!("Successfully changed into root pivot.\nEntering exitrd...");

    let Err(e) = nix::unistd::execv(c"/shutdown", &argv);

    // The exitrd could not take over. Make subsequent diagnostics visible again.
    let _ = make_console_stdio(true);
    log_error_errno!(e, "Failed to execute shutdown binary");
}

/// The last system call. Returns the exit status in a container, where it may not be permitted.
fn invoke_reboot(
    cmd: Command,
    in_container: bool,
    luo_serialization: &LuoSerialization,
) -> Result<i32> {
    // Has to stay open until kexec.
    let mut _luo_session_fd: Option<OwnedFd> = None;

    if cmd == Command::Kexec && !in_container {
        // Preserve fd stores via the kernel Live Update Orchestrator before kexec.
        _luo_session_fd = luo_preserve_fd_stores(luo_serialization).ok().flatten();

        log_info!("Rebooting with kexec.");

        // If we are still running afterwards, then the kexec can't have worked.
        let _ = kexec();
    }

    let howto = match cmd {
        Command::Reboot | Command::Kexec => {
            let _ = reboot_with_parameter(RebootFlags::LOG);
            log_info!("Rebooting.");
            libc::RB_AUTOBOOT
        }
        // We cannot exit on the host, fall back on another method.
        Command::PowerOff | Command::Exit => {
            log_info!("Powering off.");
            libc::RB_POWER_OFF
        }
        Command::Halt => {
            log_info!("Halting system.");
            libc::RB_HALT_SYSTEM
        }
    };

    // SAFETY: takes a number only, and everything is synced and unmounted.
    let r = Errno::result(unsafe { libc::reboot(howto) });
    match r {
        Err(e) if errno_is_privilege(e) && in_container => {
            // We are in a container and lack CAP_SYS_BOOT. Our exit will kill it for good.
            log_info!("Exiting container.");
            Ok(0)
        }
        r => Err(log_error_errno!(
            r.err().unwrap_or(Errno::UnknownErrno),
            "Failed to invoke reboot()"
        )),
    }
}

/// What PID 1 does. Does not return unless in a container.
fn shutdown(
    args: &Args,
    argv: Vec<OsString>,
    mut luo_serialization: LuoSerialization,
    shutdown_late_start: &DualTimestamp,
) -> Result<i32> {
    let _ = log_open();

    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o022));

    let Some(cmd) = Command::from_verb(&args.verb) else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Unknown action '{}'.",
            args.verb
        ));
    };

    let cgroup = cg_get_root_path().ok();
    let in_container = detect_container().is_ok_and(|v| v != Virtualization::None);

    // If the log goes to the kernel log, and if we are not running from a container, then make
    // the kernel show "info" messages on the console, unless it does already.
    if !in_container
        && matches!(
            log_get_target(),
            LogTarget::Auto | LogTarget::JournalOrKmsg | LogTarget::SyslogOrKmsg | LogTarget::Kmsg
        )
    {
        bump_sysctl_printk_log_level(LOG_WARNING);
    }

    init_watchdog();

    // Lock us into memory. If the first call fails, don't attempt it again.
    if safe_mlockall(libc::MCL_FUTURE | libc::MCL_ONFAULT).is_ok() {
        // SAFETY: takes flags only.
        let _ = unsafe { libc::mlockall(libc::MCL_CURRENT) };
    }

    // We need to make mounts private so that we can MS_MOVE in umount_all(). The kernel does not
    // allow MS_MOVE when parent mountpoints have shared propagation.
    if let Err(e) = nix::mount::mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None::<&str>,
    ) {
        log_warning_errno!(e, "Failed to make mounts private, ignoring");
    }

    // Synchronize everything that is not written to disk yet at this point already. This is a good
    // idea so that slow IO is processed here already and the final process killing spree is not
    // impacted by processes desperately trying to sync IO to disk within their timeout. Do not
    // remove this sync, data corruption will result.
    if !in_container {
        let _ = sync_with_progress(None);
    }

    disable_coredumps();
    let _ = disable_binfmt();

    log_info!("Sending SIGTERM to remaining processes...");
    let _ = broadcast_signal(libc::SIGTERM, true, true, args.timeout);

    log_info!("Sending SIGKILL to remaining processes...");
    let _ = broadcast_signal(libc::SIGKILL, true, false, args.timeout);

    let can_exitrd = !in_container
        && !in_initrd()
        && access("/run/initramfs/shutdown", AccessFlags::X_OK).is_ok();
    let need = detach_everything(cgroup.as_deref(), in_container, can_exitrd);

    // The watchdog is explicitly not stopped here. It remains active to guard against any issues
    // during the rest of the shutdown sequence.
    watchdog_close(false);
    watchdog_set_device(None);

    let _ = execute_directories(
        "system-shutdown",
        &[SYSTEM_SHUTDOWN_PATH],
        DEFAULT_TIMEOUT_USEC,
        None,
        &[String::new(), args.verb.clone()],
        &[],
        ExecDirFlags::PARALLEL | ExecDirFlags::IGNORE_ERRORS,
    );

    let _ = rlimit_nofile_safe();

    if can_exitrd {
        enter_exitrd(argv);
    }

    if need.any() {
        log_error!("Unable to finalize remaining{} ignoring.", need.describe());
    }

    // The kernel will automatically flush ATA disks and suchlike on reboot(), but the file systems
    // need to be sync'ed explicitly in advance. So let's do this here, but not needlessly slow down
    // containers. We sync'ed things already once above, but we did some more work since then which
    // might have caused IO. Do not remove this sync, data corruption will result.
    if !in_container {
        let _ = sync_with_progress(None);
    }

    notify_supervisor(args);

    sleep_until_minimum_uptime();

    // This is conceptually where shutdown is complete and only the final syscall to bring the
    // machine down is left.
    let shutdown_late_finish = DualTimestamp::now();
    let _ = luo_serialization_add_shutdown_timestamps(
        &mut luo_serialization,
        shutdown_late_start,
        &shutdown_late_finish,
    );

    if cmd == Command::Exit && in_container {
        log_info!("Exiting container.");
        return Ok(args.exit_code.into());
    }

    invoke_reboot(cmd, in_container, &luo_serialization)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    // LUO will preserve these across kexec.
    let shutdown_late_start = DualTimestamp::now();

    // If PID 1 passed us a LUO serialization, parse it first so we know which fds to keep open.
    let luo_serialization = luo_parse_serialization().unwrap_or_default();

    // Close random fds we might have got passed, just for paranoia, before we open any new fds, for
    // example for logging. After all this tool's purpose is about detaching any pinned resources,
    // and open file descriptors are the primary way to pin resources.
    let _ = close_all_fds(&luo_serialization.fds);

    // The original systemd process passes its log target in through a command line argument, which
    // overrides this default. Never log to the journal or syslog, as these logging daemons are
    // either already dead or will die very soon.
    log_set_target(LogTarget::Console);
    log_set_prohibit_ipc(true);
    log_parse_environment();

    let r = parse_argv(argv);
    if getpid_cached() != 1 {
        // Either we hit an error, or were called with an option that was handled, or it looks like
        // we're being asked to do some real work, but we should do that only as part of the real
        // shutdown sequence.
        return match r? {
            None => Ok(0),
            Some(_) => Err(log_error_synthetic!(
                Errno::EINVAL,
                "Not executed by init (PID 1). Refusing to operate."
            )),
        };
    }

    log_set_always_reopen_console(true);

    // Re-enable reboot on Ctrl-Alt-Delete, so that if anything below stalls, or an error is
    // encountered and we freeze(), the user can still initiate a force reboot through the kernel.
    let _ = nix::sys::reboot::set_cad_enabled(true);

    let r = match r {
        Ok(None) => Ok(()),
        Err(e) => Err(e),
        Ok(Some((args, argv))) => {
            match shutdown(&args, argv, luo_serialization, &shutdown_late_start) {
                Ok(status) => return Ok(status),
                Err(e) => Err(e),
            }
        }
    };

    // Do not leave a graphical splash covering the fatal error before freezing.
    let _ = make_console_stdio(true);

    match r {
        Ok(()) => log_struct!(
            LOG_EMERG,
            ["MESSAGE_ID" => SD_MESSAGE_SHUTDOWN_ERROR],
            "Non-shutdown operation requested, cannot operate."
        ),
        Err(e) => {
            log_struct_errno!(
                LOG_EMERG,
                e,
                ["MESSAGE_ID" => SD_MESSAGE_SHUTDOWN_ERROR],
                "Critical error while doing system shutdown"
            );
        }
    }
    freeze();
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
