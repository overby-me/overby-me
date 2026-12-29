//! `src/systemctl/systemctl-show.c`

use std::collections::HashSet;
use std::io::Write;
use std::net::IpAddr;

use sd_basic::af_list::af_to_ipv4_ipv6;
use sd_basic::ansi_color::*;
use sd_basic::cgroup_util::{CGROUP_LIMIT_MAX, CGroupIOLimitType};
use sd_basic::cpu_set_util::{cpu_set_from_dbus, cpu_set_to_range_string};
use sd_basic::errno::errno_to_string;
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::exec_util::{
    ExecCommandFlags, exec_command_flags_from_strv, exec_command_flags_to_strv,
};
use sd_basic::exit_status::{ExitClean, ExitStatusClass, exit_status_to_string, is_clean_exit};
use sd_basic::format_util::format_bytes;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::hexdecoct::base64mem;
use sd_basic::hostname_setup::gethostname_malloc;
use sd_basic::id128::Id128;
use sd_basic::in_addr_util::in_addr_prefix_to_string;
use sd_basic::install::UnitFileState;
use sd_basic::ip_protocol_list::ip_protocol_to_tcp_udp;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, log_enabled};
use sd_basic::numa_util::Mpol;
use sd_basic::open_file::{OpenFile, OpenFileFlags, open_file_to_string};
use sd_basic::parse_util::{parse_boolean, safe_atou};
use sd_basic::path_util::{empty_to_root, path_extract_directory, path_extract_filename};
use sd_basic::percent_util::uint32_scale_to_percent;
use sd_basic::process_util::{
    ForkFlags, ForkResult, execvp_safe, pid_get_comm, pidref_safe_fork, sigchld_code_to_string,
};
use sd_basic::signal_util::signal_to_string;
use sd_basic::special::SPECIAL_ROOT_SLICE;
use sd_basic::string_util::{strna, yes_no};
use sd_basic::syslog_util::journal_field_valid;
use sd_basic::terminal_util::columns;
use sd_basic::time::{
    DualTimestamp, MSEC_PER_SEC, NSEC_PER_USEC, USEC_INFINITY, USEC_PER_MSEC, Usec,
    format_timespan, format_timestamp_relative, format_timestamp_style, timestamp_is_set, usec_add,
};
use sd_basic::unit_def::{
    ExecDirectoryType, UnitActiveState, unit_active_state_to_glyph, unit_dbus_path_from_name,
};
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_error_errno_field, log_full,
    log_info, log_warning_errno_field,
};
use sd_bus::{Bus, Message, ObjectPath};
use sd_bus_shared::bus_map_properties::{
    BusPropertiesMap, bus_map_all_properties, bus_map_id128, bus_map_job_id,
};
use sd_bus_shared::bus_print_properties::*;
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_unit_procs::unit_show_processes;
use sd_bus_shared::bus_unit_util::unit_info_compare;
use sd_bus_shared::bus_util::{BusTransport, bus_log_parse_error};
use sd_bus_shared::cgroup_show::{cgroup_show_flags, show_cgroup, show_cgroup_and_extra};
use sd_journal::logs_show::show_journal_by_unit;
use sd_journal::sd_journal::JournalFlags;

use sd_shared::output_mode::OutputFlags;
use sd_shared::pager::pager_have;
use sd_shared::pretty_print::{terminal_urlify, terminal_urlify_path};

use crate::list_machines::{MACHINE_INFO_PROPERTY_MAP, MachineInfo};
use crate::list_units::calc_next_elapse;
use crate::systemctl::Context;
use crate::util::*;

fn get_output_flags(c: &Context) -> OutputFlags {
    let mut flags = OutputFlags::empty();
    flags.set(
        OutputFlags::SHOW_ALL,
        c.print_flags.contains(BusPrintPropertyFlags::SHOW_EMPTY),
    );
    flags.set(OutputFlags::FULL_WIDTH, c.full || !on_tty() || pager_have());
    flags.set(OutputFlags::COLOR, colors_enabled());
    flags.set(OutputFlags::WARN_CUTOFF, !c.quiet);
    flags
}

/// A command and what became of its last process.
struct ExecStatusInfo {
    name: String,
    path: String,
    argv: Vec<String>,
    ignore: bool,
    start_timestamp: Usec,
    exit_timestamp: Usec,
    pid: u32,
    code: i32,
    status: i32,
    flags: ExecCommandFlags,
}

/// Reads the array of a property, whose name ends in "Ex" for the kind with all flags.
fn exec_status_info_deserialize(name: &str, m: &Message) -> Result<Vec<ExecStatusInfo>> {
    type Fields<T> = (
        String,
        Vec<String>,
        T,
        Usec,
        Usec,
        Usec,
        Usec,
        u32,
        i32,
        i32,
    );
    let info = |(path, argv, (), start, _, exit, _, pid, code, status): Fields<()>,
                flags: ExecCommandFlags| {
        ExecStatusInfo {
            name: name.into(),
            path,
            argv,
            ignore: flags.contains(ExecCommandFlags::IGNORE_FAILURE),
            start_timestamp: start,
            exit_timestamp: exit,
            pid,
            code,
            status,
            flags,
        }
    };

    if name.ends_with("Ex") {
        let l = m
            .read::<Vec<Fields<Vec<String>>>>()
            .map_err(bus_log_parse_error)?;
        l.into_iter()
            .map(|(path, argv, ex_opts, a, b, c, d, pid, code, status)| {
                let flags = exec_command_flags_from_strv(&ex_opts).map_err(|e| {
                    log_error_errno!(e, "Failed to convert strv to ExecCommandFlags")
                })?;
                Ok(info((path, argv, (), a, b, c, d, pid, code, status), flags))
            })
            .collect()
    } else {
        let l = m.read::<Vec<Fields<bool>>>().map_err(bus_log_parse_error)?;
        Ok(l.into_iter()
            .map(|(path, argv, ignore, a, b, c, d, pid, code, status)| {
                let flags = if ignore {
                    ExecCommandFlags::IGNORE_FAILURE
                } else {
                    ExecCommandFlags::empty()
                };
                info((path, argv, (), a, b, c, d, pid, code, status), flags)
            })
            .collect())
    }
}

struct UnitCondition {
    name: String,
    param: String,
    trigger: bool,
    negate: bool,
    /// Negative if it was not met.
    tristate: i32,
}

#[derive(Clone, Copy, Default)]
struct QuotaInfo {
    /// `None` if there is no accounting.
    usage: Option<u64>,
    /// `None` if it is not enforced.
    limit: Option<u64>,
}

struct UnitStatusInfo {
    id: Option<String>,
    load_state: Option<String>,
    active_state: Option<String>,
    freezer_state: Option<String>,
    sub_state: Option<String>,
    unit_file_state: Option<String>,
    unit_file_preset: Option<String>,
    description: Option<String>,
    following: Option<String>,
    documentation: Vec<String>,
    fragment_path: Option<String>,
    source_path: Option<String>,
    control_group: Option<String>,
    dropin_paths: Vec<String>,
    triggered_by: Vec<String>,
    triggers: Vec<String>,
    load_error: Option<String>,
    result: Option<String>,

    inactive_exit_timestamp: Usec,
    inactive_exit_timestamp_monotonic: Usec,
    active_enter_timestamp: Usec,
    active_exit_timestamp: Usec,
    inactive_enter_timestamp: Usec,
    runtime_max_sec: Usec,
    job_id: u32,
    invocation_id: Id128,
    need_daemon_reload: bool,
    transient: bool,

    // Services
    running: bool,
    main_pid: u32,
    control_pid: u32,
    status_text: Option<String>,
    status_bus_error: Option<String>,
    status_varlink_error: Option<String>,
    status_errno: i32,
    fd_store_max: u32,
    n_fd_store: u32,
    start_timestamp: Usec,
    exit_timestamp: Usec,
    exit_code: i32,
    exit_status: i32,
    log_namespace: Option<String>,

    condition_timestamp: Usec,
    condition_result: bool,
    conditions: Vec<UnitCondition>,
    assert_timestamp: Usec,
    assert_result: bool,
    failed_assert: Option<UnitCondition>,
    next_elapse_real: Usec,
    next_elapse_monotonic: Usec,

    // Sockets
    n_accepted: u32,
    n_connections: u32,
    n_refused: u32,
    accept: bool,
    /// Type and address.
    listen: Vec<(String, String)>,

