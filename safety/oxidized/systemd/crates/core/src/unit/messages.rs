//! What is told about a unit, in the journal and on the console.

use std::fmt::Display;

use sd_basic::ansi_color::{ANSI_HIGHLIGHT, ANSI_NORMAL};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::exit_status::{ExitStatusClass, exit_status_to_string};
use sd_basic::format_util::format_bytes;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE, LOG_WARNING, log_get_show_color};
use sd_basic::path_util::path_equal;
use sd_basic::process_util::sigchld_code_to_string;
use sd_basic::sd_messages::{
    SD_MESSAGE_NON_CANONICAL_MOUNT, SD_MESSAGE_OVERMOUNTING, SD_MESSAGE_UNIT_FAILURE_RESULT,
    SD_MESSAGE_UNIT_PROCESS_EXIT, SD_MESSAGE_UNIT_RESOURCES, SD_MESSAGE_UNIT_SKIPPED,
    SD_MESSAGE_UNIT_SUCCESS,
};
use sd_basic::signal_util::signal_to_string;
use sd_basic::stat_util::dir_is_empty;
use sd_basic::string_util::{strextend_with_separator, strna};
use sd_basic::time::{
    NSEC_PER_MINUTE, NSEC_PER_SEC, NSEC_PER_USEC, USEC_PER_MSEC, format_timespan, usec_sub_unsigned,
};

use super::*;
use crate::cgroup::{
    CGroupIoAccountingMetric, CGroupIpAccountingMetric, CGroupMemoryAccountingMetric,
    unit_get_cpu_usage, unit_get_io_accounting, unit_get_ip_accounting, unit_get_memory_accounting,
};
use crate::log_unit::{log_unit_internal, unit_log_level_test};
use crate::manager::{StatusUnitFormat, manager_status_printf};

const MIB: u64 = 1024 * 1024;

/// From these on resources are mentioned at info and at notice level.
const CPU_THRESHOLDS: (u64, u64) = (NSEC_PER_SEC, 10 * NSEC_PER_MINUTE);
const MEMORY_THRESHOLDS: (u64, u64) = (64 * MIB, 512 * MIB);
const IO_THRESHOLDS: (u64, u64) = (MIB, 10 * MIB);
const IP_THRESHOLDS: (u64, u64) = (0, 128 * MIB);

/// `format` has a `{}` for `ident`.
pub fn unit_status_printf(
    m: &mut Manager,
    u: UnitIdx,
    status_type: StatusType,
    status: Option<&str>,
    format: &str,
    ident: &str,
) {
    let ident = if !log_get_show_color() {
        ident.to_owned()
    } else if m.status_unit_format == StatusUnitFormat::Combined && ident.contains(' ') {
        let description = m[u].description.as_deref().unwrap_or("");
        format!("{ANSI_HIGHLIGHT}{}{ANSI_NORMAL} - {description}", m[u].id)
    } else {
        format!("{ANSI_HIGHLIGHT}{ident}{ANSI_NORMAL}")
    };
    manager_status_printf(m, status_type, status, &format.replacen("{}", &ident, 1));
}

struct ResourceLog {
    fields: Vec<(&'static str, u64)>,
    message: String,
    level: i32,
}

impl ResourceLog {
    fn raise_level(&mut self, value: u64, (mentionworthy, noticeworthy): (u64, u64)) {
        if value > noticeworthy {
            self.level = self.level.min(LOG_NOTICE);
        } else if value > mentionworthy {
            self.level = self.level.min(LOG_INFO);
        }
    }

