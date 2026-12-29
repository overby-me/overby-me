//! `src/core/main.c`: the program `systemd`, as the first process of the system or the manager of a
//! user.
//!
//! There is no `fn main()`, since the Rust runtime does things before it that PID 1 cannot afford:
//! it aborts if there is no /dev/null yet to stand in for a missing console, and changes signal
//! handlers.

#![cfg_attr(not(test), no_main)]

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libapparmor.so.1", "libcryptsetup.so.12", "libmount.so.1", "libselinux.so.1";
    suggested: "libcrypto.so.4", "libpcre2-8.so.0";
}

#[path = "main/arguments.rs"]
mod arguments;
#[path = "main/execute_again.rs"]
mod execute_again;
#[path = "main/limits.rs"]
mod limits;
#[path = "main/listen_fds.rs"]
mod listen_fds;
#[path = "main/shutdown.rs"]
mod shutdown;
#[path = "main/startup.rs"]
mod startup;

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::os::unix::ffi::OsStrExt;

use sd_basic::ansi_color::{ANSI_HIGHLIGHT_RED, ANSI_NORMAL, colors_enabled};
use sd_basic::argv_util::{invoked_by_systemd, set_program_name};
use sd_basic::cgroup_util::cg_has_legacy;
use sd_basic::config::SYSTEMD_BINARY_PATH;
use sd_basic::constants::SIGNALS_IGNORE;
use sd_basic::fd_util::make_null_stdio;
use sd_basic::fdset::FdSet;
use sd_basic::initrd_util::in_initrd;
use sd_basic::label_util::mac_init;
use sd_basic::libmount_util::dlopen_libmount;
use sd_basic::log::{
    LOG_DEBUG, LOG_EMERG, LOG_INFO, LogTarget, log_close, log_open, log_parse_environment,
    log_set_always_reopen_console, log_set_prohibit_ipc, log_set_target, log_set_target_and_open,
    log_set_upgrade_syslog_to_journal, log_show_color,
};
use sd_basic::mount_setup::{mount_setup, mount_setup_early};
use sd_basic::process_util::proc_set_comm;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_daemon::{sd_booted, sd_notify};
use sd_basic::sd_messages::{
    SD_MESSAGE_CORE_FD_SET_FAILED, SD_MESSAGE_CORE_ISOLATE_TARGET_FAILED,
    SD_MESSAGE_CORE_MANAGER_ALLOCATE, SD_MESSAGE_CORE_PID1_ENVIRONMENT,
    SD_MESSAGE_CORE_START_TARGET_FAILED,
};
use sd_basic::selinux_util::mac_selinux_finish;
use sd_basic::signal_util::{ignore_signals, reset_all_signal_handlers};
use sd_basic::special::{SPECIAL_DEFAULT_TARGET, SPECIAL_INITRD_TARGET, SPECIAL_RESCUE_TARGET};
use sd_basic::time::{DualTimestamp, USEC_PER_MSEC, format_timespan, now};
use sd_basic::unit_def::JobMode;
use sd_basic::virt::{in_container, running_in_chroot};
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_full, log_full_errno, log_info,
    log_struct_errno, log_warning_errno,
};
use sd_shared::build::version;
use sd_shared::pager::{pager_close, pager_open};
use sd_shared::verbs::Cli;
use systemd_core::clock_warp::clock_apply_epoch;
use systemd_core::crash_handler::{freeze_or_exit_or_reboot, install_panic_hook};
use systemd_core::dbus::{bus_manager_introspect_implementations, dump_bus_properties};
use systemd_core::efi_random::lock_down_efi_variables;
use systemd_core::job::JobType;
use systemd_core::kmod_setup::kmod_setup;
use systemd_core::load_fragment::unit_dump_config_items;
use systemd_core::luo::manager_luo_serialize_fd_stores;
use systemd_core::manager::{
    ListenFdsTag, Manager, ManagerObjective, ManagerTestRunFlags, ManagerTimestamp, WatchdogType,
    disable_printk_ratelimit, manager_add_job, manager_default_environment, manager_free,
    manager_get_watchdog, manager_load_startable_unit_or_warn, manager_new, manager_set_first_boot,
    manager_set_show_status, manager_set_switching_root, manager_set_unit_defaults,
    manager_set_watchdog, manager_set_watchdog_pretimeout_governor, manager_startup,
    manager_timestamp_initrd_mangle, manager_transient_environment_add,
};
use systemd_core::manager_dump::manager_test_summary;
use systemd_core::show_status::{ShowStatusFlags, status_printf};
use systemd_core::unit::unit_status_string;

