//! The settings of the manager, upstream's `arg_*` variables, and where they come from: the
//! configuration files, then the kernel command line, and then our own one.

use std::ffi::OsString;
use std::fs::File;
use std::os::fd::{FromRawFd, OwnedFd};

use indexmap::IndexSet;
use sd_basic::capability_util::CAP_MASK_ALL;
use sd_basic::conf_parser::{
    ConfigParseFlags, ConfigParseStringFlags, Disabled, ParseContext, config_item_perf_lookup,
    config_parse_bool, config_parse_enum, config_parse_enum_with_default, config_parse_many,
    config_parse_nsec, config_parse_path, config_parse_sec,
    config_parse_standard_file_with_dropins, config_parse_string, config_parse_unsigned,
    config_parse_warn_compat,
};
use sd_basic::config::STATUS_UNIT_FORMAT_DEFAULT;
use sd_basic::constants::{CONF_PATHS, DEFAULT_RLIMIT_MEMLOCK};
use sd_basic::cpu_set_util::{CpuSet, config_parse_cpu_set, parse_cpu_set};
use sd_basic::env_util::{env_assignment_is_valid, putenv_dup, strv_env_replace};
use sd_basic::fd_util::{fd_cloexec, read_nr_open};
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::id128::{Id128, id128_from_string_nonzero};
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{
    LOG_DEBUG, LOG_ERR, LogTarget, log_parse_environment, log_set_max_level,
    log_set_max_level_from_string, log_set_target, log_set_target_from_string, log_show_color,
    log_show_location, log_show_time,
};
use sd_basic::numa_util::{NumaPolicy, numa_policy_reset};
use sd_basic::parse_util::{
    parse_boolean, parse_fd, parse_oom_score_adjust, safe_atou, safe_atou64,
};
use sd_basic::path_lookup::xdg_user_config_dir;
use sd_basic::path_util::path_is_absolute;
use sd_basic::proc_cmdline::{
    ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse, proc_cmdline_value_missing,
};
use sd_basic::process_util::get_oom_score_adjust;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::strv::strv_overlap;
use sd_basic::time::{
    NSEC_INFINITY, Nsec, USEC_INFINITY, USEC_PER_MINUTE, USEC_PER_SEC, Usec, parse_sec,
};
use sd_basic::unit_file::runlevel_to_target;
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid};
use sd_basic::virt::in_container;
use sd_basic::{
    Errno, Result, conf_log_errno, config_items, log_debug, log_error, log_error_errno,
    log_warning, log_warning_errno, log_warning_errno_field,
};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, NO_PAGER, Opt, OptionParser, VERSION, option_long, option_namespace,
    option_short,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_boolean_argument, parse_path_argument};
use sd_shared::pretty_print::terminal_urlify_man;
use sd_shared::verbs::{CommandDescription, Item, command};
use systemd_core::bpf::RestrictFileSystemAccess;
use systemd_core::cgroup::PressureResource;
use systemd_core::crash_handler::{CrashAction, crash_handler_configure};
use systemd_core::emergency_action::EmergencyAction;
use systemd_core::execute::ExecOutput;
use systemd_core::load_fragment::{
    config_parse_capability_set, config_parse_crash_chvt, config_parse_manager_emergency_action,
    config_parse_manager_environ, config_parse_numa_mask, config_parse_numa_policy,
    config_parse_output_restricted, config_parse_pressure_watch, config_parse_rlimit,
    config_parse_show_status, config_parse_syscall_archs, config_parse_tasks_max,
    config_parse_timeout_abort, config_parse_watchdog_sec, parse_confirm_spawn, parse_crash_chvt,
    parse_show_status,
};
use systemd_core::manager::{ShowStatus, StatusUnitFormat, UnitDefaults, unit_defaults_new};
use systemd_core::unit::OomPolicy;

/// The value upstream has for modern architectures, half of the kernel's own limit.
const HIGH_RLIMIT_NOFILE: libc::rlim_t = 512 * 1024;
const FD_SETSIZE: libc::rlim_t = libc::FD_SETSIZE as libc::rlim_t;
const OOM_SCORE_ADJ_MAX: i32 = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Run,
    Help,
    Version,
    IntrospectCli,
    Test,
    DumpConfigurationItems,
    DumpBusProperties,
    BusIntrospect,
}

pub struct Arguments {
    pub action: Action,
    pub bus_introspect: String,
    user_arg_seen: bool,
    pub default_unit: Option<String>,
    pub runtime_scope: RuntimeScope,
    pub dump_core: bool,
    pub crash_chvt: i32,
    pub crash_shell: bool,
    pub crash_action: CrashAction,
    pub confirm_spawn: Option<String>,
    /// `None` until it is decided.
    pub show_status: Option<ShowStatus>,
    pub status_unit_format: StatusUnitFormat,
    pub switched_root: bool,
    pub pager_flags: PagerFlags,
    pub service_watchdogs: bool,
    pub defaults: UnitDefaults,
    pub runtime_watchdog: Usec,
    pub reboot_watchdog: Usec,
    pub kexec_watchdog: Usec,
    pub pretimeout_watchdog: Usec,
    pub early_core_pattern: Option<String>,
    pub watchdog_pretimeout_governor: Option<String>,
    pub watchdog_device: Option<String>,
    pub default_environment: Vec<String>,
    pub manager_environment: Vec<String>,
    pub capability_bounding_set: u64,
    pub no_new_privs: bool,
    /// `None` for "auto".
    pub protect_system: Option<bool>,
    pub restrict_filesystem_access: RestrictFileSystemAccess,
    pub timer_slack_nsec: Nsec,
    pub syscall_archs: IndexSet<u32>,
    pub serialization: Option<File>,
    pub luo_serialization: Option<File>,
    pub machine_id: Id128,
    pub machine_id_from_firmware: bool,
    pub cad_burst_action: EmergencyAction,
    pub cpu_affinity: CpuSet,
    pub numa_policy: NumaPolicy,
    pub clock_usec: Usec,
    pub random_seed: Vec<u8>,
    pub reload_limit_interval_sec: Usec,
    pub reload_limit_burst: u32,
    pub event_loop_ratelimit_interval_sec: Usec,
    pub event_loop_ratelimit_burst: u32,
    pub minimum_uptime_usec: Usec,
}

fn is_pid1() -> bool {
    std::process::id() == 1
}

fn parse_timeout(value: &str) -> Result<Usec> {
    match value {
        "default" => Ok(USEC_INFINITY),
        "off" => Ok(0),
        _ => parse_sec(value),
    }
}

/// The value of a switch, which is on without one.
fn parse_switch(value: Option<&str>) -> Result<bool> {
    value.map_or(Ok(true), parse_boolean)
}