    /// A counter without a `suffix` only becomes a field, like one that is 0.
    fn add_counter(
        &mut self,
        value: Result<u64>,
        field: &'static str,
        suffix: Option<&str>,
        thresholds: (u64, u64),
    ) {
        let Some(value) = value.ok().filter(|v| *v != u64::MAX) else {
            return;
        };
        self.fields.push((field, value));
        if let Some(suffix) = suffix.filter(|_| value > 0) {
            let bytes = format_bytes(value);
            strextend_with_separator(&mut self.message, ", ", &format!("{bytes} {suffix}"));
            self.raise_level(value, thresholds);
        }
    }
}

/// Logs what a unit that stopped has consumed, as far as that was accounted.
pub(super) fn unit_log_resources(m: &mut Manager, u: UnitIdx) {
    let mut log = ResourceLog {
        fields: Vec::new(),
        message: String::new(),
        level: LOG_DEBUG,
    };

    if let Some(cpu_nsec) = unit_get_cpu_usage(m, u).ok().filter(|v| *v != u64::MAX) {
        log.fields.push(("CPU_USAGE_NSEC", cpu_nsec));
        log.message = format!(
            "Consumed {} CPU time",
            format_timespan(cpu_nsec / NSEC_PER_USEC, USEC_PER_MSEC)
        );
        let (exit, enter) = (m[u].inactive_exit_timestamp, m[u].inactive_enter_timestamp);
        if exit.is_set() && enter.is_set() {
            let wall_clock_usec = usec_sub_unsigned(enter.monotonic, exit.monotonic);
            log.message += &format!(
                " over {} wall clock time",
                format_timespan(wall_clock_usec, USEC_PER_MSEC)
            );
        }
        log.raise_level(cpu_nsec, CPU_THRESHOLDS);
    }

    for (metric, field, suffix) in [
        (
            CGroupMemoryAccountingMetric::Peak,
            "MEMORY_PEAK",
            "memory peak",
        ),
        (
            CGroupMemoryAccountingMetric::SwapPeak,
            "MEMORY_SWAP_PEAK",
            "memory swap peak",
        ),
    ] {
        log.add_counter(
            unit_get_memory_accounting(m, u, metric),
            field,
            Some(suffix),
            MEMORY_THRESHOLDS,
        );
    }
    for (metric, field, suffix) in [
        (
            CGroupIoAccountingMetric::ReadBytes,
            "IO_METRIC_READ_BYTES",
            Some("read from disk"),
        ),
        (
            CGroupIoAccountingMetric::WriteBytes,
            "IO_METRIC_WRITE_BYTES",
            Some("written to disk"),
        ),
        (
            CGroupIoAccountingMetric::ReadOperations,
            "IO_METRIC_READ_OPERATIONS",
            None,
        ),
        (
            CGroupIoAccountingMetric::WriteOperations,
            "IO_METRIC_WRITE_OPERATIONS",
            None,
        ),
    ] {
        log.add_counter(
            unit_get_io_accounting(m, u, metric),
            field,
            suffix,
            IO_THRESHOLDS,
        );
    }
    for (metric, field, suffix) in [
        (
            CGroupIpAccountingMetric::IngressBytes,
            "IP_METRIC_INGRESS_BYTES",
            Some("incoming IP traffic"),
        ),
        (
            CGroupIpAccountingMetric::IngressPackets,
            "IP_METRIC_INGRESS_PACKETS",
            None,
        ),
        (
            CGroupIpAccountingMetric::EgressBytes,
            "IP_METRIC_EGRESS_BYTES",
            Some("outgoing IP traffic"),
        ),
        (
            CGroupIpAccountingMetric::EgressPackets,
            "IP_METRIC_EGRESS_PACKETS",
            None,
        ),
    ] {
        log.add_counter(
            unit_get_ip_accounting(m, u, metric),
            field,
            suffix,
            IP_THRESHOLDS,
        );
    }

    if log.fields.is_empty() {
        return;
    }
    let mid = SD_MESSAGE_UNIT_RESOURCES;
    let mut fields: Vec<(&str, &dyn Display)> = log
        .fields
        .iter()
        .map(|(name, v)| (*name, v as &dyn Display))
        .collect();
    fields.push(("MESSAGE_ID", &mid));
    let message = if log.message.is_empty() {
        "Completed"
    } else {
        &log.message
    };
    log_unit_internal(
        m,
        u,
        false,
        log.level,
        None,
        (file!(), line!(), module_path!()),
        &fields,
        format_args!("{}: {message}.", m[u].id),
    );
}

pub fn unit_log_success(m: &Manager, u: UnitIdx) {
    // Of little value to the user of a desktop with many devices.
    let level = if m.is_user() { LOG_DEBUG } else { LOG_INFO };
    log_unit_struct!(m, u, level, ["MESSAGE_ID" => SD_MESSAGE_UNIT_SUCCESS], "{}: Deactivated successfully.", m[u].id);
}

pub fn unit_log_failure(m: &Manager, u: UnitIdx, result: &str) {
    log_unit_struct!(
        m,
        u,
        LOG_WARNING,
        ["MESSAGE_ID" => SD_MESSAGE_UNIT_FAILURE_RESULT, "UNIT_RESULT" => result],
        "{}: Failed with result '{result}'.",
        m[u].id
    );
}

pub fn unit_log_skip(m: &Manager, u: UnitIdx, result: &str) {
    log_unit_struct!(
        m,
        u,
        LOG_INFO,
        ["MESSAGE_ID" => SD_MESSAGE_UNIT_SKIPPED, "UNIT_RESULT" => result],
        "{}: Skipped due to '{result}'.",
        m[u].id
    );
}

pub fn unit_log_result(m: &Manager, u: UnitIdx, success: bool, result: &str) {
    if success {
        unit_log_success(m, u)
    } else {
        unit_log_failure(m, u, result)
    }
}

/// `code` and `status` are as in `siginfo_t`.
pub fn unit_log_process_exit(
    m: &Manager,
    u: UnitIdx,
    kind: &str,
    command: &str,
    success: bool,
    code: i32,
    status: i32,
) {
    // Whoever exits by himself with an error most likely has explained that.
    let level = if success {
        LOG_DEBUG
    } else if code == libc::CLD_EXITED {
        LOG_NOTICE
    } else {
        LOG_WARNING
    };
    let code_name = strna(sigchld_code_to_string(code));
    let status_name = if code == libc::CLD_EXITED {
        strna(exit_status_to_string(status, ExitStatusClass::FULL)).to_owned()
    } else {
        signal_to_string(status)
    };
    log_unit_struct!(
        m,
        u,
        level,
        [
            "MESSAGE_ID" => SD_MESSAGE_UNIT_PROCESS_EXIT,
            "EXIT_CODE" => code_name,
            "EXIT_STATUS" => status,
            "COMMAND" => command,
        ],
        "{}: {kind} exited, code={code_name}, status={status}/{status_name}{}",
        m[u].id,
        if success { " (success)" } else { "" }
    );
}

pub fn unit_warn_if_dir_nonempty(m: &Manager, u: UnitIdx, dir: &str) {
    if !unit_log_level_test(&m[u], LOG_NOTICE) {
        return;
    }
    match dir_is_empty(dir, false) {
        Ok(true) | Err(Errno::ENOTDIR) => {}
        Ok(false) => log_unit_struct!(
            m,
            u,
            LOG_NOTICE,
            ["MESSAGE_ID" => SD_MESSAGE_OVERMOUNTING, "WHERE" => dir],
            "{}: Directory {dir} to mount over is not empty, mounting anyway.",
            m[u].id
        ),
        Err(e) => {
            log_unit_warning_errno!(m, u, e, "Failed to check directory {dir}");
        }
    }
}

pub fn unit_log_noncanonical_mount_path(m: &Manager, u: UnitIdx, dir: &str) -> Errno {
    log_unit_struct!(
        m,
        u,
        LOG_ERR,
        ["MESSAGE_ID" => SD_MESSAGE_NON_CANONICAL_MOUNT, "WHERE" => dir],
        "{}: Mount path {dir} is not canonical (contains a symlink).",
        m[u].id
    );
    Errno::ELOOP
}

pub fn unit_fail_if_noncanonical_mount_path(m: &Manager, u: UnitIdx, dir: &str) -> Result {
    let canonical = match chase(dir, None, ChaseFlags::NONEXISTENT) {
        Ok(chased) => chased.path,
        Err(e) => {
            log_unit_debug_errno!(m, u, e, "Failed to check {dir} for symlinks, ignoring");
            return Ok(());
        }
    };
    // Redundant slashes do no harm.
    if path_equal(dir, &canonical) {
        Ok(())
    } else {
        Err(unit_log_noncanonical_mount_path(m, u, dir))
    }
}