use arguments::{Action, Arguments, COMMAND, OPTIONS};

/// `-Dfallback-default-target=`
const FALLBACK_DEFAULT_TARGET: &str = "graphical.target";

const EXIT_SUCCESS: i32 = 0;
const EXIT_FAILURE: i32 = 1;

fn is_pid1() -> bool {
    std::process::id() == 1
}

unsafe extern "C" {
    static environ: *const *const libc::c_char;
}

/// The environment as it is, also what is not UTF-8 or not an assignment.
#[expect(
    clippy::multiple_unsafe_ops_per_block,
    reason = "walks a list of C, where each step is only allowed because of the check before"
)]
fn copy_environ() -> Vec<CString> {
    let mut env = Vec::new();
    // SAFETY: a list of strings that ends with NULL, which nobody else changes meanwhile since there
    // is only one thread.
    unsafe {
        let mut p = environ;
        while !p.is_null() && !(*p).is_null() {
            env.push(CStr::from_ptr(*p).to_owned());
            p = p.add(1);
        }
    }
    env
}

fn cstring(s: impl AsRef<OsStr>) -> CString {
    // Arguments and paths come from the kernel or were validated, so there is no NUL.
    CString::new(s.as_ref().as_bytes()).unwrap_or_default()
}

/// Everything that has to be passed on between the steps, and to whoever comes after us.
struct Systemd {
    args: Arguments,
    argv: Vec<OsString>,
    /// The original environment block, for another init system.
    saved_env: Vec<CString>,
    /// What we got from the kernel or the initrd. 0 and infinity mean that they were not read yet.
    saved_rlimit_nofile: libc::rlimit,
    saved_rlimit_memlock: libc::rlimit,
    saved_ambient_set: u64,
    manager: Option<Box<Manager>>,
    fds: Option<FdSet>,
    switch_root_dir: Option<String>,
    switch_root_init: Option<String>,
    /// For the console in case we have to give up.
    error_message: Option<&'static str>,
    retval: i32,
}

/// Remembers what to tell if this is an error.
trait OrMessage<T> {
    fn or_message(self, slot: &mut Option<&'static str>, message: &'static str) -> Result<T>;
}

impl<T> OrMessage<T> for Result<T> {
    fn or_message(self, slot: &mut Option<&'static str>, message: &'static str) -> Result<T> {
        self.inspect_err(|_| *slot = Some(message))
    }
}

/// Settings that do not affect the manager itself, but what units have if they do not say otherwise.
fn set_manager_defaults(m: &mut Manager, args: &Arguments) {
    if let Err(e) = manager_set_unit_defaults(m, &args.defaults) {
        log_warning_errno!(e, "Failed to set manager defaults, ignoring");
    }
    manager_default_environment(m);
    if let Err(e) = manager_transient_environment_add(m, &args.default_environment) {
        log_warning_errno!(e, "Failed to add to transient environment, ignoring");
    }
}

fn set_manager_settings(m: &mut Manager, args: &Arguments) {
    m.confirm_spawn = args.confirm_spawn.clone();
    m.service_watchdogs = args.service_watchdogs;
    m.cad_burst_action = args.cad_burst_action;
    // Not the counters, or every daemon-reload would reset the limit.
    m.reload_reexec_ratelimit.interval = args.reload_limit_interval_sec;
    m.reload_reexec_ratelimit.burst = args.reload_limit_burst;
    m.event_loop_ratelimit.interval = args.event_loop_ratelimit_interval_sec;
    m.event_loop_ratelimit.burst = args.event_loop_ratelimit_burst;

    manager_set_watchdog(m, WatchdogType::Runtime, args.runtime_watchdog);
    manager_set_watchdog(m, WatchdogType::Reboot, args.reboot_watchdog);
    manager_set_watchdog(m, WatchdogType::Kexec, args.kexec_watchdog);
    manager_set_watchdog(m, WatchdogType::Pretimeout, args.pretimeout_watchdog);
    let governor = args.watchdog_pretimeout_governor.as_deref();
    if let Err(e) = manager_set_watchdog_pretimeout_governor(m, governor) {
        let governor = governor.unwrap_or("(null)");
        log_warning_errno!(
            e,
            "Failed to set watchdog pretimeout governor to '{governor}', ignoring"
        );
    }

    if let Some(show_status) = args.show_status {
        manager_set_show_status(m, show_status, "command line");
    }
    m.status_unit_format = args.status_unit_format;
    m.bpf.restrict_filesystem_access = args.restrict_filesystem_access;
}