fn manager_find_user_config_paths() -> Result<(Vec<String>, Vec<String>)> {
    let base = xdg_user_config_dir(Some("/systemd"))?;
    let files = vec![format!("{base}/user.conf"), "/etc/systemd/user.conf".into()];
    let mut dirs = vec![base];
    dirs.extend(CONF_PATHS.iter().map(|p| format!("{p}/systemd")));
    Ok((files, dirs))
}

fn config_parse_setter(
    c: &ParseContext<'_>,
    set: impl FnOnce(&str) -> Result,
    descr: &str,
) -> Result<bool> {
    if let Err(e) = set(c.rvalue) {
        conf_log_errno!(c, LOG_ERR, e, "Invalid {descr}'{}'", c.rvalue);
    }
    Ok(false)
}

fn log_show_from_string(set: fn(bool)) -> impl FnOnce(&str) -> Result {
    move |s| parse_boolean(s).map(set)
}

fn config_parse_oom_score_adjust(c: &ParseContext<'_>, a: &mut Arguments) -> Result<bool> {
    if c.rvalue.is_empty() {
        a.defaults.oom_score_adjust_set = false;
        return Ok(false);
    }
    match parse_oom_score_adjust(c.rvalue) {
        Ok(oa) => {
            a.defaults.oom_score_adjust = oa;
            a.defaults.oom_score_adjust_set = true;
            Ok(false)
        }
        Err(e) => c.parse_error(e),
    }
}

/// Like the setting of services, but only yes and no: besides /usr/ there is not much mounted yet.
fn config_parse_protect_system_pid1(c: &ParseContext<'_>, data: &mut Option<bool>) -> Result<bool> {
    if matches!(c.rvalue, "" | "auto") {
        *data = None;
        return Ok(false);
    }
    match parse_boolean(c.rvalue) {
        Ok(b) => *data = Some(b),
        Err(e) => return c.parse_error(e),
    }
    Ok(false)
}

fn config_parse_crash_reboot(c: &ParseContext<'_>, data: &mut CrashAction) -> Result<bool> {
    *data = match c.rvalue {
        "" => CrashAction::Reboot,
        rvalue => match parse_boolean(rvalue) {
            Ok(b) => crash_reboot(b),
            Err(e) => return c.parse_error(e),
        },
    };
    Ok(false)
}

fn crash_reboot(b: bool) -> CrashAction {
    if b {
        CrashAction::Reboot
    } else {
        CrashAction::Freeze
    }
}