    /// Of devices.
    sysfs_path: Option<String>,
    /// Of mounts and automounts.
    where_: Option<String>,
    /// Of swaps and mounts.
    what: Option<String>,

    // Slices
    concurrency_hard_max: u32,
    concurrency_soft_max: u32,
    activating_concurrency_max: u32,
    n_currently_active: u32,

    // Control groups
    memory_current: u64,
    memory_peak: u64,
    memory_swap_current: u64,
    memory_swap_peak: u64,
    memory_zswap_current: u64,
    memory_min: u64,
    memory_low: u64,
    startup_memory_low: u64,
    memory_high: u64,
    startup_memory_high: u64,
    memory_max: u64,
    startup_memory_max: u64,
    memory_swap_max: u64,
    startup_memory_swap_max: u64,
    memory_zswap_max: u64,
    startup_memory_zswap_max: u64,
    memory_limit: u64,
    memory_available: u64,
    cpu_usage_nsec: u64,
    tasks_current: u64,
    tasks_max: u64,
    ip_ingress_bytes: u64,
    ip_egress_bytes: u64,
    io_read_bytes: u64,
    io_write_bytes: u64,

    state_quota: QuotaInfo,
    cache_quota: QuotaInfo,
    logs_quota: QuotaInfo,

    exec_status_info: Vec<ExecStatusInfo>,
}

impl Default for UnitStatusInfo {
    /// What holds if the manager does not say anything, e.g. since the type of unit does not have it.
    fn default() -> Self {
        Self {
            id: None,
            load_state: None,
            active_state: None,
            freezer_state: None,
            sub_state: None,
            unit_file_state: None,
            unit_file_preset: None,
            description: None,
            following: None,
            documentation: vec![],
            fragment_path: None,
            source_path: None,
            control_group: None,
            dropin_paths: vec![],
            triggered_by: vec![],
            triggers: vec![],
            load_error: None,
            result: None,
            inactive_exit_timestamp: 0,
            inactive_exit_timestamp_monotonic: 0,
            active_enter_timestamp: 0,
            active_exit_timestamp: 0,
            inactive_enter_timestamp: 0,
            runtime_max_sec: USEC_INFINITY,
            job_id: 0,
            invocation_id: Id128::NULL,
            need_daemon_reload: false,
            transient: false,
            running: false,
            main_pid: 0,
            control_pid: 0,
            status_text: None,
            status_bus_error: None,
            status_varlink_error: None,
            status_errno: 0,
            fd_store_max: 0,
            n_fd_store: 0,
            start_timestamp: 0,
            exit_timestamp: 0,
            exit_code: 0,
            exit_status: 0,
            log_namespace: None,
            condition_timestamp: 0,
            condition_result: false,
            conditions: vec![],
            assert_timestamp: 0,
            assert_result: false,
            failed_assert: None,
            next_elapse_real: 0,
            next_elapse_monotonic: 0,
            n_accepted: 0,
            n_connections: 0,
            n_refused: 0,
            accept: false,
            listen: vec![],
            sysfs_path: None,
            where_: None,
            what: None,
            concurrency_hard_max: u32::MAX,
            concurrency_soft_max: u32::MAX,
            activating_concurrency_max: u32::MAX,
            n_currently_active: 0,
            memory_current: u64::MAX,
            memory_peak: CGROUP_LIMIT_MAX,
            memory_swap_current: CGROUP_LIMIT_MAX,
            memory_swap_peak: CGROUP_LIMIT_MAX,
            memory_zswap_current: CGROUP_LIMIT_MAX,
            memory_min: 0,
            memory_low: 0,
            startup_memory_low: 0,
            memory_high: CGROUP_LIMIT_MAX,
            startup_memory_high: CGROUP_LIMIT_MAX,
            memory_max: CGROUP_LIMIT_MAX,
            startup_memory_max: CGROUP_LIMIT_MAX,
            memory_swap_max: CGROUP_LIMIT_MAX,
            startup_memory_swap_max: CGROUP_LIMIT_MAX,
            memory_zswap_max: CGROUP_LIMIT_MAX,
            startup_memory_zswap_max: CGROUP_LIMIT_MAX,
            memory_limit: CGROUP_LIMIT_MAX,
            memory_available: CGROUP_LIMIT_MAX,
            cpu_usage_nsec: u64::MAX,
            tasks_current: u64::MAX,
            tasks_max: u64::MAX,
            ip_ingress_bytes: u64::MAX,
            ip_egress_bytes: u64::MAX,
            io_read_bytes: u64::MAX,
            io_write_bytes: u64::MAX,
            state_quota: QuotaInfo::default(),
            cache_quota: QuotaInfo::default(),
            logs_quota: QuotaInfo::default(),
            exec_status_info: vec![],
        }
    }
}

type UnitMap = &'static [BusPropertiesMap<UnitStatusInfo>];

static PROPERTY_MAP: UnitMap = &[
    bus_property!("Id", "s", id),
    bus_property!("LoadState", "s", load_state),
    bus_property!("ActiveState", "s", active_state),
    bus_property!("FreezerState", "s", freezer_state),
    bus_property!("Documentation", "as", documentation),
];

const EXEC: &str = "a(sasbttttuii)";
const EXEC_EX: &str = "a(sasasttttuii)";

