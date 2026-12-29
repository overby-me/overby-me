//! [Service], [Mount], [Swap], [Scope], and the parsers that system.conf shares.

use sd_basic::conf_parser::{
    ParseContext, config_parse_enum, config_parse_sec, config_parse_string, config_parse_unsigned,
};
use sd_basic::exit_status::{ExitStatusSet, exit_status_from_string};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fstab_util::fstab_node_to_udev_node;
use sd_basic::log::{LOG_NOTICE, LOG_WARNING};
use sd_basic::luo_util::luo_session_name_is_valid;
use sd_basic::open_file::{OpenFile, open_file_parse};
use sd_basic::parse_helpers::{PathSimplifyWarnFlags, path_simplify_and_warn};
use sd_basic::parse_util::{parse_boolean, safe_atoi, safe_atou8};
use sd_basic::path_util::{is_path, path_join, path_make_absolute};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::signal_util::signal_from_string;
use sd_basic::time::{USEC_INFINITY, Usec, parse_sec, parse_sec_fix_0};
use sd_basic::unit_def::{ExecDirectoryType, JobMode, NotifyAccess, UnitDependency};
use sd_basic::{Errno, Result, conf_log, conf_log_errno, conf_log_errno_field, log_notice};
use sd_bus::bus_internal::service_name_is_valid;

use super::generic::patch_var_run;
use super::util::{Field, expanded, expanded_unquoted, next_word};
use crate::emergency_action::{EmergencyAction, parse_emergency_action};
use crate::execute::ExecOutput;
use crate::kill::KillMode;
use crate::manager::{Manager, ShowStatus, StatusUnitFormat};
use crate::service::{
    SERVICE_REFRESH_ON_RELOAD_DEFAULT, ServiceExitType, ServiceRefreshOnReload, ServiceRestart,
    ServiceRestartMode, ServiceTimeoutFailureMode, ServiceType,
    service_refresh_on_reload_from_string_many,
};
use crate::unit::{
    CollectMode, OomPolicy, UnitDependencyMask, UnitIdx, unit_add_dependency_by_name,
    unit_add_two_dependencies_by_name,
};
use crate::unit_printf::{
    unit_full_printf, unit_full_printf_full, unit_name_printf, unit_path_printf,
};

const SD_BUS_MAXIMUM_NAME_LENGTH: usize = 255;

macro_rules! enum_parsers {
    ($($name:ident $type:ty, $from_string:expr;)*) => {
        $(pub fn $name(c: &ParseContext<'_>, data: &mut $type) -> Result<bool> {
            config_parse_enum(c, data, $from_string)
        })*
    };
}

enum_parsers! {
    config_parse_collect_mode CollectMode, CollectMode::from_string;
    config_parse_job_mode JobMode, JobMode::from_string;
    config_parse_notify_access NotifyAccess, NotifyAccess::from_string;
    config_parse_service_type Option<ServiceType>, |s| ServiceType::from_string(s).map(Some);
    config_parse_service_exit_type ServiceExitType, ServiceExitType::from_string;
    config_parse_service_restart ServiceRestart, ServiceRestart::from_string;
    config_parse_service_restart_mode ServiceRestartMode, ServiceRestartMode::from_string;
    config_parse_service_timeout_failure_mode ServiceTimeoutFailureMode, ServiceTimeoutFailureMode::from_string;
    config_parse_status_unit_format StatusUnitFormat, StatusUnitFormat::from_string;
}

/// The setting of a unit, which is unset until then. See [`config_parse_default_oom_policy`].
pub fn config_parse_oom_policy(c: &ParseContext<'_>, data: &mut Option<OomPolicy>) -> Result<bool> {
    config_parse_enum(c, data, |s| OomPolicy::from_string(s).map(Some))
}

/// For DefaultOOMPolicy=.
pub fn config_parse_default_oom_policy(c: &ParseContext<'_>, data: &mut OomPolicy) -> Result<bool> {
    config_parse_enum(c, data, OomPolicy::from_string)
}