config_items! {
    fn manager_config_lookup(a: &mut Arguments) {
        "Manager.LogLevel": |c, _| config_parse_setter(c, log_set_max_level_from_string, "log level");
        "Manager.LogTarget": |c, _| config_parse_setter(c, log_set_target_from_string, "target");
        "Manager.LogColor": |c, _| config_parse_setter(c, log_show_from_string(log_show_color), "color");
        "Manager.LogLocation": |c, _| config_parse_setter(c, log_show_from_string(log_show_location), "location");
        "Manager.LogTime": |c, _| config_parse_setter(c, log_show_from_string(log_show_time), "time");
        "Manager.DumpCore": config_parse_bool => a.dump_core;
        "Manager.CrashChVT": config_parse_crash_chvt => a.crash_chvt; // legacy
        "Manager.CrashChangeVT": config_parse_crash_chvt => a.crash_chvt;
        "Manager.CrashShell": config_parse_bool => a.crash_shell;
        "Manager.CrashReboot": config_parse_crash_reboot => a.crash_action;
        "Manager.CrashAction": |c, a| {
            config_parse_enum_with_default(c, &mut a.crash_action, CrashAction::from_string, CrashAction::Freeze)
        };
        "Manager.ShowStatus": |c, a: &mut Arguments| {
            // Nothing says that it was not decided yet, so the parser keeps the old value only if there is one.
            let mut status = a.show_status.unwrap_or(ShowStatus::Temporary);
            let r = config_parse_show_status(c, &mut status);
            if status != ShowStatus::Temporary {
                a.show_status = Some(status);
            }
            r
        };
        "Manager.StatusUnitFormat": |c, a| {
            config_parse_enum(c, &mut a.status_unit_format, StatusUnitFormat::from_string)
        };
        "Manager.CPUAffinity": |c, a| Ok(config_parse_cpu_set(c, c.lvalue, c.rvalue, &mut a.cpu_affinity));
        "Manager.NUMAPolicy": config_parse_numa_policy => a.numa_policy.policy_type;
        "Manager.NUMAMask": config_parse_numa_mask => a.numa_policy.nodes;
        "Manager.JoinControllers": config_parse_warn_compat, Disabled::Legacy as i32;
        "Manager.RuntimeWatchdogSec": config_parse_watchdog_sec => a.runtime_watchdog;
        "Manager.RuntimeWatchdogPreSec": config_parse_watchdog_sec => a.pretimeout_watchdog;
        "Manager.RebootWatchdogSec": config_parse_watchdog_sec => a.reboot_watchdog;
        "Manager.ShutdownWatchdogSec": config_parse_watchdog_sec => a.reboot_watchdog; // obsolete alias
        "Manager.KExecWatchdogSec": config_parse_watchdog_sec => a.kexec_watchdog;
        "Manager.WatchdogDevice": config_parse_path => a.watchdog_device;
        "Manager.RuntimeWatchdogPreGovernor":
            config_parse_string, ConfigParseStringFlags::SAFE.bits() => a.watchdog_pretimeout_governor;
        "Manager.CapabilityBoundingSet": config_parse_capability_set => a.capability_bounding_set;
        "Manager.NoNewPrivileges": config_parse_bool => a.no_new_privs;
        "Manager.ProtectSystem": config_parse_protect_system_pid1 => a.protect_system;
        "Manager.RestrictFileSystemAccess": |c, a| {
            config_parse_enum(c, &mut a.restrict_filesystem_access, restrict_filesystem_access_from_string)
        };
        "Manager.SystemCallArchitectures": config_parse_syscall_archs => a.syscall_archs;
        "Manager.TimerSlackNSec": config_parse_nsec => a.timer_slack_nsec;
        "Manager.DefaultTimerAccuracySec": config_parse_sec => a.defaults.timer_accuracy_usec;
        "Manager.DefaultStandardOutput": config_parse_output_restricted => a.defaults.std_output;
        "Manager.DefaultStandardError": config_parse_output_restricted => a.defaults.std_error;
        "Manager.DefaultTimeoutStartSec": config_parse_sec => a.defaults.timeout_start_usec;
        "Manager.DefaultTimeoutStopSec": config_parse_sec => a.defaults.timeout_stop_usec;
        "Manager.DefaultTimeoutAbortSec": |c, a: &mut Arguments| {
            if let Ok(set) = config_parse_timeout_abort(c, &mut a.defaults.timeout_abort_usec) {
                a.defaults.timeout_abort_set = set;
            }
            Ok(false)
        };
        "Manager.DefaultDeviceTimeoutSec": config_parse_sec => a.defaults.device_timeout_usec;
        "Manager.DefaultRestartSec": config_parse_sec => a.defaults.restart_usec;
        "Manager.DefaultStartLimitInterval": config_parse_sec => a.defaults.start_limit.interval; // obsolete alias
        "Manager.DefaultStartLimitIntervalSec": config_parse_sec => a.defaults.start_limit.interval;
        "Manager.DefaultStartLimitBurst": config_parse_unsigned => a.defaults.start_limit.burst;
        "Manager.DefaultRestrictSUIDSGID": config_parse_bool => a.defaults.restrict_suid_sgid;
        "Manager.DefaultEnvironment": |c, a: &mut Arguments| {
            config_parse_manager_environ(c, &mut a.default_environment, a.runtime_scope)
        };
        "Manager.ManagerEnvironment": |c, a: &mut Arguments| {
            config_parse_manager_environ(c, &mut a.manager_environment, a.runtime_scope)
        };
        "Manager.DefaultLimitCPU": config_parse_rlimit, libc::RLIMIT_CPU as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitFSIZE": config_parse_rlimit, libc::RLIMIT_FSIZE as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitDATA": config_parse_rlimit, libc::RLIMIT_DATA as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitSTACK": config_parse_rlimit, libc::RLIMIT_STACK as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitCORE": config_parse_rlimit, libc::RLIMIT_CORE as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitRSS": config_parse_rlimit, libc::RLIMIT_RSS as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitNOFILE": config_parse_rlimit, libc::RLIMIT_NOFILE as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitAS": config_parse_rlimit, libc::RLIMIT_AS as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitNPROC": config_parse_rlimit, libc::RLIMIT_NPROC as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitMEMLOCK": config_parse_rlimit, libc::RLIMIT_MEMLOCK as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitLOCKS": config_parse_rlimit, libc::RLIMIT_LOCKS as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitSIGPENDING": config_parse_rlimit, libc::RLIMIT_SIGPENDING as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitMSGQUEUE": config_parse_rlimit, libc::RLIMIT_MSGQUEUE as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitNICE": config_parse_rlimit, libc::RLIMIT_NICE as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitRTPRIO": config_parse_rlimit, libc::RLIMIT_RTPRIO as i32 => a.defaults.rlimit;
        "Manager.DefaultLimitRTTIME": config_parse_rlimit, libc::RLIMIT_RTTIME as i32 => a.defaults.rlimit;
        "Manager.DefaultCPUAccounting": config_parse_warn_compat, Disabled::Legacy as i32;
        "Manager.DefaultIOAccounting": config_parse_bool => a.defaults.io_accounting;
        "Manager.DefaultIPAccounting": config_parse_bool => a.defaults.ip_accounting;
        "Manager.DefaultBlockIOAccounting": config_parse_warn_compat, Disabled::Legacy as i32;
        "Manager.DefaultMemoryAccounting": config_parse_bool => a.defaults.memory_accounting;
        "Manager.DefaultTasksAccounting": config_parse_bool => a.defaults.tasks_accounting;
        "Manager.DefaultTasksMax": config_parse_tasks_max => a.defaults.tasks_max;
        "Manager.DefaultMemoryPressureThresholdSec":
            config_parse_sec => a.defaults.pressure[PressureResource::Memory as usize].threshold_usec;
        "Manager.DefaultMemoryPressureWatch":
            config_parse_pressure_watch => a.defaults.pressure[PressureResource::Memory as usize].watch;
        "Manager.DefaultCPUPressureThresholdSec":
            config_parse_sec => a.defaults.pressure[PressureResource::Cpu as usize].threshold_usec;
        "Manager.DefaultCPUPressureWatch":
            config_parse_pressure_watch => a.defaults.pressure[PressureResource::Cpu as usize].watch;
        "Manager.DefaultIOPressureThresholdSec":
            config_parse_sec => a.defaults.pressure[PressureResource::Io as usize].threshold_usec;
        "Manager.DefaultIOPressureWatch":
            config_parse_pressure_watch => a.defaults.pressure[PressureResource::Io as usize].watch;
        "Manager.CtrlAltDelBurstAction": |c, a: &mut Arguments| {
            config_parse_manager_emergency_action(c, &mut a.cad_burst_action, a.runtime_scope)
        };
        "Manager.DefaultOOMPolicy": |c, a| {
            config_parse_enum(c, &mut a.defaults.oom_policy, OomPolicy::from_string)
        };
        "Manager.DefaultOOMScoreAdjust": config_parse_oom_score_adjust;
        "Manager.ReloadLimitIntervalSec": config_parse_sec => a.reload_limit_interval_sec;
        "Manager.ReloadLimitBurst": config_parse_unsigned => a.reload_limit_burst;
        "Manager.EventLoopRateLimitIntervalSec": config_parse_sec => a.event_loop_ratelimit_interval_sec;
        "Manager.EventLoopRateLimitBurst": config_parse_unsigned => a.event_loop_ratelimit_burst;
        "Manager.DefaultMemoryZSwapWriteback": config_parse_bool => a.defaults.memory_zswap_writeback;
        "Manager.MinimumUptimeSec": config_parse_sec => a.minimum_uptime_usec;
        "Manager.DefaultSmackProcessLabel": config_parse_string => a.defaults.smack_process_label;
    }
}

/// A boolean is fine, too.
fn restrict_filesystem_access_from_string(s: &str) -> Option<RestrictFileSystemAccess> {
    RestrictFileSystemAccess::from_string_with_boolean(s, RestrictFileSystemAccess::Exec)
}

const BOOL: &str = "BOOL";