static STATUS_MAP: UnitMap = &[
    bus_property!("Id", "s", id),
    bus_property!("LoadState", "s", load_state),
    bus_property!("ActiveState", "s", active_state),
    bus_property!("FreezerState", "s", freezer_state),
    bus_property!("SubState", "s", sub_state),
    bus_property!("Job", "(uo)", job_id, bus_map_job_id),
    bus_property!("UnitFileState", "s", unit_file_state),
    bus_property!("UnitFilePreset", "s", unit_file_preset),
    bus_property!("Description", "s", description),
    bus_property!("Following", "s", following),
    bus_property!("Documentation", "as", documentation),
    bus_property!("FragmentPath", "s", fragment_path),
    bus_property!("SourcePath", "s", source_path),
    bus_property!("ControlGroup", "s", control_group),
    bus_property!("DropInPaths", "as", dropin_paths),
    bus_property!("LoadError", "(ss)", load_error, map_load_error),
    bus_property!("Result", "s", result),
    bus_property!("TriggeredBy", "as", triggered_by),
    bus_property!("Triggers", "as", triggers),
    bus_property!("InactiveExitTimestamp", "t", inactive_exit_timestamp),
    bus_property!(
        "InactiveExitTimestampMonotonic",
        "t",
        inactive_exit_timestamp_monotonic
    ),
    bus_property!("ActiveEnterTimestamp", "t", active_enter_timestamp),
    bus_property!("ActiveExitTimestamp", "t", active_exit_timestamp),
    bus_property!("InactiveEnterTimestamp", "t", inactive_enter_timestamp),
    bus_property!("RuntimeMaxUSec", "t", runtime_max_sec),
    bus_property!("InvocationID", "ay", invocation_id, bus_map_id128),
    bus_property!("NeedDaemonReload", "b", need_daemon_reload),
    bus_property!("Transient", "b", transient),
    bus_property!("ExecMainPID", "u", main_pid),
    bus_property!("MainPID", "u", => map_main_pid),
    bus_property!("ControlPID", "u", control_pid),
    bus_property!("StatusText", "s", status_text),
    bus_property!("StatusErrno", "i", status_errno),
    bus_property!("StatusBusError", "s", status_bus_error),
    bus_property!("StatusVarlinkError", "s", status_varlink_error),
    bus_property!("FileDescriptorStoreMax", "u", fd_store_max),
    bus_property!("NFileDescriptorStore", "u", n_fd_store),
    bus_property!("ExecMainStartTimestamp", "t", start_timestamp),
    bus_property!("ExecMainExitTimestamp", "t", exit_timestamp),
    bus_property!("ExecMainCode", "i", exit_code),
    bus_property!("ExecMainStatus", "i", exit_status),
    bus_property!("LogNamespace", "s", log_namespace),
    bus_property!("ConditionTimestamp", "t", condition_timestamp),
    bus_property!("ConditionResult", "b", condition_result),
    bus_property!("Conditions", "a(sbbsi)", => map_conditions),
    bus_property!("AssertTimestamp", "t", assert_timestamp),
    bus_property!("AssertResult", "b", assert_result),
    bus_property!("Asserts", "a(sbbsi)", => map_asserts),
    bus_property!("NextElapseUSecRealtime", "t", next_elapse_real),
    bus_property!("NextElapseUSecMonotonic", "t", next_elapse_monotonic),
    bus_property!("NAccepted", "u", n_accepted),
    bus_property!("NConnections", "u", n_connections),
    bus_property!("NRefused", "u", n_refused),
    bus_property!("Accept", "b", accept),
    bus_property!("Listen", "a(ss)", => map_listen),
    bus_property!("SysFSPath", "s", sysfs_path),
    bus_property!("Where", "s", where_),
    bus_property!("What", "s", what),
    bus_property!("ConcurrencyHardMax", "u", concurrency_hard_max),
    bus_property!("ConcurrencySoftMax", "u", concurrency_soft_max),
    bus_property!("ActivatingConcurrencyMax", "u", activating_concurrency_max),
    bus_property!("NCurrentlyActive", "u", n_currently_active),
    bus_property!("MemoryCurrent", "t", memory_current),
    bus_property!("MemoryPeak", "t", memory_peak),
    bus_property!("MemorySwapCurrent", "t", memory_swap_current),
    bus_property!("MemorySwapPeak", "t", memory_swap_peak),
    bus_property!("MemoryZSwapCurrent", "t", memory_zswap_current),
    bus_property!("MemoryAvailable", "t", memory_available),
    bus_property!("MemoryMin", "t", memory_min),
    bus_property!("MemoryLow", "t", memory_low),
    bus_property!("StartupMemoryLow", "t", startup_memory_low),
    bus_property!("MemoryHigh", "t", memory_high),
    bus_property!("StartupMemoryHigh", "t", startup_memory_high),
    bus_property!("MemoryMax", "t", memory_max),
    bus_property!("StartupMemoryMax", "t", startup_memory_max),
    bus_property!("MemorySwapMax", "t", memory_swap_max),
    bus_property!("StartupMemorySwapMax", "t", startup_memory_swap_max),
    bus_property!("MemoryZSwapMax", "t", memory_zswap_max),
    bus_property!("StartupMemoryZSwapMax", "t", startup_memory_zswap_max),
    bus_property!("MemoryLimit", "t", memory_limit),
    bus_property!("CPUUsageNSec", "t", cpu_usage_nsec),
    bus_property!("TasksCurrent", "t", tasks_current),
    bus_property!("TasksMax", "t", tasks_max),
    bus_property!("IPIngressBytes", "t", ip_ingress_bytes),
    bus_property!("IPEgressBytes", "t", ip_egress_bytes),
    bus_property!("IOReadBytes", "t", io_read_bytes),
    bus_property!("IOWriteBytes", "t", io_write_bytes),
    bus_property!("StateDirectoryQuotaUsage", "(tt)", state_quota, map_quota),
    bus_property!("CacheDirectoryQuotaUsage", "(tt)", cache_quota, map_quota),
    bus_property!("LogsDirectoryQuotaUsage", "(tt)", logs_quota, map_quota),
    bus_property!("ExecCondition", EXEC, => map_exec),
    bus_property!("ExecConditionEx", EXEC_EX, => map_exec),
    bus_property!("ExecStartPre", EXEC, => map_exec),
    bus_property!("ExecStartPreEx", EXEC_EX, => map_exec),
    bus_property!("ExecStart", EXEC, => map_exec),
    bus_property!("ExecStartEx", EXEC_EX, => map_exec),
    bus_property!("ExecStartPost", EXEC, => map_exec),
    bus_property!("ExecStartPostEx", EXEC_EX, => map_exec),
    bus_property!("ExecReload", EXEC, => map_exec),
    bus_property!("ExecReloadEx", EXEC_EX, => map_exec),
    bus_property!("ExecReloadPost", EXEC, => map_exec),
    bus_property!("ExecReloadPostEx", EXEC_EX, => map_exec),
    bus_property!("ExecStopPre", EXEC, => map_exec),
    bus_property!("ExecStop", EXEC, => map_exec),
    bus_property!("ExecStopEx", EXEC_EX, => map_exec),
    bus_property!("ExecStopPost", EXEC, => map_exec),
    bus_property!("ExecStopPostEx", EXEC_EX, => map_exec),
];

fn map_main_pid(i: &mut UnitStatusInfo, _: &str, m: &Message) -> Result {
    i.main_pid = m.read()?;
    i.running = i.main_pid > 0;
    Ok(())
}

fn map_load_error(p: &mut Option<String>, _: &str, m: &Message) -> Result {
    let (_, message) = m.read::<(&str, String)>()?;
    if !message.is_empty() {
        *p = Some(message);
    }
    Ok(())
}

fn map_listen(i: &mut UnitStatusInfo, _: &str, m: &Message) -> Result {
    i.listen = m.read()?;
    Ok(())
}

fn read_conditions(m: &Message) -> Result<impl DoubleEndedIterator<Item = UnitCondition> + use<>> {
    let l = m.read::<Vec<(String, bool, bool, String, i32)>>()?;
    Ok(l.into_iter()
        .map(|(name, trigger, negate, param, tristate)| UnitCondition {
            name,
            param,
            trigger,
            negate,
            tristate,
        }))
}

/// The manager sends them in reverse.
fn map_conditions(i: &mut UnitStatusInfo, _: &str, m: &Message) -> Result {
    i.conditions = read_conditions(m)?.rev().collect();
    Ok(())
}

fn map_asserts(i: &mut UnitStatusInfo, _: &str, m: &Message) -> Result {
    for a in read_conditions(m)? {
        if a.tristate < 0 && (!a.trigger || i.failed_assert.is_none()) {
            i.failed_assert = Some(a);
        }
    }
    Ok(())
}

fn map_exec(i: &mut UnitStatusInfo, member: &str, m: &Message) -> Result {
    i.exec_status_info
        .extend(exec_status_info_deserialize(member, m)?);
    Ok(())
}

fn map_quota(q: &mut QuotaInfo, _: &str, m: &Message) -> Result {
    let (usage, limit) = m.read::<(u64, u64)>()?;
    *q = QuotaInfo {
        usage: (usage != u64::MAX).then_some(usage),
        limit: (limit != u64::MAX).then_some(limit),
    };
    Ok(())
}

/// The sequence for a state, and the one to end it.
fn format_active_state(active_state: Option<&str>) -> (&'static str, &'static str) {
    match active_state {
        Some("failed") => (ansi_highlight_red(), ansi_normal()),
        Some("active" | "reloading" | "refreshing") => (ansi_highlight_green(), ansi_normal()),
        _ => ("", ""),
    }
}

fn format_enable_state(enable_state: Option<&str>) -> (&'static str, &'static str) {
    match enable_state {
        Some("disabled") => (ansi_highlight_yellow(), ansi_normal()),
        Some("enabled") => (ansi_highlight_green(), ansi_normal()),
        _ => ("", ""),
    }
}

fn bytes(u: u64) -> String {
    format_bytes(u)
}

fn relative(t: Usec) -> String {
    format_timestamp_relative(t).unwrap_or_default()
}

/// "status=1/FAILURE" or "signal=TERM".
fn format_exit(code: i32, status: i32) -> String {
    if code != libc::CLD_EXITED {
        return format!("signal={}", signal_to_string(status));
    }
    match exit_status_to_string(status, ExitStatusClass::LIBC | ExitStatusClass::SYSTEMD) {
        Some(c) => format!("status={status}/{c}"),
        None => format!("status={status}"),
    }
}

fn print_loaded(i: &UnitStatusInfo) {
    let (on, off) = match i.load_state.as_deref() {
        Some("error" | "not-found" | "bad-setting") => (ansi_highlight_red(), ansi_normal()),
        _ => ("", ""),
    };
    let load_state = strna(i.load_state.as_deref());
    let path = i.source_path.as_deref().or(i.fragment_path.as_deref());
    let path = path.map(|p| terminal_urlify_path(p, None).unwrap_or_else(|_| p.into()));

    print!("     Loaded: {on}{load_state}{off}");
    match (&i.load_error, &path, &i.unit_file_state) {
        (Some(load_error), ..) => print!(" (Reason: {load_error})"),
        (None, Some(path), Some(unit_file_state)) => {
            let (enable_on, enable_off) = format_enable_state(Some(unit_file_state));
            print!(" ({path}; {enable_on}{unit_file_state}{enable_off}");
            let (preset_on, preset_off) = format_enable_state(i.unit_file_preset.as_deref());
            let preset = i
                .unit_file_preset
                .as_deref()
                .filter(|_| show_preset_for_state(UnitFileState::from_string(unit_file_state)));
            match preset {
                Some(preset) => print!("; preset: {preset_on}{preset}{preset_off})"),
                None => print!("{preset_on}{preset_off})"),
            }
        }
        (None, Some(path), None) => print!(" ({path})"),
        (None, None, _) => {}
    }
    println!();
}