/// The full command line is parsed much later. After switching root all of the setup has to be
/// done, even though something is deserialized then, too.
fn early_skip_setup_check(argv: &[OsString]) -> bool {
    let argv = argv.get(1..).unwrap_or_default();
    !argv.iter().any(|a| a == "--switched-root")
        && argv
            .iter()
            .any(|a| a == "--deserialize" || a.as_bytes().starts_with(b"--deserialize="))
}

impl Systemd {
    fn new(argv: Vec<OsString>, scope: RuntimeScope) -> Self {
        Self {
            args: Arguments::new(scope),
            argv,
            saved_env: copy_environ(),
            saved_rlimit_nofile: libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            },
            saved_rlimit_memlock: libc::rlimit {
                rlim_cur: libc::RLIM_INFINITY,
                rlim_max: libc::RLIM_INFINITY,
            },
            saved_ambient_set: 0,
            manager: None,
            fds: None,
            switch_root_dir: None,
            switch_root_init: None,
            error_message: None,
            retval: EXIT_FAILURE,
        }
    }

    fn safety_checks(&self) -> Result {
        let a = &self.args;
        let run = a.action == Action::Run;
        let error = |e: Errno, message: &str| {
            log_error!("{message}");
            Err(e)
        };

        if is_pid1() && !run {
            return error(Errno::EPERM, "Unsupported execution mode while PID 1.");
        }
        if is_pid1() && a.runtime_scope == RuntimeScope::User {
            return error(Errno::EPERM, "Can't run --user mode as PID 1.");
        }
        if run && a.runtime_scope == RuntimeScope::System && !is_pid1() {
            return error(Errno::EPERM, "Can't run system mode unless PID 1.");
        }
        if a.action == Action::Test && nix::unistd::geteuid().is_root() {
            return error(Errno::EPERM, "Don't run test mode as root.");
        }

        if !run {
            return Ok(());
        }
        if a.runtime_scope == RuntimeScope::System {
            if running_in_chroot() == Ok(true) {
                return error(
                    Errno::EOPNOTSUPP,
                    "Cannot be run in a chroot() environment.",
                );
            }
        } else if sd_booted() != Ok(true) {
            return error(
                Errno::EOPNOTSUPP,
                "Trying to run as user instance, but the system has not been booted with systemd.",
            );
        } else if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
            return error(
                Errno::EUNATCH,
                "Trying to run as user instance, but $XDG_RUNTIME_DIR is not set.",
            );
        }
        Ok(())
    }

    /// All descriptors that were passed to us, for units to claim them. These have `O_CLOEXEC` off,
    /// and everything of our own has it on, including the serialization.
    fn collect_fds(&mut self) -> Result<BTreeMap<i32, ListenFdsTag>> {
        let mut fds = FdSet::new_fill(Some(false))
            .map_err(|e| {
                log_struct_errno!(
                    LOG_EMERG,
                    e,
                    ["MESSAGE_ID" => SD_MESSAGE_CORE_FD_SET_FAILED],
                    "Failed to allocate fd set"
                )
            })
            .or_message(&mut self.error_message, "Failed to allocate fd set")?;
        let named_fds = listen_fds::collect_listen_fds_named(&mut fds);
        self.fds = Some(fds);
        Ok(named_fds)
    }

    fn do_queue_default_job(&mut self) -> Result {
        let Some(m) = self.manager.as_deref_mut() else {
            return Ok(());
        };
        let default_unit = self.args.default_unit.as_deref();
        let unit = default_unit.unwrap_or(if in_initrd() {
            SPECIAL_INITRD_TARGET
        } else {
            SPECIAL_DEFAULT_TARGET
        });

        // If nobody asked for this unit there are others to fall back to.
        let log_level = if default_unit.is_some() {
            sd_basic::log::LOG_ERR
        } else {
            LOG_INFO
        };
        let mut load = |unit| manager_load_startable_unit_or_warn(m, Some(unit), None, log_level);

        log_debug!("Activating default unit: {unit}");
        let mut target = load(unit);
        if target == Err(Errno::ENOENT) && default_unit.is_none() {
            let unit = if in_initrd() {
                SPECIAL_DEFAULT_TARGET
            } else {
                FALLBACK_DEFAULT_TARGET
            };
            log_info!("Falling back to {unit}.");
            target = load(unit);
        }
        if target.is_err() {
            log_info!("Falling back to {SPECIAL_RESCUE_TARGET}.");
            target = load(SPECIAL_RESCUE_TARGET);
        }
        let target = target.inspect_err(|e| {
            let masked = *e == Errno::ERFKILL;
            self.error_message = Some(if masked {
                "rescue.target masked"
            } else {
                "Failed to load rescue.target"
            });
        })?;

        let job = match manager_add_job(m, JobType::Start, target, JobMode::Isolate) {
            Err(e) if e.errno() == Errno::EPERM => {
                let message = e.bus_error_message();
                log_debug!("Default target could not be isolated, starting instead: {message}");
                manager_add_job(m, JobType::Start, target, JobMode::Replace).map_err(|e| {
                    self.error_message = Some("Failed to start default target");
                    let message = e.bus_error_message();
                    sd_basic::log_struct!(
                        LOG_EMERG,
                        ["MESSAGE_ID" => SD_MESSAGE_CORE_START_TARGET_FAILED],
                        "Failed to start default target: {message}"
                    );
                    e.errno()
                })?
            }
            Err(e) => {
                self.error_message = Some("Failed to isolate default target");
                let message = e.bus_error_message();
                sd_basic::log_struct!(
                    LOG_EMERG,
                    ["MESSAGE_ID" => SD_MESSAGE_CORE_ISOLATE_TARGET_FAILED],
                    "Failed to isolate default target: {message}"
                );
                return Err(e.errno());
            }
            Ok(job) => job,
        };
        if let Some(job) = job {
            let (kind, unit) = (m[job].job_type(), m[job].unit);
            log_info!(
                "Queued {kind} job for default target {}.",
                unit_status_string(m, unit)
            );
        }
        Ok(())
    }

    /// Before the configuration and the command line are read: the API file systems and everything
    /// that logging and the security modules need. Returns the timestamps of loading the policies.
    fn initialize_pid1(&mut self, skip_setup: bool, t: &mut Timestamps) -> Result {
        let mut loaded_policy = false;

        // SAFETY: does not fail.
        unsafe { libc::umask(0) };

        // The journal is not running yet, even though its socket may exist.
        log_set_prohibit_ipc(true);

        // Also in children right before execve(), where standard error belongs to the service already.
        log_set_always_reopen_console(true);

        if in_container() {
            log_set_target_and_open(LogTarget::Console);
            log_set_target(LogTarget::Journal);
            // The kernel started a while ago.
            t.kernel = DualTimestamp::NULL;
        } else {
            log_set_target_and_open(LogTarget::Kmsg);
            if in_initrd() {
                t.initrd = t.userspace;
            }
            if !skip_setup {
                mount_setup_early().or_message(
                    &mut self.error_message,
                    "Failed to mount early API filesystems",
                )?;
            }

            // Now that there may be /proc/cmdline and /dev/kmsg.
            log_parse_environment();
            let _ = log_open();

            if !skip_setup {
                disable_printk_ratelimit();
                t.security_start = DualTimestamp::now();
                loaded_policy = startup::initialize_security(&mut self.error_message)?;
                t.security_finish = DualTimestamp::now();
            }
            mac_init().or_message(&mut self.error_message, "Failed to initialize MAC support")?;

            if !skip_setup {
                startup::initialize_clock_timewarp();
            }
            clock_apply_epoch(!skip_setup);

            // Not opened yet: the kernel command line may redirect it elsewhere, and there could still
            // be the journal of the initrd.
            log_set_target(LogTarget::JournalOrKmsg);
        }

        limits::initialize_coredump(skip_setup);

        startup::fixup_environment()
            .map_err(|e| {
                log_struct_errno!(
                    LOG_EMERG,
                    e,
                    ["MESSAGE_ID" => SD_MESSAGE_CORE_PID1_ENVIRONMENT],
                    "Failed to fix up PID 1 environment"
                )
            })
            .or_message(&mut self.error_message, "Failed to fix up PID1 environment")?;

        // Knows $TERM now.
        log_show_color(colors_enabled());

        if let Err(e) = make_null_stdio() {
            log_warning_errno!(
                e,
                "Failed to redirect standard streams to /dev/null, ignoring"
            );
        }

        if !skip_setup {
            let _ = kmod_setup();
        }
        mount_setup(loaded_policy, skip_setup)
            .or_message(&mut self.error_message, "Failed to mount API filesystems")?;

        // Now that efivarfs is there.
        lock_down_efi_variables();
        Ok(())
    }

    /// All that does not need a manager. `None` if that was not asked for.
    fn dump(&mut self) -> Option<Result> {
        let program = Cli {
            items: COMMAND,
            options: OPTIONS,
        };
        let print = |s: &str| {
            use std::io::Write;
            // Whoever reads this may have seen enough.
            let mut stdout = sd_basic::stdio::stdout();
            let _ = stdout.write_all(s.as_bytes()).and_then(|()| stdout.flush());
        };
        let mut out = String::new();
        let r = match self.args.action {
            Action::Run | Action::Test => return None,
            Action::Help => program
                .command_print_help_name("systemd", Some(self.args.pager_flags))
                .map(drop),
            Action::Version => {
                version();
                Ok(())
            }
            Action::IntrospectCli => program
                .introspect_cli(sd_varlink::json::FormatFlags::OFF)
                .map(drop),
            Action::DumpConfigurationItems => {
                unit_dump_config_items(&mut out);
                print(&out);
                Ok(())
            }
            Action::DumpBusProperties => {
                dump_bus_properties(&mut out);
                print(&out);
                Ok(())
            }
            Action::BusIntrospect => {
                let r = bus_manager_introspect_implementations(&mut out, &self.args.bus_introspect);
                print(&out);
                r
            }
        };
        self.retval = if r.is_ok() {
            EXIT_SUCCESS
        } else {
            EXIT_FAILURE
        };
        Some(r)
    }

    /// `run_systemd()` up to its `finish` label. Returns the objective that ended the main loop, and
    /// `Ok` if we did not get there.
    fn run(&mut self) -> Result<ManagerObjective> {
        let mut t = Timestamps {
            kernel: DualTimestamp::from_monotonic(0),
            userspace: DualTimestamp::now(),
            ..Default::default()
        };
        let mut skip_setup = early_skip_setup_check(&self.argv);

        // After reexecution we are called systemd even if it was /sbin/init at first, so do that right
        // away.
        set_program_name(c"systemd");
        let _ = proc_set_comm("systemd");

        // If the user says "syslog", that is the journal.
        log_set_upgrade_syslog_to_journal(true);

        if is_pid1() {
            self.initialize_pid1(skip_setup, &mut t)?;
        } else {
            t.kernel = DualTimestamp::NULL;
            if invoked_by_systemd() {
                log_set_always_reopen_console(true);
                log_set_target_and_open(LogTarget::Auto);
            }
            mac_init().or_message(&mut self.error_message, "Failed to initialize MAC support")?;
        }

        // To reset them for whoever comes after us.
        self.save_rlimits();

        // From before we were executed again.
        let _ = reset_all_signal_handlers();
        if is_pid1() || invoked_by_systemd() {
            let _ = ignore_signals(&SIGNALS_IGNORE);
        }

        self.args
            .parse_configuration(&self.saved_rlimit_nofile, &self.saved_rlimit_memlock);
        self.args.parse_argv(&mut self.argv).or_message(
            &mut self.error_message,
            "Failed to parse command line arguments",
        )?;
        self.safety_checks()?;

        let action = self.args.action;
        if matches!(
            action,
            Action::Test
                | Action::DumpConfigurationItems
                | Action::DumpBusProperties
                | Action::BusIntrospect
        ) {
            pager_open(self.args.pager_flags);
        }
        if action != Action::Run {
            skip_setup = true;
        }
        if let Some(r) = self.dump() {
            return r.map(|()| ManagerObjective::Ok);
        }

        // Out of the way, so that we do not block unmounts.
        nix::unistd::chdir("/")?;

        let mut named_listen_fds = BTreeMap::new();
        if action == Action::Run {
            if !skip_setup {
                startup::apply_clock_update(&self.args);
                startup::cmdline_take_random_seed(&self.args);
            }
            limits::initialize_core_pattern(&self.args, skip_setup);
            startup::apply_protect_system(&self.args, skip_setup);

            // Our own descriptors would be taken for ones that were passed to us, and disturb what is
            // done to the terminal.
            log_close();
            named_listen_fds = self.collect_fds()?;
            startup::setup_console_terminal(&self.args, skip_setup);
            let _ = log_open();
        }

        let first_boot = startup::log_execution_mode(&self.args);

        if cg_has_legacy()
            .or_message(&mut self.error_message, "Failed to check cgroup hierarchy")?
        {
            log_full!(
                LOG_EMERG,
                "Detected cgroup v1 hierarchy at /sys/fs/cgroup/, which is no longer supported by current version of \
                 systemd.\nPlease instruct your initrd to mount cgroup v2 (unified) hierarchy,\npossibly by removing \
                 any stale kernel command line options, such as:\n  systemd.legacy_systemd_cgroup_controller=1\n  \
                 systemd.unified_cgroup_hierarchy=0"
            );
            self.error_message =
                Some("Detected unsupported legacy cgroup hierarchy, refusing execution");
            return Err(Errno::EPROTO);
        }

        // We can do without, but not with a broken one.
        match dlopen_libmount(LOG_DEBUG) {
            Ok(()) | Err(Errno::EOPNOTSUPP) => {}
            r => r.or_message(&mut self.error_message, "Failed to load libmount.so")?,
        }

        self.initialize_runtime(skip_setup, first_boot)?;

        let flags = if action == Action::Test {
            ManagerTestRunFlags::FULL
        } else {
            ManagerTestRunFlags::empty()
        };
        let mut m = manager_new(self.args.runtime_scope, flags)
            .map_err(|e| {
                log_struct_errno!(
                    LOG_EMERG,
                    e,
                    ["MESSAGE_ID" => SD_MESSAGE_CORE_MANAGER_ALLOCATE],
                    "Failed to allocate manager object"
                )
            })
            .or_message(&mut self.error_message, "Failed to allocate manager object")?;

        let mangle = manager_timestamp_initrd_mangle;
        m.timestamps[ManagerTimestamp::Kernel as usize] = t.kernel;
        m.timestamps[ManagerTimestamp::Initrd as usize] = t.initrd;
        m.timestamps[ManagerTimestamp::Userspace as usize] = t.userspace;
        m.timestamps[mangle(ManagerTimestamp::SecurityStart) as usize] = t.security_start;
        m.timestamps[mangle(ManagerTimestamp::SecurityFinish) as usize] = t.security_finish;
        m.saved_ambient_set = self.saved_ambient_set;

        set_manager_defaults(&mut m, &self.args);
        set_manager_settings(&mut m, &self.args);
        manager_set_first_boot(&mut m, first_boot);
        manager_set_switching_root(&mut m, self.args.switched_root);
        let m = self.manager.insert(m);

        let queue_default_job = self.args.serialization.is_none() || self.args.switched_root;
        let before_startup = now(libc::CLOCK_MONOTONIC);

        // This closes everything that no unit claims.
        manager_startup(
            m,
            self.args.serialization.take(),
            self.fds.take(),
            named_listen_fds,
            None,
        )
        .or_message(&mut self.error_message, "Failed to start up manager")?;

        if queue_default_job {
            self.do_queue_default_job()?;
        }

        let after_startup = now(libc::CLOCK_MONOTONIC);
        log_full!(
            if action == Action::Test {
                LOG_INFO
            } else {
                LOG_DEBUG
            },
            "Loaded units and determined initial transaction in {}.",
            format_timespan(after_startup - before_startup, 100 * USEC_PER_MSEC)
        );

        if action == Action::Test {
            if let Some(m) = self.manager.as_deref_mut() {
                manager_test_summary(m);
            }
            self.retval = EXIT_SUCCESS;
            return Ok(ManagerObjective::Ok);
        }
        self.invoke_main_loop()
    }

    /// The rest of `run_systemd()`.
    fn finish(mut self, mut r: Result<ManagerObjective>) -> i32 {
        use ManagerObjective as O;

        pager_close();

        if let Some(m) = self.manager.take() {
            self.args.reboot_watchdog = manager_get_watchdog(&m, WatchdogType::Reboot);
            self.args.kexec_watchdog = manager_get_watchdog(&m, WatchdogType::Kexec);

            // The services have stopped and sent us what they want to keep, but the stores are still there.
            if r == Ok(O::Kexec)
                && let Ok(Some((f, fds))) = manager_luo_serialize_fd_stores(&m)
            {
                self.args.luo_serialization = Some(f);
                self.fds = Some(fds);
            }
            manager_free(m);
        }
        mac_selinux_finish();

        if let Ok(objective @ (O::Reexecute | O::SwitchRoot | O::SoftReboot)) = r {
            r = Err(self.do_reexecute(objective));
        }

        self.args.serialization = None;
        // Otherwise they have to survive until systemd-shutdown is executed.
        if r != Ok(O::Kexec) {
            self.fds = None;
            self.args.luo_serialization = None;
        }

        if let Err(e) = r {
            let _ = sd_notify(false, &format!("ERRNO={}", e as i32));
        }

        if self.args.runtime_scope == RuntimeScope::System
            && let Ok(objective @ (O::Exit | O::Reboot | O::Poweroff | O::Halt | O::Kexec)) = r
        {
            let e = self.become_shutdown(objective);
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                sd_basic::log::LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to execute shutdown binary");

            // Without the clean up that systemd-shutdown does, but better than nothing.
            let e = shutdown::fallback_shutdown(objective, self.retval);
            log_error_errno!(e, "Failed to perform shutdown");
            self.error_message = Some("Failed to perform shutdown");
        }

        // For whoever runs us in a virtual machine.
        let _ = sd_notify(false, &format!("EXIT_STATUS={}", self.retval));

        if is_pid1() {
            if let Some(message) = self.error_message {
                let status = format!("{ANSI_HIGHLIGHT_RED}!!!!!!{ANSI_NORMAL}");
                let _ = status_printf(
                    Some(&status),
                    ShowStatusFlags::ELLIPSIZE,
                    &format!("{message}."),
                );
            }
            freeze_or_exit_or_reboot();
        }
        self.retval
    }
}