/// New options have to be added to the exclusion list in proc_cmdline, too.
pub static OPTIONS: &[Opt] = &[
    option_namespace("systemd"),
    HELP,
    VERSION,
    INTROSPECT_CLI,
    option_long(
        "test",
        "",
        "Determine initial transaction, dump it and exit",
    ),
    option_long("system", "", "Combined with --test: operate in system mode"),
    option_long("user", "", "Combined with --test: operate in user mode"),
    option_long(
        "dump-configuration-items",
        "",
        "Dump understood unit configuration items",
    ),
    option_long("dump-bus-properties", "", "Dump exposed bus properties"),
    option_long("bus-introspect", "PATH", "Write XML introspection data"),
    option_long("unit", "UNIT", "Set default unit"),
    option_long("dump-core", BOOL, "Dump core on crash").optional_arg(),
    option_long("crash-chvt", "NR", "Change to specified VT on crash"),
    // Compatibility, this was in --help once.
    option_long("crash-vt", "NR", ""),
    option_long("crash-action", "ACTION", "Specify what to do on crash"),
    option_long("crash-shell", BOOL, "Run shell on crash").optional_arg(),
    option_long(
        "confirm-spawn",
        BOOL,
        "Ask for confirmation when spawning processes",
    )
    .optional_arg(),
    option_long(
        "show-status",
        BOOL,
        "Show status updates on the console during boot",
    )
    .optional_arg(),
    option_long(
        "log-target",
        "TARGET",
        "Set log target (console, journal, kmsg, journal-or-kmsg, null)",
    ),
    option_long(
        "log-level",
        "LEVEL",
        "Set log level (debug, info, notice, warning, err, crit, alert, emerg)",
    ),
    option_long("log-color", BOOL, "Highlight important log messages").optional_arg(),
    option_long(
        "log-location",
        BOOL,
        "Include code location in log messages",
    )
    .optional_arg(),
    option_long("log-time", BOOL, "Prefix log messages with current time").optional_arg(),
    option_long(
        "default-standard-output",
        "…",
        "Set default standard output for services",
    ),
    option_long(
        "default-standard-error",
        "…",
        "Set default standard error output for services",
    ),
    NO_PAGER,
    option_long("crash-reboot", BOOL, "").optional_arg(),
    option_long("service-watchdogs", BOOL, ""),
    option_long("deserialize", "FD", ""),
    option_long("switched-root", "", ""),
    option_long("machine-id", "ID", ""),
    option_short("D", "", ""),
    // What the kernel passes on of the options of sysvinit.
    option_short("b", "", ""),
    option_short("s", "", ""),
    option_short("z", "ARG", ""),
];

pub static COMMAND: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd"],
    abstract_: "Start and monitor system and user services.",
    man_pages: &["systemd(1)"],
    option_namespace: Some("systemd"),
    ..CommandDescription::EMPTY
})];

/// We are called `init` with one of the commands of telinit, which is not supported anymore.
fn redirect_telinit(argv0: &str, args: &[String]) -> Result {
    const COMMANDS: [&str; 13] = [
        "0", "1", "2", "3", "4", "5", "6", "s", "S", "q", "Q", "u", "U",
    ];

    if is_pid1()
        || !sd_basic::argv_util::invoked_as(argv0, "init")
        || !strv_overlap(args, &COMMANDS)
    {
        return Ok(());
    }
    let man = |page, section| terminal_urlify_man(page, Some(section), "");
    log_error!(
        "Program 'systemd' called as 'init' with a legacy telinit command.\nCall {}, {}, or {} instead.",
        man("shutdown", "8"),
        man("reboot", "8"),
        man("systemctl", "1")
    );
    Err(Errno::EOPNOTSUPP)
}

impl Arguments {
    pub fn new(runtime_scope: RuntimeScope) -> Self {
        Self {
            action: Action::Run,
            bus_introspect: String::new(),
            user_arg_seen: false,
            default_unit: None,
            runtime_scope,
            dump_core: true,
            crash_chvt: -1,
            crash_shell: false,
            crash_action: CrashAction::Freeze,
            confirm_spawn: None,
            show_status: None,
            status_unit_format: StatusUnitFormat::from_string(STATUS_UNIT_FORMAT_DEFAULT)
                .unwrap_or(StatusUnitFormat::Description),
            switched_root: false,
            pager_flags: PagerFlags::empty(),
            service_watchdogs: true,
            defaults: unit_defaults_new(runtime_scope),
            runtime_watchdog: 0,
            reboot_watchdog: 10 * USEC_PER_MINUTE,
            kexec_watchdog: 0,
            pretimeout_watchdog: 0,
            early_core_pattern: None,
            watchdog_pretimeout_governor: None,
            watchdog_device: None,
            default_environment: Vec::new(),
            manager_environment: Vec::new(),
            capability_bounding_set: CAP_MASK_ALL,
            no_new_privs: false,
            protect_system: None,
            restrict_filesystem_access: RestrictFileSystemAccess::No,
            timer_slack_nsec: NSEC_INFINITY,
            syscall_archs: IndexSet::new(),
            serialization: None,
            luo_serialization: None,
            machine_id: Id128::NULL,
            machine_id_from_firmware: false,
            cad_burst_action: EmergencyAction::RebootForce,
            cpu_affinity: CpuSet::default(),
            numa_policy: {
                let mut p = NumaPolicy::default();
                numa_policy_reset(&mut p);
                p
            },
            clock_usec: 0,
            random_seed: Vec::new(),
            reload_limit_interval_sec: 0,
            reload_limit_burst: 0,
            event_loop_ratelimit_interval_sec: USEC_PER_SEC,
            event_loop_ratelimit_burst: 50000,
            minimum_uptime_usec: USEC_INFINITY,
        }
    }