/// Drop-ins of the same directory share a line.
fn print_dropins(i: &UnitStatusInfo) {
    let mut dir: Option<String> = None;
    let mut last = false;
    for (n, dropin) in i.dropin_paths.iter().enumerate() {
        if dir.is_none() || last {
            print!(
                "{}",
                if dir.is_some() {
                    "             "
                } else {
                    "    Drop-In: "
                }
            );
            match path_extract_directory(dropin) {
                Ok(d) => {
                    print!("{d}\n             {}", glyph(Glyph::TreeRight));
                    dir = Some(d);
                }
                Err(e) => {
                    log_error_errno!(e, "Failed to extract directory of '{dropin}'");
                    break;
                }
            }
        }

        let next = i.dropin_paths.get(n + 1);
        last = !next.is_some_and(|next| dir.as_ref().is_some_and(|d| next.starts_with(d.as_str())));

        let basename = match path_extract_filename(dropin) {
            Ok(b) => b,
            Err(e) => {
                log_error_errno!(e, "Failed to extract file name of '{dropin}'");
                break;
            }
        };
        let df = terminal_urlify_path(dropin, Some(&basename)).unwrap_or_else(|_| dropin.clone());
        print!("{df}{}", if last { "\n" } else { ", " });
    }
}

fn print_active(c: &Context, i: &UnitStatusInfo) {
    let active_state = i.active_state.as_deref();
    let (on, off) = format_active_state(active_state);
    print!("     Active: {on}{}", strna(active_state));
    if let Some(ss) = i.sub_state.as_deref().filter(|ss| active_state != Some(ss)) {
        print!(" ({ss})");
    }
    print!("{off}");

    if let Some(fs) = i.freezer_state.as_deref().filter(|fs| *fs != "running") {
        print!(" {}({fs}){}", ansi_highlight_yellow(), ansi_normal());
    }
    if let Some(result) = i.result.as_deref().filter(|r| *r != "success") {
        print!(" (Result: {result})");
    }

    let timestamp = match active_state {
        Some("active" | "reloading" | "refreshing") => i.active_enter_timestamp,
        Some("inactive" | "failed") => i.inactive_enter_timestamp,
        Some("activating") => i.inactive_exit_timestamp,
        _ => i.active_exit_timestamp,
    };
    if !timestamp_is_set(timestamp) {
        println!();
        return;
    }
    println!(" since {}; {}", c.timestamp(timestamp), relative(timestamp));

    if active_state == Some("active") && i.runtime_max_sec < USEC_INFINITY {
        let until = usec_add(timestamp, i.runtime_max_sec);
        println!("      Until: {}; {}", c.timestamp(until), relative(until));
    }

    if !i.id.as_deref().unwrap_or("").ends_with(".target")
        && matches!(active_state, Some("inactive" | "failed"))
        && timestamp_is_set(i.active_enter_timestamp)
        && timestamp_is_set(i.active_exit_timestamp)
        && i.active_exit_timestamp >= i.active_enter_timestamp
    {
        let duration = i.active_exit_timestamp - i.active_enter_timestamp;
        println!("   Duration: {}", format_timespan(duration, MSEC_PER_SEC));
    }
}

fn print_triggers(bus: &Bus, units: &[String], title: &str, by_state: bool) {
    for (n, t) in units.iter().enumerate() {
        let state = get_state_one_unit(bus, t).ok();
        let (on, off) = format_active_state(state.map(UnitActiveState::as_str));
        let icon = if by_state {
            state.map(unit_active_state_to_glyph)
        } else {
            Some(Glyph::BlackCircle)
        };
        let title = if n == 0 { title } else { "            " };
        println!("{title} {on}{}{off} {t}", icon.map_or("", glyph));
    }
}

fn print_conditions(c: &Context, i: &UnitStatusInfo) {
    if !i.condition_result && i.condition_timestamp > 0 {
        println!(
            "  Condition: start {}condition unmet{} at {}; {}",
            ansi_highlight_yellow(),
            ansi_normal(),
            c.timestamp(i.condition_timestamp),
            relative(i.condition_timestamp)
        );
        let unmet: Vec<_> = i.conditions.iter().filter(|c| c.tristate < 0).collect();
        for (n, c) in unmet.iter().enumerate() {
            println!(
                "             {} {}={}{}{} was not met",
                glyph(if n + 1 < unmet.len() {
                    Glyph::TreeBranch
                } else {
                    Glyph::TreeRight
                }),
                c.name,
                if c.trigger { "|" } else { "" },
                if c.negate { "!" } else { "" },
                c.param
            );
        }
    }

    if !i.assert_result && i.assert_timestamp > 0 {
        println!(
            "     Assert: start {}assertion failed{} at {}; {}",
            ansi_highlight_red(),
            ansi_normal(),
            c.timestamp(i.assert_timestamp),
            relative(i.assert_timestamp)
        );
        match &i.failed_assert {
            Some(a) if a.trigger => {
                println!("             none of the trigger assertions were met")
            }
            Some(a) => {
                println!(
                    "             {}={}{} was not met",
                    a.name,
                    if a.negate { "!" } else { "" },
                    a.param
                );
            }
            None => {}
        }
    }
}

/// The control and main processes. Those that are shown as part of a command are left out.
fn print_processes(c: &Context, i: &mut UnitStatusInfo) {
    for p in &i.exec_status_info {
        // Those that did not exit are below, and an Ex property says the same as the one without.
        if p.code == 0 || p.name.ends_with("Ex") {
            continue;
        }

        let argv =
            (!p.argv.is_empty()).then(|| quote_command_line(&p.argv, ShellEscapeFlags::EMPTY));
        let (on, off) = if is_clean_exit(p.code, p.status, ExitClean::Daemon, None) {
            ("", "")
        } else {
            (
                if p.ignore {
                    ansi_highlight_yellow()
                } else {
                    ansi_highlight_red()
                },
                ansi_normal(),
            )
        };
        println!(
            "    Process: {} {}={} {on}(code={}, {}){off}",
            p.pid,
            p.name,
            strna(argv.as_deref()),
            sigchld_code_to_string(p.code).unwrap_or("(null)"),
            format_exit(p.code, p.status)
        );

        if i.main_pid == p.pid
            && i.start_timestamp == p.start_timestamp
            && i.exit_timestamp == p.start_timestamp
        {
            i.main_pid = 0;
        }
        if p.pid == i.control_pid {
            i.control_pid = 0;
        }
    }

    if i.main_pid == 0 && i.control_pid == 0 {
        return;
    }
    let print_comm = |pid: u32| {
        if c.transport == BusTransport::Local
            && let Ok(comm) = pid_get_comm(pid as libc::pid_t)
        {
            print!(" ({comm})");
        }
    };
    if i.main_pid > 0 {
        print!("   Main PID: {}", i.main_pid);
        if i.running {
            print_comm(i.main_pid);
        } else if i.exit_code > 0 {
            print!(
                " (code={}, {})",
                sigchld_code_to_string(i.exit_code).unwrap_or("(null)"),
                format_exit(i.exit_code, i.exit_status)
            );
        }
    }
    if i.control_pid > 0 {
        // Abbreviated in the first column so that it is aligned.
        print!(
            "{}{}",
            if i.main_pid > 0 {
                "; Control PID: "
            } else {
                "  Cntrl PID: "
            },
            i.control_pid
        );
        print_comm(i.control_pid);
    }
    println!();
}

fn print_status_errors(i: &UnitStatusInfo) {
    let mut l = vec![];
    if i.status_errno > 0 {
        l.push(format!(
            "code: {} ({})",
            i.status_errno,
            errno_to_string(i.status_errno)
        ));
    }
    l.extend(i.status_bus_error.as_ref().map(|e| format!("D-Bus: {e}")));
    l.extend(
        i.status_varlink_error
            .as_ref()
            .map(|e| format!("Varlink: {e}")),
    );
    if !l.is_empty() {
        println!("      Error: {}", l.join("; "));
    }
}