pub fn config_parse_kill_mode(c: &ParseContext<'_>, data: &mut KillMode) -> Result<bool> {
    if c.rvalue.is_empty() {
        *data = KillMode::ControlGroup;
        return Ok(false);
    }
    let Some(mode) = KillMode::from_string(c.rvalue) else {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            Errno::EINVAL,
            "Failed to parse kill mode specification, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    };
    if mode == KillMode::None {
        conf_log!(
            c,
            LOG_WARNING,
            "Unit uses KillMode=none. This is unsafe, as it disables systemd's process lifecycle management for the service. Please update the service to use a safer KillMode=, such as 'mixed' or 'control-group'. Support for KillMode=none is deprecated and will eventually be removed."
        );
    }
    *data = mode;
    Ok(false)
}

pub fn config_parse_log_level_max(c: &ParseContext<'_>, data: &mut Option<i32>) -> Result<bool> {
    let mut level = data.unwrap_or(-1);
    let set = sd_basic::conf_parser::config_parse_log_level(c, &mut level)?;
    *data = Some(level).filter(|level| *level >= 0);
    Ok(set)
}

pub fn config_parse_service_sockets(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let mut p = Some(c.rvalue);
    while let Some(word) = next_word(
        c,
        &mut p,
        ExtractFlags::empty(),
        "Trailing garbage in sockets",
    ) {
        let Some(k) = expanded(c, unit_name_printf(m, u, &word), &word) else {
            continue;
        };
        if !k.ends_with(".socket") {
            conf_log!(c, LOG_WARNING, "Unit must be of type socket, ignoring: {k}");
            continue;
        }
        let (wants, after) = (UnitDependency::Wants, UnitDependency::After);
        let mask = UnitDependencyMask::FILE;
        if let Err(e) = unit_add_two_dependencies_by_name(m, u, wants, after, &k, true, mask) {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to add dependency on {k}, ignoring"
            );
        }
        if let Err(e) =
            unit_add_dependency_by_name(m, u, UnitDependency::TriggeredBy, &k, true, mask)
        {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to add dependency on {k}, ignoring"
            );
        }
    }
    Ok(false)
}

pub fn config_parse_bus_name(c: &ParseContext<'_>, m: &mut Manager, u: UnitIdx) -> Result<bool> {
    let r = unit_full_printf_full(m, u, c.rvalue, SD_BUS_MAXIMUM_NAME_LENGTH);
    let Some(k) = expanded_unquoted(c, r, c.rvalue) else {
        return Ok(false);
    };
    if !service_name_is_valid(&k) {
        conf_log!(c, LOG_WARNING, "Invalid bus name, ignoring: {k}");
        return Ok(false);
    }
    config_parse_string(
        &ParseContext { rvalue: &k, ..*c },
        &mut m[u].service_mut().bus_name,
    )
}

/// TimeoutStartSec=, and TimeoutSec= which is that and TimeoutStopSec= in one. 0 disables them.
pub fn config_parse_service_timeout(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let usec = match parse_sec_fix_0(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {}= parameter, ignoring: {}",
                c.lvalue,
                c.rvalue
            );
            return Ok(false);
        }
    };
    let s = m[u].service_mut();
    s.start_timeout_defined = true;
    s.timeout_start_usec = usec;
    if c.lvalue == "TimeoutSec" {
        s.timeout_stop_usec = usec;
    }
    Ok(false)
}

/// Returns whether there is a timeout now, or an error for a value that is ignored.
pub fn config_parse_timeout_abort(c: &ParseContext<'_>, data: &mut Usec) -> Result<bool> {
    if c.rvalue.is_empty() {
        *data = 0;
        return Ok(false);
    }
    *data = parse_sec(c.rvalue).inspect_err(|e| {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            e,
            "Failed to parse {}= setting, ignoring: {}",
            c.lvalue,
            c.rvalue
        );
    })?;
    Ok(true)
}

pub fn config_parse_service_timeout_abort(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let s = m[u].service_mut();
    if let Ok(set) = config_parse_timeout_abort(c, &mut s.timeout_abort_usec) {
        s.timeout_abort_set = set;
    }
    Ok(false)
}

pub fn config_parse_service_refresh_on_reload(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let s = m[u].service_mut();
    if c.rvalue.is_empty() {
        s.refresh_on_reload_set = false;
        return Ok(false);
    }
    if let Ok(b) = parse_boolean(c.rvalue) {
        s.refresh_on_reload_flags = if b {
            ServiceRefreshOnReload::all()
        } else {
            ServiceRefreshOnReload::empty()
        };
        s.refresh_on_reload_set = true;
        return Ok(false);
    }

    let (invert, rvalue) = c
        .rvalue
        .strip_prefix('~')
        .map_or((false, c.rvalue), |s| (true, s));
    let f = match service_refresh_on_reload_from_string_many(rvalue) {
        Ok(f) => f,
        Err(e) => return ParseContext { rvalue, ..*c }.parse_error(e),
    };
    // Something negative on its own is relative to the default.
    let old = match (s.refresh_on_reload_set, invert) {
        (true, _) => s.refresh_on_reload_flags,
        (false, true) => SERVICE_REFRESH_ON_RELOAD_DEFAULT,
        (false, false) => ServiceRefreshOnReload::empty(),
    };
    s.refresh_on_reload_flags = if invert { old - f } else { old | f };
    s.refresh_on_reload_set = true;
    Ok(false)
}