    /// `reset_arguments()`: everything that configuration files or the kernel command line can set.
    fn reset(&mut self) {
        *self = Self {
            action: self.action,
            bus_introspect: std::mem::take(&mut self.bus_introspect),
            serialization: self.serialization.take(),
            luo_serialization: self.luo_serialization.take(),
            machine_id_from_firmware: self.machine_id_from_firmware,
            ..Self::new(self.runtime_scope)
        };
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one part for each option, mirrors parse_proc_cmdline_item(), which is longer"
    )]
    fn parse_proc_cmdline_item(&mut self, key: &str, value: Option<&str>) -> Result {
        let is = |name| proc_cmdline_key_streq(key, name);
        // For the ones that need a value, which are ignored without it.
        let required = |name| {
            if !is(name) {
                return None;
            }
            Some(if proc_cmdline_value_missing(key, value) {
                None
            } else {
                value
            })
        };
        let switch = |what: &str| {
            parse_switch(value)
                .map_err(|e| {
                    let value = value.unwrap_or_default();
                    log_warning_errno!(e, "Failed to parse {what} switch {value}, ignoring")
                })
                .ok()
        };

        if matches!(key, "systemd.unit" | "rd.systemd.unit") {
            if proc_cmdline_value_missing(key, value) {
                return Ok(());
            }
            let value = value.unwrap_or_default();
            if !unit_name_is_valid(value, UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE) {
                log_warning!("Unit name specified on {key}= is not valid, ignoring: {value}");
            } else if in_initrd() == key.starts_with("rd.") {
                self.default_unit = Some(value.to_owned());
            }
        } else if is("systemd.dump_core") {
            if let Some(b) = switch("dump core") {
                self.dump_core = b;
            }
        } else if let Some(value) = required("systemd.early_core_pattern") {
            let Some(value) = value else { return Ok(()) };
            if !path_is_absolute(value) {
                log_warning!("Specified core pattern '{value}' is not an absolute path, ignoring.");
            } else if let Ok(path) = parse_path_argument(value, false) {
                self.early_core_pattern = path;
            }
        } else if is("systemd.crash_chvt") {
            match value.map_or(Ok(0), parse_crash_chvt) {
                Ok(vt) => self.crash_chvt = vt,
                Err(e) => {
                    let value = value.unwrap_or_default();
                    log_warning_errno!(e, "Failed to parse crash chvt switch {value}, ignoring");
                }
            }
        } else if is("systemd.crash_shell") {
            if let Some(b) = switch("crash shell") {
                self.crash_shell = b;
            }
        } else if is("systemd.crash_reboot") {
            if let Some(b) = switch("crash reboot") {
                self.crash_action = crash_reboot(b);
            }
        } else if let Some(value) = required("systemd.crash_action") {
            let Some(value) = value else { return Ok(()) };
            match CrashAction::from_string(value) {
                Some(action) => self.crash_action = action,
                None => {
                    log_warning_errno!(
                        Errno::EINVAL,
                        "Failed to parse crash action switch {value}, ignoring"
                    );
                }
            }
        } else if is("systemd.confirm_spawn") {
            self.confirm_spawn = parse_confirm_spawn(value);
        } else if is("systemd.service_watchdogs") {
            if let Some(b) = switch("service watchdog") {
                self.service_watchdogs = b;
            }
        } else if is("systemd.show_status") {
            match value.map_or(Ok(ShowStatus::Yes), parse_show_status) {
                Ok(status) => self.show_status = Some(status),
                Err(e) => {
                    let value = value.unwrap_or_default();
                    log_warning_errno!(e, "Failed to parse show status switch {value}, ignoring");
                }
            }
        } else if let Some(value) = required("systemd.status_unit_format") {
            let Some(value) = value else { return Ok(()) };
            match StatusUnitFormat::from_string(value) {
                Some(format) => self.status_unit_format = format,
                None => {
                    log_warning_errno!(Errno::EINVAL, "Failed to parse {key}={value}, ignoring");
                }
            }
        } else if let Some(value) = required("systemd.default_standard_output") {
            let Some(value) = value else { return Ok(()) };
            match ExecOutput::from_string(value) {
                Some(output) => self.defaults.std_output = output,
                None => {
                    log_warning_errno!(
                        Errno::EINVAL,
                        "Failed to parse default standard output switch {value}, ignoring"
                    );
                }
            }
        } else if let Some(value) = required("systemd.default_standard_error") {
            let Some(value) = value else { return Ok(()) };
            match ExecOutput::from_string(value) {
                Some(output) => self.defaults.std_error = output,
                None => {
                    log_warning_errno!(
                        Errno::EINVAL,
                        "Failed to parse default standard error switch {value}, ignoring"
                    );
                }
            }
        } else if key == "systemd.setenv" {
            if proc_cmdline_value_missing(key, value) {
                return Ok(());
            }
            let value = value.unwrap_or_default();
            if !env_assignment_is_valid(value) {
                log_warning!("Environment variable assignment '{value}' is not valid. Ignoring.");
            } else {
                strv_env_replace(&mut self.default_environment, value)?;
            }
        } else if let Some(value) = required("systemd.machine_id") {
            let Some(value) = value else { return Ok(()) };
            if value == "firmware" {
                self.machine_id_from_firmware = true;
            } else {
                match id128_from_string_nonzero(value) {
                    Ok(id) => {
                        self.machine_id = id;
                        self.machine_id_from_firmware = false;
                    }
                    Err(e) => {
                        log_warning_errno!(e, "MachineID '{value}' is not valid, ignoring");
                    }
                }
            }
        } else if let Some(value) = required("systemd.default_timeout_start_sec") {
            let Some(value) = value else { return Ok(()) };
            match parse_sec(value) {
                Ok(usec) => self.defaults.timeout_start_usec = usec,
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse default start timeout '{value}', ignoring"
                    );
                }
            }
            if self.defaults.timeout_start_usec == 0 {
                self.defaults.timeout_start_usec = USEC_INFINITY;
            }
        } else if let Some(value) = required("systemd.default_device_timeout_sec") {
            let Some(value) = value else { return Ok(()) };
            match parse_sec(value) {
                Ok(usec) => self.defaults.device_timeout_usec = usec,
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse default device timeout '{value}', ignoring"
                    );
                }
            }
            if self.defaults.device_timeout_usec == 0 {
                self.defaults.device_timeout_usec = USEC_INFINITY;
            }
        } else if let Some(value) = required("systemd.cpu_affinity") {
            let Some(value) = value else { return Ok(()) };
            match parse_cpu_set(value) {
                Ok(set) => self.cpu_affinity = set,
                Err(e) => {
                    log_warning_errno!(e, "Failed to parse CPU affinity mask '{value}', ignoring");
                }
            }
        } else if let Some(value) = required("systemd.watchdog_device") {
            let Some(value) = value else { return Ok(()) };
            if let Ok(path) = parse_path_argument(value, false) {
                self.watchdog_device = path;
            }
        } else if let Some(value) = required("systemd.watchdog_sec") {
            let Some(value) = value else { return Ok(()) };
            match parse_timeout(value) {
                Ok(usec) => {
                    self.runtime_watchdog = usec;
                    self.reboot_watchdog = usec;
                    self.kexec_watchdog = usec;
                }
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse systemd.watchdog_sec= argument '{value}', ignoring"
                    );
                }
            }
        } else if let Some(value) = required("systemd.watchdog_pre_sec") {
            let Some(value) = value else { return Ok(()) };
            match parse_timeout(value) {
                Ok(usec) => self.pretimeout_watchdog = usec,
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse systemd.watchdog_pre_sec= argument '{value}', ignoring"
                    );
                }
            }
        } else if let Some(value) = required("systemd.watchdog_pretimeout_governor") {
            match value {
                None | Some("") => self.watchdog_pretimeout_governor = None,
                Some(value) if !string_is_safe(value, StringSafeFlags::empty()) => {
                    log_warning!("Watchdog pretimeout governor '{value}' is not valid, ignoring.");
                }
                Some(value) => self.watchdog_pretimeout_governor = Some(value.to_owned()),
            }
        } else if let Some(value) = required("systemd.clock_usec") {
            let Some(value) = value else { return Ok(()) };
            match safe_atou64(value) {
                Ok(usec) => self.clock_usec = usec,
                Err(e) => {
                    log_warning_errno_field!(
                        e,
                        "Failed to parse systemd.clock_usec= argument, ignoring: {value}"
                    );
                }
            }
        } else if let Some(value) = required("systemd.random_seed") {
            let Some(value) = value else { return Ok(()) };
            match unbase64mem(value) {
                Ok(seed) => self.random_seed = seed,
                Err(e) => {
                    log_warning_errno_field!(
                        e,
                        "Failed to parse systemd.random_seed= argument, ignoring: {value}"
                    );
                }
            }
        } else if let Some(value) = required("systemd.reload_limit_interval_sec") {
            let Some(value) = value else { return Ok(()) };
            match parse_sec(value) {
                Ok(usec) => self.reload_limit_interval_sec = usec,
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse systemd.reload_limit_interval_sec= argument '{value}', ignoring"
                    );
                }
            }
        } else if let Some(value) = required("systemd.reload_limit_burst") {
            let Some(value) = value else { return Ok(()) };
            match safe_atou(value) {
                Ok(burst) => self.reload_limit_burst = burst,
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse systemd.reload_limit_burst= argument '{value}', ignoring"
                    );
                }
            }
        } else if let Some(value) = required("systemd.event_loop_ratelimit_interval_sec") {
            let Some(value) = value else { return Ok(()) };
            match parse_sec(value) {
                Ok(usec) => self.event_loop_ratelimit_interval_sec = usec,
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse systemd.event_loop_ratelimit_interval_sec= argument '{value}', ignoring"
                    );
                }
            }
        } else if let Some(value) = required("systemd.event_loop_ratelimit_burst") {
            let Some(value) = value else { return Ok(()) };
            match safe_atou(value) {
                Ok(burst) => self.event_loop_ratelimit_burst = burst,
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse systemd.event_loop_ratelimit_burst= argument '{value}', ignoring"
                    );
                }
            }
        } else if let Some(value) = required("systemd.minimum_uptime_sec") {
            let Some(value) = value else { return Ok(()) };
            match parse_sec(value) {
                Ok(usec) => self.minimum_uptime_usec = usec,
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to parse systemd.minimum_uptime_sec= argument '{value}', ignoring"
                    );
                }
            }
        } else if is("systemd.restrict_filesystem_access") {
            match value.map_or(
                Some(RestrictFileSystemAccess::Exec),
                restrict_filesystem_access_from_string,
            ) {
                Some(access) => self.restrict_filesystem_access = access,
                None => {
                    let value = value.unwrap_or_default();
                    log_warning_errno!(
                        Errno::EINVAL,
                        "Failed to parse systemd.restrict_filesystem_access= argument '{value}', ignoring"
                    );
                }
            }
        } else if key == "quiet" && value.is_none() {
            self.show_status.get_or_insert(ShowStatus::Error);
        } else if key == "debug" && value.is_none() {
            // log_parse_environment() sets the level.
            if in_container() {
                log_set_target(LogTarget::Console);
            }
        } else if value.is_none()
            && let Some(target) = runlevel_to_target(key)
        {
            self.default_unit = Some(target.to_owned());
        }
        Ok(())
    }

    fn parse_config_file(&mut self) -> Result {
        let sections: &[&str] = &["Manager"];
        let lookup = config_item_perf_lookup(manager_config_lookup);
        if self.runtime_scope == RuntimeScope::System {
            let _ = config_parse_standard_file_with_dropins(
                "systemd/system.conf",
                Some(sections),
                &lookup,
                ConfigParseFlags::WARN,
                self,
            );
        } else {
            let (files, dirs) = manager_find_user_config_paths()
                .map_err(|e| log_error_errno!(e, "Failed to determine config file paths"))?;
            let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();
            let _ = config_parse_many(
                &files,
                &dirs,
                "user.conf.d",
                Some(sections),
                &lookup,
                ConfigParseFlags::WARN,
                self,
            );
        }

        // 0 used to turn them off.
        for timeout in [
            &mut self.defaults.timeout_start_usec,
            &mut self.defaults.timeout_stop_usec,
        ] {
            if *timeout == 0 {
                *timeout = USEC_INFINITY;
            }
        }
        Ok(())
    }

    /// Everything but our own command line. Called again on reload.
    pub fn parse_configuration(
        &mut self,
        saved_rlimit_nofile: &libc::rlimit,
        saved_rlimit_memlock: &libc::rlimit,
    ) {
        self.reset();

        if let Err(e) = self.parse_config_file() {
            log_warning_errno!(e, "Failed to parse config file, ignoring");
        }
        if self.runtime_scope == RuntimeScope::System {
            let r = proc_cmdline_parse(
                |key, value| self.parse_proc_cmdline_item(key, value),
                ProcCmdlineFlags::empty(),
            );
            if let Err(e) = r {
                log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
            }
        }
        self.show_status.get_or_insert(ShowStatus::Yes);

        for p in &self.manager_environment {
            log_debug!("Setting '{p}' in our own environment.");
            if let Err(e) = putenv_dup(p, true) {
                log_warning_errno!(e, "Failed to setenv \"{p}\", ignoring");
            }
        }
        // There may be new variables now.
        log_parse_environment();

        self.fallback_rlimit_nofile(saved_rlimit_nofile);
        self.fallback_rlimit_memlock(saved_rlimit_memlock);
        self.determine_default_oom_score_adjust();
        self.configure_crash_handler();
    }

    fn configure_crash_handler(&self) {
        crash_handler_configure(
            self.dump_core,
            self.crash_chvt,
            self.crash_shell,
            self.crash_action,
        );
    }

    /// What services get is based on what the kernel gave us.
    fn fallback_rlimit_nofile(&mut self, saved: &libc::rlimit) {
        let slot = &mut self.defaults.rlimit[libc::RLIMIT_NOFILE as usize];
        if slot.is_some() {
            return;
        }
        let mut rl = *saved;
        // Only the hard limit, since select() does not work with descriptors of 1024 and above.
        // Programs that do not use it can raise their soft limit themselves.
        if self.runtime_scope == RuntimeScope::System {
            rl.rlim_max =
                libc::rlim_t::from(read_nr_open()).min(rl.rlim_max.max(HIGH_RLIMIT_NOFILE));
        }
        // Nor do we pass it on if somebody started us with a higher one.
        rl.rlim_cur = rl.rlim_cur.min(FD_SETSIZE);
        *slot = Some(rl);
    }

    fn fallback_rlimit_memlock(&mut self, saved: &libc::rlimit) {
        let slot = &mut self.defaults.rlimit[libc::RLIMIT_MEMLOCK as usize];
        if slot.is_some() {
            return;
        }
        let mut rl = *saved;
        // The kernel's default since 5.16, also with older ones and in containers.
        if self.runtime_scope == RuntimeScope::System {
            rl.rlim_max = rl.rlim_max.max(DEFAULT_RLIMIT_MEMLOCK);
            rl.rlim_cur = rl.rlim_cur.max(DEFAULT_RLIMIT_MEMLOCK);
        }
        *slot = Some(rl);
    }

    /// Our services shall be killed before us, but only those of unprivileged users.
    fn determine_default_oom_score_adjust(&mut self) {
        if self.defaults.oom_score_adjust_set || nix::unistd::getuid().is_root() {
            return;
        }
        let a = match get_oom_score_adjust() {
            Ok(a) => a,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to determine current OOM score adjustment value, ignoring"
                );
                return;
            }
        };
        let b = (a + 100).min(OOM_SCORE_ADJ_MAX);
        if a != b {
            self.defaults.oom_score_adjust = b;
            self.defaults.oom_score_adjust_set = true;
        }
    }

    /// Changes the order of `argv` like upstream's option parser, options first, since it is passed
    /// on when we execute ourselves again.
    pub fn parse_argv(&mut self, argv: &mut Vec<OsString>) -> Result {
        let argv0 = argv
            .first()
            .map(|a| a.to_string_lossy().into_owned())
            .unwrap_or_default();
        let shift = if is_pid1() { LOG_DEBUG - LOG_ERR } else { 0 };
        let mut opts = OptionParser::new(OPTIONS, std::mem::take(argv))
            .namespace("systemd")
            .log_level_shift(shift);
        let args = self
            .parse_options(&mut opts)
            .map(|complete| complete.then(|| opts.args()));
        *argv = opts.into_argv();
        self.configure_crash_handler();

        let Some(args) = args? else { return Ok(()) };
        redirect_telinit(&argv0, &args)?;
        if !args.is_empty() && !is_pid1() {
            log_error!("Excess arguments.");
            return Err(Errno::EINVAL);
        }
        if self.action == Action::Run
            && self.runtime_scope == RuntimeScope::User
            && !self.user_arg_seen
        {
            log_error!("Explicit --user argument required to run as user manager.");
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    /// Returns false if PID 1 found something it does not understand. It ignores the rest then, since
    /// the kernel passes on everything it does not know itself.
    #[expect(
        clippy::unreachable,
        reason = "the parser returns nothing but what is in OPTIONS, and all of that is here"
    )]
    fn parse_options(&mut self, opts: &mut OptionParser) -> Result<bool> {
        loop {
            let c = match opts.option_parse() {
                Ok(Some(c)) => c,
                Ok(None) => return Ok(true),
                Err(_) if is_pid1() => return Ok(false),
                Err(_) => return Err(Errno::EINVAL),
            };
            match c {
                "help" => self.action = Action::Help,
                "version" => self.action = Action::Version,
                "introspect-cli" => self.action = Action::IntrospectCli,
                "test" => self.action = Action::Test,
                "system" => self.runtime_scope = RuntimeScope::System,
                "user" => {
                    self.runtime_scope = RuntimeScope::User;
                    self.user_arg_seen = true;
                }
                "dump-configuration-items" => self.action = Action::DumpConfigurationItems,
                "dump-bus-properties" => self.action = Action::DumpBusProperties,
                "bus-introspect" => {
                    self.bus_introspect = opts.arg().to_owned();
                    self.action = Action::BusIntrospect;
                }
                "unit" => self.default_unit = Some(opts.arg().to_owned()),
                "dump-core" => {
                    self.dump_core = parse_boolean_argument("--dump-core", opts.optional_arg())?
                }
                "crash-chvt" | "crash-vt" => {
                    self.crash_chvt = parse_crash_chvt(opts.arg()).map_err(|e| {
                        log_error_errno!(
                            e,
                            "Failed to parse crash virtual terminal index '{}'",
                            opts.arg()
                        )
                    })?;
                }
                "crash-action" => {
                    self.crash_action = CrashAction::from_string(opts.arg()).ok_or_else(|| {
                        log_error_errno!(
                            Errno::EINVAL,
                            "Failed to parse crash action \"{}\"",
                            opts.arg()
                        )
                    })?;
                }
                "crash-shell" => {
                    self.crash_shell =
                        parse_boolean_argument("--crash-shell", opts.optional_arg())?;
                }
                "confirm-spawn" => self.confirm_spawn = parse_confirm_spawn(opts.optional_arg()),
                "show-status" => {
                    let status = opts
                        .optional_arg()
                        .map_or(Ok(ShowStatus::Yes), parse_show_status);
                    self.show_status = Some(status.map_err(|e| {
                        log_error_errno!(
                            e,
                            "Failed to parse show status boolean: \"{}\"",
                            opts.arg()
                        )
                    })?);
                }
                "log-target" => log_set_target_from_string(opts.arg()).map_err(|e| {
                    log_error_errno!(e, "Failed to parse log target \"{}\"", opts.arg())
                })?,
                "log-level" => log_set_max_level_from_string(opts.arg()).map_err(|e| {
                    log_error_errno!(e, "Failed to parse log level \"{}\"", opts.arg())
                })?,
                "log-color" => log_show_color(parse_switch(opts.optional_arg()).map_err(|e| {
                    log_error_errno!(e, "Failed to parse log color setting \"{}\"", opts.arg())
                })?),
                "log-location" => {
                    log_show_location(parse_switch(opts.optional_arg()).map_err(|e| {
                        log_error_errno!(
                            e,
                            "Failed to parse log location setting \"{}\"",
                            opts.arg()
                        )
                    })?)
                }
                "log-time" => log_show_time(parse_switch(opts.optional_arg()).map_err(|e| {
                    log_error_errno!(e, "Failed to parse log time setting \"{}\"", opts.arg())
                })?),
                "default-standard-output" => {
                    self.defaults.std_output =
                        ExecOutput::from_string(opts.arg()).ok_or_else(|| {
                            let arg = opts.arg();
                            log_error_errno!(
                                Errno::EINVAL,
                                "Failed to parse default standard output setting \"{arg}\""
                            )
                        })?;
                }
                "default-standard-error" => {
                    self.defaults.std_error =
                        ExecOutput::from_string(opts.arg()).ok_or_else(|| {
                            let arg = opts.arg();
                            log_error_errno!(
                                Errno::EINVAL,
                                "Failed to parse default standard error output setting \"{arg}\""
                            )
                        })?;
                }
                "no-pager" => self.pager_flags |= PagerFlags::DISABLE,
                "crash-reboot" => {
                    self.crash_action = crash_reboot(parse_boolean_argument(
                        "--crash-reboot",
                        opts.optional_arg(),
                    )?);
                }
                "service-watchdogs" => {
                    self.service_watchdogs =
                        parse_boolean_argument("--service-watchdogs=", opts.optional_arg())?;
                }
                "deserialize" => self.serialization = Some(open_serialization(opts.arg())?),
                "switched-root" => self.switched_root = true,
                "machine-id" => {
                    self.machine_id = id128_from_string_nonzero(opts.arg()).map_err(|e| {
                        log_error_errno!(e, "MachineID '{}' is not valid", opts.arg())
                    })?;
                }
                "D" => {
                    log_set_max_level(LOG_DEBUG);
                }
                // Acted upon in parse_proc_cmdline_item(), or ignored.
                "b" | "s" | "z" => {
                    if !is_pid1() {
                        log_error!("Switch -{c} is only supported when running as PID 1.");
                        return Err(Errno::EINVAL);
                    }
                }
                _ => unreachable!("unhandled option {c}"),
            }
        }
    }
}