fn print_slice(i: &UnitStatusInfo) {
    let (soft, hard, activating) = (
        i.concurrency_soft_max,
        i.concurrency_hard_max,
        i.activating_concurrency_max,
    );
    print!(" Act. Units: {}", i.n_currently_active);
    if soft != u32::MAX || hard != u32::MAX || activating != u32::MAX {
        let mut l = vec![];
        if soft != u32::MAX && soft < hard {
            l.push(format!("soft limit: {soft}"));
        }
        if hard != u32::MAX {
            l.push(format!("hard limit: {hard}"));
        }
        if activating != u32::MAX {
            l.push(format!("activating limit: {activating}"));
        }
        print!(" ({})", l.join("; "));
    }
    println!();
}

fn print_memory(i: &UnitStatusInfo) {
    let limited = |u: u64| u != CGROUP_LIMIT_MAX;
    let show_peak = limited(i.memory_peak);
    let show_swap_peak = i.memory_swap_peak != 0 && limited(i.memory_swap_peak);

    if i.memory_current == u64::MAX {
        if show_peak {
            print!("   Mem peak: {}", bytes(i.memory_peak));
            if show_swap_peak {
                print!(" (swap: {})", bytes(i.memory_swap_peak));
            }
            println!();
        }
        return;
    }
    print!("     Memory: {}", bytes(i.memory_current));

    let mut l = vec![];
    let protection = |u: u64| {
        if limited(u) {
            bytes(u)
        } else {
            "infinity".into()
        }
    };
    for (what, value) in [
        ("min", i.memory_min),
        ("low", i.memory_low),
        ("low (startup)", i.startup_memory_low),
    ] {
        if value > 0 {
            l.push(format!("{what}: {}", protection(value)));
        }
    }
    for (what, value) in [
        ("high", i.memory_high),
        ("high (startup)", i.startup_memory_high),
        ("max", i.memory_max),
        ("max (startup)", i.startup_memory_max),
        ("swap max", i.memory_swap_max),
        ("swap max (startup)", i.startup_memory_swap_max),
        ("zswap max", i.memory_zswap_max),
        ("zswap max (startup)", i.startup_memory_zswap_max),
        ("limit", i.memory_limit),
    ] {
        if limited(value) {
            l.push(format!("{what}: {}", bytes(value)));
        }
    }
    // Only interesting if there is a limit of its own.
    if limited(i.memory_available) && (limited(i.memory_high) || limited(i.memory_max)) {
        l.push(format!("available: {}", bytes(i.memory_available)));
    }
    if show_peak {
        l.push(format!("peak: {}", bytes(i.memory_peak)));
    }
    // Without a peak nothing is swapped now either.
    if show_swap_peak {
        l.push(format!(
            "swap: {}, swap peak: {}",
            bytes(i.memory_swap_current),
            bytes(i.memory_swap_peak)
        ));
    }
    if i.memory_zswap_current != 0 && limited(i.memory_zswap_current) {
        l.push(format!("zswap: {}", bytes(i.memory_zswap_current)));
    }
    if !l.is_empty() {
        print!(" ({})", l.join(", "));
    }
    println!();
}

fn print_resources(i: &UnitStatusInfo) {
    if i.ip_ingress_bytes != u64::MAX && i.ip_egress_bytes != u64::MAX {
        println!(
            "         IP: {} in, {} out",
            bytes(i.ip_ingress_bytes),
            bytes(i.ip_egress_bytes)
        );
    }
    if i.io_read_bytes != u64::MAX && i.io_write_bytes != u64::MAX {
        println!(
            "         IO: {} read, {} written",
            bytes(i.io_read_bytes),
            bytes(i.io_write_bytes)
        );
    }
    if i.tasks_current != u64::MAX {
        print!("      Tasks: {}", i.tasks_current);
        if i.tasks_max != u64::MAX {
            print!("{} (limit: {}){}", ansi_grey(), i.tasks_max, ansi_normal());
        }
        println!();
    }
    if i.n_fd_store > 0 || i.fd_store_max > 0 {
        println!(
            "   FD Store: {}{} (limit: {}){}",
            i.n_fd_store,
            ansi_grey(),
            i.fd_store_max,
            ansi_normal()
        );
    }
    print_memory(i);
    if i.cpu_usage_nsec != u64::MAX {
        println!(
            "        CPU: {}",
            format_timespan(i.cpu_usage_nsec / NSEC_PER_USEC, USEC_PER_MSEC)
        );
    }
    for (dt, q) in [
        (ExecDirectoryType::State, &i.state_quota),
        (ExecDirectoryType::Cache, &i.cache_quota),
        (ExecDirectoryType::Logs, &i.logs_quota),
    ] {
        if let Some(usage) = q.usage {
            let limit = q
                .limit
                .map_or_else(String::new, |l| format!(" (max: {})", bytes(l)));
            println!("        {dt}: {}{limit}", bytes(usage));
        }
    }
}

impl Context {
    fn timestamp(&self, t: Usec) -> String {
        format_timestamp_style(t, self.timestamp_style).unwrap_or_default()
    }
}

/// The readable version of what is known about a unit, `print_property()` is the other one.
fn print_status_info(c: &Context, bus: &Bus, i: &mut UnitStatusInfo, ellipsized: &mut bool) {
    let id = i.id.clone().unwrap_or_default();

    let (on, off) = format_active_state(i.active_state.as_deref());
    let state = i
        .active_state
        .as_deref()
        .and_then(UnitActiveState::from_string);
    print!(
        "{on}{}{off} {}",
        state.map_or("", |s| glyph(unit_active_state_to_glyph(s))),
        strna(i.id.as_deref())
    );
    if let Some(description) = i.description.as_ref().filter(|d| **d != id) {
        print!(" - {description}");
    }
    println!();

    if let Some(following) = &i.following {
        println!("    Follows: unit currently follows state of {following}");
    }
    print_loaded(i);
    if i.transient {
        println!("  Transient: yes");
    }
    print_dropins(i);
    print_active(c, i);
    if i.job_id != 0 {
        println!("        Job: {}", i.job_id);
    }
    if !i.invocation_id.is_null() {
        println!(" Invocation: {}", i.invocation_id);
    }

    print_triggers(bus, &i.triggered_by, "TriggeredBy:", true);
    if id.ends_with(".timer") {
        let next = DualTimestamp {
            realtime: i.next_elapse_real,
            monotonic: i.next_elapse_monotonic,
        };
        let next_elapse = calc_next_elapse(&DualTimestamp::now(), &next);
        if timestamp_is_set(next_elapse) {
            println!(
                "    Trigger: {}; {}",
                c.timestamp(next_elapse),
                relative(next_elapse)
            );
        } else {
            println!("    Trigger: n/a");
        }
    }
    print_triggers(bus, &i.triggers, "   Triggers:", false);

    print_conditions(c, i);

    if let Some(sysfs_path) = &i.sysfs_path {
        println!("     Device: {sysfs_path}");
    }
    if let Some(where_) = &i.where_ {
        println!("      Where: {where_}");
    }
    if let Some(what) = &i.what {
        println!("       What: {what}");
    }
    for (n, t) in i.documentation.iter().enumerate() {
        println!(
            "   {:>9} {}",
            if n == 0 { "Docs:" } else { "" },
            terminal_urlify(t, t)
        );
    }
    for (n, (type_, address)) in i.listen.iter().enumerate() {
        println!(
            "   {:>9} {address} ({type_})",
            if n == 0 { "Listen:" } else { "" }
        );
    }
    if i.accept {
        print!(
            "   Accepted: {}; Connected: {};",
            i.n_accepted, i.n_connections
        );
        if i.n_refused > 0 {
            print!("   Refused: {}", i.n_refused);
        }
        println!();
    }

    print_processes(c, i);
    if let Some(status_text) = &i.status_text {
        println!(
            "     Status: \"{}{status_text}{}\"",
            ansi_highlight_cyan(),
            ansi_normal()
        );
    }
    print_status_errors(i);
    if id.ends_with(".slice") {
        print_slice(i);
    }
    print_resources(i);

    if let Some(control_group) = &i.control_group {
        println!("     CGroup: {control_group}");
        print_cgroup(
            c,
            bus,
            &id,
            &id,
            Some(control_group),
            "             ",
            &[i.main_pid, i.control_pid],
        );
    }

    if i.id.is_some() && c.transport == BusTransport::Local {
        let r = show_journal_by_unit(
            &mut sd_basic::stdio::stdout(),
            &id,
            i.log_namespace.as_deref(),
            c.output,
            0,
            i.inactive_exit_timestamp_monotonic,
            c.lines,
            get_output_flags(c) | OutputFlags::BEGIN_NEWLINE,
            JournalFlags::LOCAL_ONLY,
            c.is_system(),
            ellipsized,
        );
        // It logs what is wrong.
        let _ = r;
    }

    if i.need_daemon_reload {
        warn_unit_file_changed(c, &id);
    }
}