/// Exit statuses and signals.
pub fn config_parse_set_status(c: &ParseContext<'_>, data: &mut ExitStatusSet) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    loop {
        let word = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => word,
            Ok(None) => return Ok(false),
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse {}={}, ignoring",
                    c.lvalue,
                    c.rvalue
                );
                return Ok(false);
            }
        };
        // Numbers are statuses, although they could be signals as well.
        let r = if let Ok(status) = exit_status_from_string(&word) {
            data.status.set(status.into())
        } else {
            match signal_from_string(&word) {
                Ok(signal) => data.signal.set(signal as u32),
                Err(e) => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        e,
                        "Failed to parse value, ignoring: {word}"
                    );
                    continue;
                }
            }
        };
        if let Err(e) = r {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to set signal or status {word}, ignoring"
            );
        }
    }
}

pub fn config_parse_pid_file(c: &ParseContext<'_>, m: &mut Manager, u: UnitIdx) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].service_mut().pid_file = None;
        return Ok(false);
    }
    let Some(k) = expanded(c, unit_path_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    let n = match &m.prefix[ExecDirectoryType::Runtime as usize] {
        Some(runtime) => path_make_absolute(&k, runtime),
        None => k,
    };
    let flags = PathSimplifyWarnFlags::CHECK_ABSOLUTE | PathSimplifyWarnFlags::CHECK_NON_API_VFS;
    // Unlike elsewhere a bad path is fatal here, whatever the message says.
    let n = path_simplify_and_warn(&n, flags, c, c.lvalue)?;
    m[u].service_mut().pid_file = Some(patch_var_run(c, n));
    Ok(false)
}

pub fn config_parse_exit_status(c: &ParseContext<'_>, data: &mut Option<u8>) -> Result<bool> {
    if c.rvalue.is_empty() {
        *data = None;
        return Ok(false);
    }
    match safe_atou8(c.rvalue) {
        Ok(status) => *data = Some(status),
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse exit status '{}', ignoring",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_open_file(c: &ParseContext<'_>, data: &mut Vec<OpenFile>) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(false);
    }
    match open_file_parse(c.rvalue) {
        Ok(of) => data.push(of),
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse OpenFile= setting, ignoring: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}

/// Keeps the list sorted.
pub fn config_parse_luo_sessions(c: &ParseContext<'_>, data: &mut Vec<String>) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    loop {
        let word = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => word,
            Ok(None) => break,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse LUOSession= value, ignoring: {}",
                    c.rvalue
                );
                return Ok(false);
            }
        };
        if !luo_session_name_is_valid(&word) {
            conf_log!(
                c,
                LOG_WARNING,
                "LUO session name contains invalid characters, ignoring: {word}"
            );
        } else if data.contains(&word) {
            conf_log!(
                c,
                LOG_WARNING,
                "Duplicate LUO session name, ignoring: {word}"
            );
        } else {
            data.push(word);
        }
    }
    data.sort();
    Ok(false)
}

pub fn config_parse_job_mode_isolate(c: &ParseContext<'_>, data: &mut JobMode) -> Result<bool> {
    let b = match parse_boolean(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse boolean, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    log_notice!(
        "{} is deprecated. Please use OnFailureJobMode= instead",
        c.lvalue
    );
    *data = if b {
        JobMode::Isolate
    } else {
        JobMode::Replace
    };
    Ok(false)
}

pub fn config_parse_job_timeout_sec(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let usec = match parse_sec_fix_0(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse JobTimeoutSec= parameter, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    // For old unit files, from before there were two of them.
    if !m[u].job_running_timeout_set {
        m[u].job_running_timeout = usec;
    }
    m[u].job_timeout = usec;
    Ok(false)
}

pub fn config_parse_job_running_timeout_sec(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let usec = match parse_sec_fix_0(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse JobRunningTimeoutSec= parameter, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    m[u].job_running_timeout = usec;
    m[u].job_running_timeout_set = true;
    Ok(false)
}

pub fn config_parse_emergency_action(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<EmergencyAction>,
) -> Result<bool> {
    let scope = m.runtime_scope;
    config_parse_manager_emergency_action(c, field(&mut m[u]), scope)
}

/// Without a unit, for system.conf and user.conf.
pub fn config_parse_manager_emergency_action(
    c: &ParseContext<'_>,
    data: &mut EmergencyAction,
    scope: RuntimeScope,
) -> Result<bool> {
    match parse_emergency_action(c.rvalue, scope) {
        Ok(action) => *data = action,
        Err(Errno::EOPNOTSUPP) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::EOPNOTSUPP,
                "{}= specified as {scope} mode action, ignoring: {}",
                c.lvalue,
                c.rvalue
            );
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {}=, ignoring: {}",
                c.lvalue,
                c.rvalue
            );
        }
    }
    Ok(false)
}