#[derive(Default)]
struct Timestamps {
    kernel: DualTimestamp,
    initrd: DualTimestamp,
    userspace: DualTimestamp,
    security_start: DualTimestamp,
    security_finish: DualTimestamp,
}

#[cfg_attr(not(test), unsafe(no_mangle))]
#[cfg_attr(test, allow(dead_code))]
extern "C" fn main() -> libc::c_int {
    install_panic_hook();
    sd_tpm2::creds_hook::install();

    // glibc hands the arguments to the initializers of the standard library, too.
    let argv: Vec<OsString> = std::env::args_os().collect();
    assert!(
        argv.first().is_some_and(|a| !a.is_empty()),
        "argv[0] is missing"
    );

    let scope = if is_pid1() {
        RuntimeScope::System
    } else {
        RuntimeScope::User
    };
    let mut systemd = Systemd::new(argv, scope);
    let r = systemd.run();
    systemd.finish(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_is_skipped_on_reexecution_only() {
        let check = |args: &[&str]| {
            early_skip_setup_check(&args.iter().map(OsString::from).collect::<Vec<_>>())
        };
        assert!(!check(&["init"]));
        assert!(!check(&["--deserialize=3"]));
        assert!(check(&["systemd", "--system", "--deserialize=3"]));
        assert!(check(&["systemd", "--deserialize", "3"]));
        assert!(!check(&[
            "systemd",
            "--switched-root",
            "--system",
            "--deserialize=3"
        ]));
    }
}