/// `name` is only for the message if that does not work.
fn print_cgroup(
    c: &Context,
    bus: &Bus,
    unit: &str,
    name: &str,
    control_group: Option<&str>,
    prefix: &str,
    extra: &[u32],
) {
    let n_columns = (columns() as usize).saturating_sub(prefix.len());
    let flags = get_output_flags(c);
    let Err(e) = unit_show_processes(bus, unit, control_group, prefix, n_columns, flags) else {
        return;
    };
    if e.errno() == Errno::EBADR && c.transport == BusTransport::Local {
        // Old versions do not have GetUnitProcesses(), so look into the file system.
        let extra: Vec<libc::pid_t> = extra
            .iter()
            .filter(|p| **p > 0)
            .map(|p| *p as libc::pid_t)
            .collect();
        let (path, flags) = (control_group.unwrap_or(""), cgroup_show_flags(flags));
        let (out, prefix, n_columns) = (
            &mut sd_basic::stdio::stdout(),
            Some(prefix),
            Some(n_columns),
        );
        let _ = if extra.is_empty() {
            show_cgroup(out, path, prefix, n_columns, flags)
        } else {
            show_cgroup_and_extra(out, path, prefix, n_columns, &extra, flags)
        };
    } else {
        log_warning_errno_field!(e, "Failed to dump process list for '{name}', ignoring: {e}");
    }
}

/// `src/shared/pager.c`
fn show_man_page(desc: &str) -> Result {
    let args = match desc.strip_suffix(')').and_then(|d| d.rsplit_once('(')) {
        Some((page, section)) => vec!["man", section, page],
        None => vec!["man", desc],
    };
    let args: Vec<String> = args.into_iter().map(Into::into).collect();
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::LOG
        | ForkFlags::WAIT;
    if let ForkResult::Child(_) = pidref_safe_fork("(man)", flags)? {
        let e = execvp_safe("man", &args);
        log_error_errno!(e, "Failed to execute man");
        // SAFETY: ends the child without running what belongs to the parent.
        unsafe { libc::_exit(libc::EXIT_FAILURE) };
    }
    Ok(())
}

fn show_unit_help(i: &UnitStatusInfo) {
    if i.documentation.is_empty() {
        log_info!(
            "Documentation for {} not known.",
            i.id.as_deref().unwrap_or("")
        );
        return;
    }
    let mut previous_man_page = false;
    for (n, doc) in i.documentation.iter().enumerate() {
        let man = doc.strip_prefix("man:");
        if if man.is_some() {
            n > 0
        } else {
            previous_man_page
        } {
            println!();
            let _ = sd_basic::stdio::stdout().flush();
        }
        previous_man_page = man.is_some();

        if let Some(page) = man {
            let _ = show_man_page(page);
        } else {
            let file = doc.strip_prefix("file://");
            let t = file.map(|p| terminal_urlify_path(p, None).unwrap_or_else(|_| p.into()));
            println!("Additional documentation: {}", t.as_deref().unwrap_or(doc));
        }
    }
}

type Pairs<'a> = Vec<(&'a str, &'a str)>;

/// `{ path=... }` for a command.
fn format_exec(c: &Context, info: &ExecStatusInfo, is_ex_prop: bool) -> Result<String> {
    let flags = if is_ex_prop {
        let optv = exec_command_flags_to_strv(info.flags)
            .map_err(|e| log_error_errno!(e, "Failed to convert ExecCommandFlags to strv"))?;
        format!("flags={}", optv.join(" "))
    } else {
        format!("ignore_errors={}", yes_no(info.ignore))
    };
    let time = |t| format_timestamp_style(t, c.timestamp_style).unwrap_or_else(|| "n/a".into());
    let signal = if info.code == libc::CLD_EXITED {
        String::new()
    } else {
        format!("/{}", signal_to_string(info.status))
    };
    Ok(format!(
        "{{ path={} ; argv[]={} ; {flags} ; start_time=[{}] ; stop_time=[{}] ; pid={} ; code={} ; status={}{signal} }}",
        info.path,
        info.argv.join(" "),
        time(info.start_timestamp),
        time(info.exit_timestamp),
        info.pid,
        sigchld_code_to_string(info.code).unwrap_or("(null)"),
        info.status
    ))
}

fn in_addr_from_bytes(family: i32, address: &[u8]) -> Option<IpAddr> {
    match family {
        libc::AF_INET => <[u8; 4]>::try_from(address).ok().map(IpAddr::from),
        libc::AF_INET6 => <[u8; 16]>::try_from(address).ok().map(IpAddr::from),
        _ => None,
    }
}

/// The partition and mount options of an image, each preceded by a colon.
fn format_image_options(options: &[(&str, &str)]) -> String {
    options
        .iter()
        .map(|(partition, mount_options)| format!(":{partition}:{mount_options}"))
        .collect()
}