/// What to mount, or to swap on.
pub fn config_parse_mount_node(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Option<String>>,
) -> Result<bool> {
    let Some(resolved) = expanded(c, unit_full_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    let path = fstab_node_to_udev_node(&resolved);
    // It need not be a path, but nothing sensible is that long.
    if path.len() >= libc::PATH_MAX as usize {
        conf_log!(
            c,
            LOG_WARNING,
            "Resolved mount path '{path}' too long, ignoring."
        );
        return Ok(false);
    }
    config_parse_string(
        &ParseContext {
            rvalue: &path,
            ..*c
        },
        field(&mut m[u]),
    )
}

pub fn config_parse_swap_priority(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let parameters = &mut m[u].swap_mut().parameters_fragment;
    if c.rvalue.is_empty() {
        parameters.priority = -1;
        parameters.priority_set = false;
        return Ok(false);
    }
    match safe_atoi(c.rvalue) {
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Invalid swap priority '{}', ignoring.",
                c.rvalue
            );
        }
        Ok(..-1) => conf_log!(
            c,
            LOG_WARNING,
            "Sorry, swap priorities smaller than -1 may only be assigned by the kernel itself, ignoring: {}",
            c.rvalue
        ),
        Ok(32768..) => conf_log!(
            c,
            LOG_WARNING,
            "Swap priority out of range, ignoring: {}",
            c.rvalue
        ),
        Ok(priority) => {
            parameters.priority = priority;
            parameters.priority_set = true;
        }
    }
    Ok(false)
}

/// The empty string is unset, `u32::MAX`.
pub fn config_parse_tty_size(c: &ParseContext<'_>, data: &mut u32) -> Result<bool> {
    if c.rvalue.is_empty() {
        *data = u32::MAX;
        return Ok(false);
    }
    config_parse_unsigned(c, data)
}

// The rest is for system.conf and the kernel command line.

/// A terminal number, or a boolean: 0 for the one with the kernel messages, -1 for none.
pub fn parse_crash_chvt(value: &str) -> Result<i32> {
    safe_atoi(value).or_else(|_| parse_boolean(value).map(|b| if b { 0 } else { -1 }))
}

/// The terminal to ask on. A boolean stands for the console, or none.
pub fn parse_confirm_spawn(value: Option<&str>) -> Option<String> {
    match value.map_or(Ok(true), parse_boolean) {
        Ok(false) => None,
        Ok(true) => Some("/dev/console".into()),
        Err(_) => value.map(|value| {
            if is_path(value) {
                value.into()
            } else {
                path_join(&["/dev/", value])
            }
        }),
    }
}

pub fn parse_show_status(s: &str) -> Result<ShowStatus> {
    ShowStatus::from_string_with_boolean(s, ShowStatus::Yes)
        .filter(|status| *status != ShowStatus::Temporary)
        .ok_or(Errno::EINVAL)
}

pub fn config_parse_show_status(c: &ParseContext<'_>, data: &mut ShowStatus) -> Result<bool> {
    match parse_show_status(c.rvalue) {
        Ok(status) => *data = status,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse show status setting, ignoring: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_output_restricted(c: &ParseContext<'_>, data: &mut ExecOutput) -> Result<bool> {
    use ExecOutput as O;
    let (output, obsolete) = match c.rvalue {
        "syslog" => (O::Journal, true),
        "syslog+console" => (O::JournalAndConsole, true),
        rvalue => {
            let Some(output) = O::from_string(rvalue) else {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    Errno::EINVAL,
                    "Failed to parse output type, ignoring: {rvalue}"
                );
                return Ok(false);
            };
            (output, false)
        }
    };
    if matches!(
        output,
        O::Socket | O::NamedFd | O::File | O::FileAppend | O::FileTruncate
    ) {
        conf_log!(
            c,
            LOG_WARNING,
            "Standard output types socket, fd:, file:, append:, truncate: are not supported as defaults, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    if obsolete {
        conf_log!(
            c,
            LOG_NOTICE,
            "Standard output type {} is obsolete, automatically updating to {output}. Please update your configuration.",
            c.rvalue
        );
    }
    *data = output;
    Ok(false)
}

pub fn config_parse_crash_chvt(c: &ParseContext<'_>, data: &mut i32) -> Result<bool> {
    match parse_crash_chvt(c.rvalue) {
        Ok(vt) => *data = vt,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse CrashChangeVT= setting, ignoring: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}

/// `USEC_INFINITY` is the default of the driver.
pub fn config_parse_watchdog_sec(c: &ParseContext<'_>, data: &mut Usec) -> Result<bool> {
    match c.rvalue {
        "default" => *data = USEC_INFINITY,
        "off" => *data = 0,
        _ => return config_parse_sec(c, data),
    }
    Ok(false)
}