fn open_serialization(arg: &str) -> Result<File> {
    let fd = parse_fd(arg)
        .map_err(|e| log_error_errno!(e, "Failed to parse serialization fd \"{arg}\""))?;
    // SAFETY: only looked at to find out whether it is open, before anybody could own it.
    let borrowed = unsafe { sd_basic::fd_util::borrow_fd(fd) };
    fd_cloexec(borrowed, true)
        .map_err(|e| log_error_errno!(e, "Failed to open serialization fd {fd}"))?;
    // SAFETY: whoever executed us passed it on to us.
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmdline(items: &[(&str, Option<&str>)]) -> Arguments {
        let mut a = Arguments::new(RuntimeScope::System);
        for (key, value) in items {
            a.parse_proc_cmdline_item(key, *value).unwrap();
        }
        a
    }

    fn argv(args: &[&str]) -> (Result, Arguments, Vec<OsString>) {
        let mut a = Arguments::new(RuntimeScope::User);
        let mut argv: Vec<OsString> = std::iter::once(&"systemd")
            .chain(args)
            .map(OsString::from)
            .collect();
        let r = a.parse_argv(&mut argv);
        (r, a, argv)
    }

    #[test]
    fn switches_of_the_kernel_command_line_are_on_without_a_value() {
        let a = cmdline(&[
            ("systemd.crash_shell", None),
            ("systemd.crash_reboot", None),
            ("systemd.crash_chvt", None),
            ("systemd.confirm_spawn", None),
            ("systemd.show_status", None),
            ("systemd.restrict_filesystem_access", None),
        ]);
        assert!(a.crash_shell);
        assert_eq!((a.crash_action, a.crash_chvt), (CrashAction::Reboot, 0));
        assert_eq!(a.confirm_spawn.as_deref(), Some("/dev/console"));
        assert_eq!(a.show_status, Some(ShowStatus::Yes));
        assert_eq!(a.restrict_filesystem_access, RestrictFileSystemAccess::Exec);

        let a = cmdline(&[
            ("systemd.dump-core", Some("no")),
            ("systemd.service_watchdogs", Some("0")),
            ("systemd.crash_chvt", Some("no")),
            ("systemd.crash_action", Some("poweroff")),
            ("systemd.show_status", Some("bogus")),
        ]);
        assert!(!a.dump_core && !a.service_watchdogs);
        assert_eq!(
            (a.crash_action, a.crash_chvt, a.show_status),
            (CrashAction::Poweroff, -1, None)
        );
    }

    #[test]
    fn values_of_the_kernel_command_line_are_required_and_checked() {
        let a = cmdline(&[
            ("systemd.unit", None),
            ("systemd.unit", Some("template@.service")),
            ("systemd.default_timeout_start_sec", Some("0")),
            ("systemd.watchdog_sec", Some("off")),
            ("systemd.watchdog_pre_sec", Some("default")),
            ("systemd.setenv", Some("A=1")),
            ("systemd.setenv", Some("A=2")),
            ("systemd.setenv", Some("=x")),
            ("systemd.early_core_pattern", Some("relative")),
            ("systemd.watchdog_pretimeout_governor", Some("noop")),
            ("systemd.random_seed", Some("AAEC")),
            (
                "systemd.machine_id",
                Some("00000000000000000000000000000000"),
            ),
            ("systemd.reload_limit_burst", Some("7")),
            ("systemd.default_standard_output", Some("null")),
        ]);
        assert_eq!(a.default_unit, None);
        assert_eq!(a.defaults.timeout_start_usec, USEC_INFINITY);
        assert_eq!(
            (a.runtime_watchdog, a.reboot_watchdog, a.kexec_watchdog),
            (0, 0, 0)
        );
        assert_eq!(a.pretimeout_watchdog, USEC_INFINITY);
        assert_eq!(a.default_environment, ["A=2"]);
        assert_eq!(a.early_core_pattern, None);
        assert_eq!(a.watchdog_pretimeout_governor.as_deref(), Some("noop"));
        assert_eq!(a.random_seed, [0, 1, 2]);
        assert!(a.machine_id.is_null());
        assert_eq!(a.reload_limit_burst, 7);
        assert_eq!(a.defaults.std_output, ExecOutput::Null);
    }

    #[test]
    fn machine_id_is_from_the_firmware_or_the_command_line() {
        let id = "0123456789abcdef0123456789abcdef";
        assert!(cmdline(&[("systemd.machine_id", Some("firmware"))]).machine_id_from_firmware);
        let a = cmdline(&[
            ("systemd.machine_id", Some("firmware")),
            ("systemd.machine_id", Some(id)),
        ]);
        assert!(!a.machine_id_from_firmware && !a.machine_id.is_null());
    }

    #[test]
    fn sysv_runlevels_and_quiet_are_understood() {
        assert_eq!(
            cmdline(&[("single", None)]).default_unit.as_deref(),
            Some("rescue.target")
        );
        assert_eq!(
            cmdline(&[("3", None)]).default_unit.as_deref(),
            Some("multi-user.target")
        );
        assert_eq!(cmdline(&[("3", Some("x"))]).default_unit, None);
        assert_eq!(
            cmdline(&[("quiet", None)]).show_status,
            Some(ShowStatus::Error)
        );
        let a = cmdline(&[("systemd.show_status", Some("auto")), ("quiet", None)]);
        assert_eq!(a.show_status, Some(ShowStatus::Auto));
    }

    #[test]
    fn what_was_reset_on_reload_is_not_the_serialization() {
        let mut a = cmdline(&[
            ("systemd.unit", Some("a.target")),
            ("systemd.machine_id", Some("firmware")),
        ]);
        a.action = Action::Test;
        a.serialization = Some(File::open("/dev/null").unwrap());
        a.reset();
        assert_eq!(a.default_unit, None);
        assert!(a.serialization.is_some() && a.machine_id_from_firmware);
        assert_eq!(a.action, Action::Test);
    }

    #[test]
    fn options_are_moved_to_the_front() {
        let (r, a, argv) = argv(&["x", "--user", "--unit", "a.target", "y", "--crash-shell"]);
        assert_eq!(r, Err(Errno::EINVAL));
        assert_eq!(
            (a.default_unit.as_deref(), a.crash_shell),
            (Some("a.target"), true)
        );
        assert_eq!(
            argv,
            [
                "systemd",
                "--user",
                "--unit",
                "a.target",
                "--crash-shell",
                "x",
                "y"
            ]
        );
    }

    #[test]
    fn user_mode_has_to_be_asked_for() {
        assert_eq!(argv(&["--user"]).0, Ok(()));
        assert_eq!(argv(&["--unit=a.target"]).0, Err(Errno::EINVAL));
        assert_eq!(argv(&["--test"]).0, Ok(()));
        assert_eq!(argv(&["--user", "-b"]).0, Err(Errno::EINVAL));
    }
}