/// Prints one property in full. Returns false for those that there is nothing special about.
#[expect(
    clippy::too_many_lines,
    reason = "one arm for each kind of property, as print_property() in C"
)]
fn print_property(c: &Context, p: &Property, m: &Message) -> Result<bool> {
    fn read<'a, T: sd_bus::Decode<'a>>(m: &'a Message) -> Result<T> {
        m.read::<T>().map_err(bus_log_parse_error)
    }
    let each = |l: Vec<String>| l.iter().for_each(|s| p.print(s));
    // Nothing at all is not the same as the empty string if a value is expected.
    let joined = |l: Vec<String>| p.print_opt((!l.is_empty()).then(|| l.join(" ")).as_deref());

    let name = p.name;
    let first = p.contents.bytes().next().unwrap_or(0);
    match p.type_ {
        b'i' if name.ends_with("ActionExitStatus") => {
            let i = m.read::<i32>()?;
            if (0..=255).contains(&i) {
                p.print(&i.to_string());
            } else if p.show_empty() {
                p.print("[not set]");
            }
        }
        b'i' if name == "NUMAPolicy" => {
            let i = m.read::<i32>()?;
            p.print(strna(
                Mpol::ALL
                    .iter()
                    .find(|v| **v as i32 == i)
                    .map(|v| v.as_str()),
            ));
        }
        b't' if bus_property_is_timestamp(name) => {
            p.print_opt(format_timestamp_style(m.read()?, c.timestamp_style).as_deref());
        }

        b'r' if first == b'u' && name == "Job" => {
            let (u, _) = read::<(u32, ObjectPath)>(m)?;
            p.print_opt((u > 0).then(|| u.to_string()).as_deref());
        }
        b'r' if first == b's' && name == "Unit" => p.print(read::<(&str, ObjectPath)>(m)?.0),
        b'r' if first == b's' && name == "LoadError" => {
            let (a, b) = read::<(&str, &str)>(m)?;
            p.print_opt(
                (!a.is_empty() || !b.is_empty())
                    .then(|| format!("{a} \"{b}\""))
                    .as_deref(),
            );
        }
        b'r' if matches!(
            name,
            "SystemCallFilter"
                | "SystemCallLog"
                | "RestrictAddressFamilies"
                | "RestrictNetworkInterfaces"
                | "RestrictFileSystems"
        ) =>
        {
            let (allow_list, l) = read::<(bool, Vec<&str>)>(m)?;
            if p.show_empty() || allow_list || !l.is_empty() {
                println!(
                    "{}{}{}",
                    p.prefix(),
                    if allow_list { "" } else { "~" },
                    l.join(" ")
                );
            }
        }
        b'r' if matches!(
            name,
            "SELinuxContext" | "AppArmorProfile" | "SmackProcessLabel"
        ) =>
        {
            let (ignore, s) = read::<(bool, &str)>(m)?;
            let s = (!s.is_empty()).then(|| format!("{}{s}", if ignore { "-" } else { "" }));
            p.print_opt(s.as_deref());
        }
        b'r' if name.ends_with("ExitStatus") && p.contents == "aiai" => {
            let (status, signal) = read::<(Vec<i32>, Vec<i32>)>(m)?;
            if p.show_empty() || !status.is_empty() || !signal.is_empty() {
                let mut l: Vec<String> = status.iter().map(i32::to_string).collect();
                l.extend(signal.iter().map(|s| signal_to_string(*s)));
                println!("{}{}", p.prefix(), l.join(" "));
            }
        }
        b'r' if matches!(
            name,
            "StateDirectoryQuota" | "CacheDirectoryQuota" | "LogsDirectoryQuota"
        ) =>
        {
            let (quota_absolute, quota_scale, quota_enforce) = m.read::<(u64, u32, &str)>()?;
            if !parse_boolean(quota_enforce)? {
                p.print("[not set]");
            } else if quota_absolute != u64::MAX {
                p.print(&quota_absolute.to_string());
            } else {
                p.print(&format!("{}%", uint32_scale_to_percent(quota_scale)));
            }
        }

        b'a' if first == b'(' && name == "EnvironmentFiles" => each(
            read::<Vec<(&str, bool)>>(m)?
                .iter()
                .map(|(path, ignore)| format!("{path} (ignore_errors={})", yes_no(*ignore)))
                .collect(),
        ),
        b'a' if first == b'(' && matches!(name, "Paths" | "Listen") => {
            each(
                read::<Pairs>(m)?
                    .iter()
                    .map(|(type_, path)| format!("{path} ({type_})"))
                    .collect(),
            );
        }
        b'a' if first == b'('
            && matches!(name, "XAttrEntryPoint" | "XAttrListen" | "XAttrAccept") =>
        {
            each(
                read::<Pairs>(m)?
                    .iter()
                    .map(|(name, value)| format!("{name}={value}"))
                    .collect(),
            );
        }
        b'a' if first == b'(' && name == "TimersMonotonic" => each(
            read::<Vec<(&str, u64, u64)>>(m)?
                .iter()
                .map(|(base, v, next_elapse)| {
                    format!(
                        "{{ {base}={} ; next_elapse={} }}",
                        format_timespan(*v, 0),
                        format_timespan(*next_elapse, 0)
                    )
                })
                .collect(),
        ),
        b'a' if first == b'(' && name == "TimersCalendar" => each(
            read::<Vec<(&str, &str, u64)>>(m)?
                .iter()
                .map(|(base, spec, next_elapse)| {
                    let next = format_timestamp_style(*next_elapse, c.timestamp_style);
                    // What printf() makes of NULL.
                    let next = next.as_deref().unwrap_or("(null)");
                    format!("{{ {base}={spec} ; next_elapse={next} }}")
                })
                .collect(),
        ),
        b'a' if first == b'(' && name.starts_with("Exec") => {
            for info in exec_status_info_deserialize(name, m)? {
                p.print(&format_exec(c, &info, name.ends_with("Ex"))?);
            }
        }
        b'a' if first == b'(' && name == "DeviceAllow" => {
            each(
                read::<Pairs>(m)?
                    .iter()
                    .map(|(path, rwm)| format!("{path} {rwm}"))
                    .collect(),
            );
        }
        b'a' if first == b'('
            && (name == "IODeviceWeight" || CGroupIOLimitType::from_string(name).is_some()) =>
        {
            each(
                read::<Vec<(&str, u64)>>(m)?
                    .iter()
                    .map(|(path, value)| format!("{path} {value}"))
                    .collect(),
            );
        }
        b'a' if first == b'(' && name == "IODeviceLatencyTargetUSec" => each(
            read::<Vec<(&str, u64)>>(m)?
                .iter()
                .map(|(path, target)| format!("{path} {}", format_timespan(*target, 1)))
                .collect(),
        ),
        b'a' if first == b'y' && matches!(name, "StandardInputData" | "RootHashSignature") => {
            p.print(&base64mem(read::<&[u8]>(m)?));
        }
        b'a' if matches!(name, "IPAddressAllow" | "IPAddressDeny") => {
            let l = read::<Vec<(i32, &[u8], u32)>>(m)?;
            joined(
                l.iter()
                    .filter_map(|(family, address, prefixlen)| {
                        let a = in_addr_from_bytes(*family, address)?;
                        (*prefixlen as usize <= address.len() * 8)
                            .then(|| in_addr_prefix_to_string(a, *prefixlen))
                    })
                    .collect(),
            );
        }
        b'a' if matches!(name, "BindPaths" | "BindReadOnlyPaths") => {
            let l = read::<Vec<(&str, &str, bool, u64)>>(m)?;
            joined(
                l.iter()
                    .filter(|(source, ..)| !source.is_empty())
                    .map(|(source, dest, ignore_enoent, rbind)| {
                        format!(
                            "{}{source}{}{dest}{}",
                            if *ignore_enoent { "-" } else { "" },
                            if dest.is_empty() { "" } else { ":" },
                            if *rbind == libc::MS_REC { ":rbind" } else { "" }
                        )
                    })
                    .collect(),
            );
        }
        b'a' if name == "TemporaryFileSystem" => joined(
            read::<Pairs>(m)?
                .iter()
                .filter(|(target, _)| !target.is_empty())
                .map(|(target, option)| {
                    format!(
                        "{target}{}{option}",
                        if option.is_empty() { "" } else { ":" }
                    )
                })
                .collect(),
        ),
        b'a' if name == "LogExtraFields" => joined(
            read::<Vec<&[u8]>>(m)?
                .iter()
                .filter(|field| !field.contains(&0))
                .filter_map(|field| std::str::from_utf8(field).ok())
                .filter(|field| {
                    field
                        .split_once('=')
                        .is_some_and(|(name, _)| journal_field_valid(name, false))
                })
                .map(Into::into)
                .collect(),
        ),
        b'a' if first == b'y'
            && matches!(
                name,
                "CPUAffinity"
                    | "NUMAMask"
                    | "AllowedCPUs"
                    | "AllowedMemoryNodes"
                    | "EffectiveCPUs"
                    | "EffectiveMemoryNodes"
            ) =>
        {
            let set = cpu_set_from_dbus(read::<&[u8]>(m)?)
                .map_err(|e| log_error_errno!(e, "Failed to deserialize {name}"))?;
            p.print(&cpu_set_to_range_string(&set));
        }
        b'a' if name == "LogFilterPatterns" => each(
            read::<Vec<(bool, &str)>>(m)?
                .iter()
                .map(|(is_allowlist, pattern)| {
                    format!("{}{pattern}", if *is_allowlist { "" } else { "~" })
                })
                .collect(),
        ),
        b'a' if matches!(name, "RootImageOptions" | "BPFProgram") => {
            each(
                read::<Pairs>(m)?
                    .iter()
                    .map(|(a, b)| format!("{a}:{b}"))
                    .collect(),
            );
        }
        b'a' if name == "MountImages" => joined(
            read::<Vec<(&str, &str, bool, Pairs)>>(m)?
                .iter()
                .map(|(source, destination, ignore_enoent, options)| {
                    let ignore = if *ignore_enoent { "-" } else { "" };
                    format!(
                        "{ignore}{source}:{destination}{}",
                        format_image_options(options)
                    )
                })
                .collect(),
        ),
        b'a' if name == "ExtensionImages" => joined(
            read::<Vec<(&str, bool, Pairs)>>(m)?
                .iter()
                .map(|(source, ignore_enoent, options)| {
                    let ignore = if *ignore_enoent { "-" } else { "" };
                    format!("{ignore}{source}{}", format_image_options(options))
                })
                .collect(),
        ),
        b'a' if matches!(name, "SocketBindAllow" | "SocketBindDeny") => each(
            read::<Vec<(i32, i32, u16, u16)>>(m)?
                .iter()
                .map(|(af, ip_protocol, nr_ports, port_min)| {
                    let family = af_to_ipv4_ipv6(*af).unwrap_or("");
                    let colon = if family.is_empty() { "" } else { ":" };
                    let protocol = if *ip_protocol == 0 {
                        ""
                    } else {
                        ip_protocol_to_tcp_udp(*ip_protocol).unwrap_or("(null)")
                    };
                    let ports = match nr_ports {
                        0 => "any".into(),
                        1 => port_min.to_string(),
                        n => format!("{port_min}-{}", port_min.wrapping_add(n - 1)),
                    };
                    format!("{family}{colon}{protocol}{ports}")
                })
                .collect(),
        ),
        b'a' if matches!(
            name,
            "StateDirectorySymlink"
                | "RuntimeDirectorySymlink"
                | "CacheDirectorySymlink"
                | "LogsDirectorySymlink"
        ) =>
        {
            each(
                read::<Vec<(&str, &str, u64)>>(m)?
                    .iter()
                    .map(|(a, b, _)| format!("{a}:{b}"))
                    .collect(),
            );
        }
        b'a' if first == b'(' && name == "OpenFile" => {
            for (path, fdname, offlags) in read::<Vec<(String, String, u64)>>(m)? {
                let flags = OpenFileFlags::from_bits_retain(offlags as u32);
                let ofs = open_file_to_string(&OpenFile {
                    path,
                    fdname,
                    flags,
                })
                .map_err(|e| log_error_errno!(e, "Failed to convert OpenFile= value to string"))?;
                p.print(&ofs);
            }
        }
        b'a' if name == "ExtraFileDescriptorNames" => p.print(&read::<Vec<&str>>(m)?.join(" ")),

        _ => return Ok(false),
    }
    Ok(true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SystemctlShowMode {
    Properties,
    Status,
    Help,
}

/// What is shared by everything that is shown.
struct Show {
    mode: SystemctlShowMode,
    /// Whether something was shown already.
    new_line: bool,
    ellipsized: bool,
}

/// `path` is that of a unit, a job or the manager.
fn show_one(
    c: &Context,
    bus: &Bus,
    path: &str,
    unit: Option<&str>,
    show: &mut Show,
) -> Result<i32> {
    log_debug!("Showing one {path}");

    let map = if show.mode == SystemctlShowMode::Status {
        STATUS_MAP
    } else {
        PROPERTY_MAP
    };
    let mut info = UnitStatusInfo::default();
    let reply = bus_map_all_properties(bus, SYSTEMD1, path, map, &mut info)
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get properties: {e}"))?;

    if let Some(unit) = unit
        && info.load_state.as_deref() == Some("not-found")
        && info.active_state.as_deref() == Some("inactive")
    {
        log_full!(
            if show.mode == SystemctlShowMode::Properties {
                LOG_DEBUG
            } else {
                LOG_ERR
            },
            "Unit {unit} could not be found."
        );
        match show.mode {
            SystemctlShowMode::Status => return Ok(EXIT_PROGRAM_OR_SERVICES_STATUS_UNKNOWN),
            SystemctlShowMode::Help => return Err(Errno::ENOENT),
            SystemctlShowMode::Properties => {}
        }
    }

    if show.new_line {
        println!();
    }
    show.new_line = true;

    match show.mode {
        SystemctlShowMode::Status => {
            print_status_info(c, bus, &mut info, &mut show.ellipsized);
            return Ok(match info.active_state.as_deref() {
                None | Some("active" | "reloading" | "refreshing") => {
                    EXIT_PROGRAM_RUNNING_OR_SERVICE_OK
                }
                Some(_) => EXIT_PROGRAM_NOT_RUNNING,
            });
        }
        SystemctlShowMode::Help => {
            show_unit_help(&info);
            return Ok(0);
        }
        SystemctlShowMode::Properties => {}
    }

    reply
        .rewind(true)
        .map_err(|e| log_error_errno!(e, "Failed to rewind"))?;

    // This is expensive, and only for the messages below.
    let mut found_properties = (log_enabled(LOG_DEBUG)
        && c.properties.as_ref().is_some_and(|p| !p.is_empty()))
    .then(HashSet::new);
    bus_message_print_all_properties(
        &reply,
        Some(&mut |p, m| print_property(c, p, m)),
        c.properties.as_deref(),
        c.print_flags,
        found_properties.as_mut(),
    )
    .map_err(bus_log_parse_error)?;
    if let Some(found) = found_properties {
        for pp in c
            .properties
            .iter()
            .flatten()
            .filter(|pp| !found.contains(*pp))
        {
            log_debug!("Property {pp} does not exist.");
        }
    }
    Ok(0)
}

fn show_all(c: &Context, bus: &Bus, show: &mut Show) -> Result<i32> {
    let mut unit_infos = get_unit_list(c, bus, None, &[])?;
    c.pager_open();
    unit_infos.sort_by(unit_info_compare);

    let mut ret = 0;
    for u in &unit_infos {
        let r = show_one(c, bus, &unit_dbus_path_from_name(&u.id), Some(&u.id), show)?;
        if ret == 0 {
            ret = r;
        }
    }
    Ok(ret)
}

fn show_system_status(c: &Context, bus: &Bus) -> Result {
    let hn = gethostname_malloc();
    let hn = c.host.as_deref().unwrap_or(&hn);

    let mut mi = MachineInfo::default();
    bus_map_all_properties(
        bus,
        SYSTEMD1,
        "/org/freedesktop/systemd1",
        MACHINE_INFO_PROPERTY_MAP,
        &mut mi,
    )
    .map_err(|e| log_error_errno_field!(e.errno(), "Failed to read server status: {e}"))?;

    let on = match mi.state.as_deref() {
        Some("degraded") => ansi_highlight_red(),
        Some("running") => ansi_highlight_green(),
        _ => ansi_highlight_yellow(),
    };
    let off = ansi_normal();
    println!("{on}{}{off} {hn}", glyph(Glyph::BlackCircle));
    println!("    State: {on}{}{off}", strna(mi.state.as_deref()));
    println!("    Units: {} loaded (incl. loaded aliases)", mi.n_names);
    println!("     Jobs: {} queued", mi.n_jobs);
    println!("   Failed: {} units", mi.n_failed_units);
    println!(
        "    Since: {}; {}",
        c.timestamp(mi.timestamp),
        relative(mi.timestamp)
    );
    println!("  systemd: {}", mi.version.as_deref().unwrap_or("(null)"));
    if let Some(tainted) = &mi.tainted {
        println!("  Tainted: {}{tainted}{off}", ansi_highlight_yellow());
    }
    println!("   CGroup: {}", empty_to_root(mi.control_group.as_deref()));
    print_cgroup(
        c,
        bus,
        SPECIAL_ROOT_SLICE,
        hn,
        mi.control_group.as_deref(),
        "           ",
        &[],
    );
    Ok(())
}

pub fn verb_show(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let mode = match args[0].as_str() {
        "show" => SystemctlShowMode::Properties,
        "status" => SystemctlShowMode::Status,
        _ => SystemctlShowMode::Help,
    };
    if mode == SystemctlShowMode::Help && args.len() <= 1 {
        log_error!(
            "'help' command expects one or more unit names.\n\
             (Alternatively, help for systemctl itself may be shown with --help)"
        );
        return Err(Errno::EINVAL);
    }

    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.pager_open();

    let mut show = Show {
        mode,
        new_line: false,
        ellipsized: false,
    };
    let mut ret = Ok(0);
    // An exit status is only kept if there was nothing before, errors included.
    let keep = |ret: &mut Result<i32>, r: i32| {
        if *ret == Ok(0) {
            *ret = Ok(r);
        }
    };

    if args.len() <= 1 {
        // Without a unit it is about the manager, unless there are filters for units. --all is for both.
        let filtered = !c.states.is_empty() || !c.types.is_empty();
        if !filtered {
            if mode == SystemctlShowMode::Properties {
                return show_one(c, &bus, "/org/freedesktop/systemd1", None, &mut show);
            }
            show_system_status(c, &bus)?;
            show.new_line = true;
        }
        if c.all || filtered {
            ret = show_all(c, &bus, &mut show);
        }
    } else {
        let mut patterns = vec![];
        for name in &args[1..] {
            let Ok(id) = safe_atou(name) else {
                patterns.push(name.clone());
                continue;
            };
            let (path, unit) = if mode == SystemctlShowMode::Properties {
                (format!("/org/freedesktop/systemd1/job/{id}"), None)
            } else {
                match lookup_unit_by_pidref(c, &bus, id as libc::pid_t) {
                    Ok(u) => (u.path, Some(u.unit)),
                    Err(e) => {
                        // An error is worse than any exit status we have.
                        if ret.is_ok() {
                            ret = Err(e);
                        }
                        continue;
                    }
                }
            };
            let r = show_one(c, &bus, &path, unit.as_deref(), &mut show)?;
            keep(&mut ret, r);
        }

        if !patterns.is_empty() {
            let (mut names, _) = expand_unit_names(c, &bus, &patterns, None)
                .map_err(|e| log_error_errno!(e, "Failed to expand names"))?;
            maybe_extend_with_unit_dependencies(c, &bus, &mut names);
            for name in &names {
                let r = show_one(
                    c,
                    &bus,
                    &unit_dbus_path_from_name(name),
                    Some(name),
                    &mut show,
                )?;
                keep(&mut ret, r);
            }
        }
    }

    if show.ellipsized && !c.quiet {
        println!("Hint: Some lines were ellipsized, use -l to show in full.");
    }
    ret
}
