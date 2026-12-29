//! Settings about resource control, and [Slice].

use sd_basic::cgroup_util::{
    CGroupController, CGroupMask, cg_cpu_weight_parse, cg_mask_from_string, cg_needs_escape,
    cg_weight_parse,
};
use sd_basic::conf_parser::{
    ParseContext, config_parse_enum, config_parse_enum_with_default, config_parse_unsigned,
    config_parse_value,
};
use sd_basic::escape::cescape;
use sd_basic::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use sd_basic::in_addr_util::InAddrPrefix;
use sd_basic::limits_util::physical_memory_scale;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::parse_helpers::{
    PathSimplifyWarnFlags, parse_socket_bind_item, path_simplify_and_warn,
};
use sd_basic::parse_util::{nft_identifier_valid, parse_boolean, parse_size, safe_atou64};
use sd_basic::path_util::{path_equal, valid_device_node_path};
use sd_basic::percent_util::{
    parse_permyriad, parse_permyriad_unbounded, uint32_scale_from_permyriad,
};
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full};
use sd_basic::string_util::{StringSafeFlags, startswith_set, string_is_safe};
use sd_basic::strv::strv_extend_strv;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, parse_sec};
use sd_basic::{Errno, Result, conf_log, conf_log_errno, conf_log_errno_field, log_error_errno};
use std::sync::atomic::{AtomicBool, Ordering};

use indexmap::IndexSet;

use super::util::{Field, INVALID_SYNTAX, expanded, expanded_unquoted, next_word};
use crate::bpf_program::{bpf_cgroup_attach_type_from_string, bpf_program_supported};
use crate::cgroup::{
    CGROUP_LIMIT_MAX, CGroupContext, CGroupDevicePolicy, CGroupIoDeviceLatency,
    CGroupIoDeviceLimit, CGroupIoDeviceWeight, CGroupIoLimitType, CGroupPressureWatch,
    CGroupSocketBindItem, CGroupTasksMax, CpuSetPartition, ManagedOomMode, ManagedOomPreference,
    NftSet, NftSetSource, cgroup_context_add_bpf_foreign_program, cgroup_context_add_device_allow,
    cgroup_device_permissions_from_string,
};
use crate::manager::{Manager, manager_load_unit};
use crate::unit::{UnitIdx, unit_set_slice, unit_vtable};
use crate::unit_printf::{unit_full_printf, unit_name_printf, unit_path_printf};

/// `NFPROTO_*` by name.
const NFPROTO: [(&str, i32); 6] = [
    ("arp", 3),
    ("bridge", 7),
    ("inet", 1),
    ("ip", 2),
    ("ip6", 10),
    ("netdev", 5),
];

pub fn config_parse_device_policy(
    c: &ParseContext<'_>,
    data: &mut CGroupDevicePolicy,
) -> Result<bool> {
    config_parse_enum(c, data, CGroupDevicePolicy::from_string)
}

pub fn config_parse_cpuset_partition(
    c: &ParseContext<'_>,
    data: &mut Option<CpuSetPartition>,
) -> Result<bool> {
    config_parse_enum_with_default(c, data, |s| CpuSetPartition::from_string(s).map(Some), None)
}

pub fn config_parse_managed_oom_preference(
    c: &ParseContext<'_>,
    data: &mut ManagedOomPreference,
) -> Result<bool> {
    config_parse_enum(c, data, ManagedOomPreference::from_string)
}

pub fn config_parse_pressure_watch(
    c: &ParseContext<'_>,
    data: &mut Option<CGroupPressureWatch>,
) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        CGroupPressureWatch::from_string_with_boolean(s, CGroupPressureWatch::Yes).map(Some)
    })
}

pub fn config_parse_cg_weight(c: &ParseContext<'_>, data: &mut u64) -> Result<bool> {
    config_parse_value(c, data, cg_weight_parse)
}

pub fn config_parse_cg_cpu_weight(c: &ParseContext<'_>, data: &mut u64) -> Result<bool> {
    config_parse_value(c, data, cg_cpu_weight_parse)
}

pub fn config_parse_unit_slice(c: &ParseContext<'_>, m: &mut Manager, u: UnitIdx) -> Result<bool> {
    let Some(k) = expanded_unquoted(c, unit_name_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    let slice = match manager_load_unit(m, Some(&k), None) {
        Ok(slice) => slice,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to load slice unit {k}, ignoring: {}",
                e.bus_error_message()
            );
            return Ok(false);
        }
    };
    if let Err(e) = unit_set_slice(m, u, slice) {
        conf_log_errno!(
            c,
            LOG_WARNING,
            e,
            "Failed to assign slice {} to unit {}, ignoring",
            m[slice].id,
            m[u].id
        );
    }
    Ok(false)
}

pub fn config_parse_cpu_quota(c: &ParseContext<'_>, data: &mut CGroupContext) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.cpu_quota_per_sec_usec = USEC_INFINITY;
        return Ok(false);
    }
    match parse_permyriad_unbounded(c.rvalue) {
        Ok(r) if r > 0 => data.cpu_quota_per_sec_usec = r as u64 * USEC_PER_SEC / 10_000,
        r => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                r,
                "Invalid CPU quota '{}', ignoring.",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_memory_limit(c: &ParseContext<'_>, data: &mut CGroupContext) -> Result<bool> {
    let protection = matches!(c.lvalue, "MemoryLow" | "StartupMemoryLow" | "MemoryMin");
    let may_be_zero = protection
        || matches!(
            c.lvalue,
            "MemorySwapMax" | "StartupMemorySwapMax" | "MemoryZSwapMax" | "StartupMemoryZSwapMax"
        );

    let bytes = match c.rvalue {
        "" if protection => 0,
        "" | "infinity" => CGROUP_LIMIT_MAX,
        rvalue => {
            let bytes = match parse_permyriad(rvalue) {
                Ok(r) => physical_memory_scale(r as u64, 10_000),
                Err(_) => match parse_size(rvalue, 1024) {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        conf_log_errno!(
                            c,
                            LOG_WARNING,
                            e,
                            "Invalid memory limit '{rvalue}', ignoring"
                        );
                        return Ok(false);
                    }
                },
            };
            if bytes == u64::MAX || (bytes == 0 && !may_be_zero) {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Memory limit '{rvalue}' out of range, ignoring."
                );
                return Ok(false);
            }
            bytes
        }
    };

    let (limit, set) = match c.lvalue {
        "MemoryMin" => (&mut data.memory_min, None),
        "MemoryLow" => (&mut data.memory_low, None),
        "StartupMemoryLow" => (
            &mut data.startup_memory_low,
            Some(&mut data.startup_memory_low_set),
        ),
        "MemoryHigh" => (&mut data.memory_high, None),
        "StartupMemoryHigh" => (
            &mut data.startup_memory_high,
            Some(&mut data.startup_memory_high_set),
        ),
        "MemoryMax" => (&mut data.memory_max, None),
        "StartupMemoryMax" => (
            &mut data.startup_memory_max,
            Some(&mut data.startup_memory_max_set),
        ),
        "MemorySwapMax" => (&mut data.memory_swap_max, None),
        "StartupMemorySwapMax" => (
            &mut data.startup_memory_swap_max,
            Some(&mut data.startup_memory_swap_max_set),
        ),
        "MemoryZSwapMax" => (&mut data.memory_zswap_max, None),
        "StartupMemoryZSwapMax" => (
            &mut data.startup_memory_zswap_max,
            Some(&mut data.startup_memory_zswap_max_set),
        ),
        _ => return Err(Errno::EINVAL),
    };
    *limit = bytes;
    if let Some(set) = set {
        *set = true;
    }
    Ok(false)
}

/// `default` is for the empty string: unset, or in a unit the default of the manager.
fn parse_tasks_max(
    c: &ParseContext<'_>,
    data: &mut CGroupTasksMax,
    default: CGroupTasksMax,
) -> Result<bool> {
    *data = match c.rvalue {
        "" => default,
        "infinity" => CGroupTasksMax::UNSET,
        rvalue => {
            if let Ok(r) = parse_permyriad(rvalue) {
                CGroupTasksMax {
                    value: r as u64,
                    scale: 10_000,
                }
            } else {
                match safe_atou64(rvalue) {
                    Ok(0 | u64::MAX) => {
                        conf_log!(
                            c,
                            LOG_WARNING,
                            "Maximum tasks value '{rvalue}' out of range, ignoring."
                        );
                        return Ok(false);
                    }
                    Ok(value) => CGroupTasksMax { value, scale: 0 },
                    Err(e) => {
                        conf_log_errno!(
                            c,
                            LOG_WARNING,
                            e,
                            "Invalid maximum tasks value '{rvalue}', ignoring"
                        );
                        return Ok(false);
                    }
                }
            }
        }
    };
    Ok(false)
}

/// Without a unit, for system.conf and user.conf.
pub fn config_parse_tasks_max(c: &ParseContext<'_>, data: &mut CGroupTasksMax) -> Result<bool> {
    parse_tasks_max(c, data, CGroupTasksMax::UNSET)
}

pub fn config_parse_unit_tasks_max(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let default = m.defaults.tasks_max;
    parse_tasks_max(c, &mut m[u].cgroup_mut().tasks_max, default)
}

/// A boolean for all controllers, or a list of them.
pub fn config_parse_delegate(c: &ParseContext<'_>, m: &mut Manager, u: UnitIdx) -> Result<bool> {
    if !unit_vtable(m, u).can_delegate {
        conf_log!(
            c,
            LOG_WARNING,
            "Delegate= setting not supported for this unit type, ignoring."
        );
        return Ok(false);
    }
    let context = m[u].cgroup_mut();
    if c.rvalue.is_empty() {
        context.delegate = true;
        context.delegate_controllers = CGroupMask::empty();
        return Ok(false);
    }
    if let Ok(b) = parse_boolean(c.rvalue) {
        context.delegate = b;
        context.delegate_controllers = if b {
            CGroupMask::DELEGATE
        } else {
            CGroupMask::empty()
        };
        return Ok(false);
    }

    let mut mask = CGroupMask::empty();
    let mut p = Some(c.rvalue);
    loop {
        match extract_first_word(&mut p, None, ExtractFlags::UNQUOTE) {
            Ok(None) => break,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "{INVALID_SYNTAX}, ignoring: {}",
                    c.rvalue
                );
                return Ok(false);
            }
            Ok(Some(word)) => match CGroupController::from_string(&word) {
                Some(controller) => mask |= controller.mask(),
                None => conf_log!(c, LOG_WARNING, "Invalid controller name '{word}', ignoring"),
            },
        }
    }
    context.delegate = true;
    context.delegate_controllers |= mask;
    Ok(false)
}

pub fn config_parse_delegate_subgroup(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if !unit_vtable(m, u).can_delegate {
        conf_log!(
            c,
            LOG_WARNING,
            "DelegateSubgroup= setting not supported for this unit type, ignoring."
        );
        return Ok(false);
    }
    if !c.rvalue.is_empty() && cg_needs_escape(c.rvalue) {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid control group name, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    m[u].cgroup_mut().delegate_subgroup = Some(c.rvalue).filter(|s| !s.is_empty()).map(Into::into);
    Ok(false)
}

/// Whether systemd-oomd can watch units of this type, else that is logged.
fn supports_managed_oom(c: &ParseContext<'_>, m: &Manager, u: UnitIdx) -> bool {
    let supported = unit_vtable(m, u).can_set_managed_oom;
    if !supported {
        conf_log!(
            c,
            LOG_WARNING,
            "{}= is not supported for this unit type, ignoring.",
            c.lvalue
        );
    }
    supported
}

pub fn config_parse_managed_oom_mode(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<ManagedOomMode>,
) -> Result<bool> {
    if !supports_managed_oom(c, m, u) {
        return Ok(false);
    }
    let mode = if c.rvalue.is_empty() {
        Some(ManagedOomMode::Auto)
    } else {
        ManagedOomMode::from_string(c.rvalue)
    };
    match mode {
        Some(mode) => *field(&mut m[u]) = mode,
        None => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::EINVAL,
                "{INVALID_SYNTAX}, ignoring: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_managed_oom_mem_pressure_limit(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if !supports_managed_oom(c, m, u) {
        return Ok(false);
    }
    let limit = if c.rvalue.is_empty() {
        Ok(0)
    } else {
        parse_permyriad(c.rvalue).map(uint32_scale_from_permyriad)
    };
    match limit {
        Ok(limit) => m[u].cgroup_mut().moom_mem_pressure_limit = limit,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse memory pressure limit value, ignoring: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_managed_oom_mem_pressure_duration_sec(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if !supports_managed_oom(c, m, u) {
        return Ok(false);
    }
    let usec: Usec = if c.rvalue.is_empty() {
        USEC_INFINITY
    } else {
        match parse_sec(c.rvalue) {
            Err(e) => return c.parse_error(e),
            Ok(usec) if usec < USEC_PER_SEC || usec == USEC_INFINITY => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "{}= must be at least 1s and less than infinity, ignoring: {}",
                    c.lvalue,
                    c.rvalue
                );
                return Ok(false);
            }
            Ok(usec) => usec,
        }
    };
    m[u].cgroup_mut().moom_mem_pressure_duration_usec = usec;
    Ok(false)
}

/// `ltype` tells whether duplicates are filtered.
pub fn config_parse_managed_oom_rules(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if !supports_managed_oom(c, m, u) {
        return Ok(false);
    }
    let rules = &mut m[u].cgroup_mut().moom_rules;
    if c.rvalue.is_empty() {
        rules.clear();
        return Ok(false);
    }
    let mut l = Vec::new();
    let mut p = Some(c.rvalue);
    loop {
        match extract_first_word(
            &mut p,
            None,
            ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE,
        ) {
            Ok(None) => break,
            Err(e) => return c.parse_error(e),
            Ok(Some(word)) if string_is_safe(&word, StringSafeFlags::FILENAME) => l.push(word),
            Ok(Some(word)) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Invalid rule name in {}=, ignoring: {word}",
                    c.lvalue
                );
            }
        }
    }
    strv_extend_strv(rules, &l, c.ltype != 0);
    Ok(false)
}

pub fn config_parse_device_allow(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].cgroup_mut().device_allow.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    let path = match extract_first_word(&mut p, None, ExtractFlags::UNQUOTE) {
        Ok(Some(v)) => v,
        r => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                r,
                "Failed to extract device path and rights from '{}', ignoring.",
                c.rvalue
            );
            return Ok(false);
        }
    };
    let Some(mut resolved) = expanded(c, unit_path_printf(m, u, &path), &path) else {
        return Ok(false);
    };
    if startswith_set(&resolved, &["block-", "char-"]).is_none() {
        let flags = PathSimplifyWarnFlags::empty();
        let Ok(simplified) = path_simplify_and_warn(&resolved, flags, c, c.lvalue) else {
            return Ok(false);
        };
        if !valid_device_node_path(&simplified) {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid device node path '{simplified}', ignoring."
            );
            return Ok(false);
        }
        resolved = simplified;
    }
    let rights = p.unwrap_or_default();
    let Some(permissions) = cgroup_device_permissions_from_string(rights) else {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            Errno::EINVAL,
            "Invalid device rights '{rights}', ignoring."
        );
        return Ok(false);
    };
    cgroup_context_add_device_allow(m[u].cgroup_mut(), &resolved, permissions);
    Ok(false)
}

/// Splits `path value`, and returns the path with its specifiers replaced, and the value. `None` if
/// there is something wrong with it, which was logged with `device` and `what` as names of the two.
fn parse_device_and_value<'a>(
    c: &ParseContext<'a>,
    m: &Manager,
    u: UnitIdx,
    device: &str,
    what: &str,
) -> Option<(String, &'a str)> {
    let mut p = Some(c.rvalue);
    let r = extract_first_word(&mut p, None, ExtractFlags::UNQUOTE);
    let Ok(path) = r else {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            r,
            "Failed to extract {device} and {what} from '{}', ignoring.",
            c.rvalue
        );
        return None;
    };
    let (Some(path), Some(value)) = (path, p.filter(|p| !p.is_empty())) else {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid {device} or {what} specified in '{}', ignoring.",
            c.rvalue
        );
        return None;
    };
    let resolved = expanded(c, unit_path_printf(m, u, &path), &path)?;
    let resolved =
        path_simplify_and_warn(&resolved, PathSimplifyWarnFlags::empty(), c, c.lvalue).ok()?;
    Some((resolved, value))
}

pub fn config_parse_io_device_weight(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].cgroup_mut().io_device_weights.clear();
        return Ok(false);
    }
    let Some((path, p)) = parse_device_and_value(c, m, u, "device path", "weight") else {
        return Ok(false);
    };
    match cg_weight_parse(p) {
        Ok(weight) => m[u]
            .cgroup_mut()
            .io_device_weights
            .push(CGroupIoDeviceWeight { path, weight }),
        Err(e) => {
            conf_log_errno!(c, LOG_WARNING, e, "IO weight '{p}' invalid, ignoring");
        }
    }
    Ok(false)
}

pub fn config_parse_io_device_latency(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].cgroup_mut().io_device_latencies.clear();
        return Ok(false);
    }
    let Some((path, p)) = parse_device_and_value(c, m, u, "device path", "latency") else {
        return Ok(false);
    };
    match parse_sec(p) {
        Ok(target_usec) => m[u]
            .cgroup_mut()
            .io_device_latencies
            .push(CGroupIoDeviceLatency { path, target_usec }),
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse timer value, ignoring: {p}"
            );
        }
    }
    Ok(false)
}

/// The settings are named after the limits.
pub fn config_parse_io_limit(c: &ParseContext<'_>, m: &mut Manager, u: UnitIdx) -> Result<bool> {
    let limit = CGroupIoLimitType::from_string(c.lvalue).ok_or(Errno::EINVAL)? as usize;
    if c.rvalue.is_empty() {
        for l in &mut m[u].cgroup_mut().io_device_limits {
            l.limits[limit] = CGROUP_LIMIT_MAX;
        }
        return Ok(false);
    }
    let Some((path, p)) = parse_device_and_value(c, m, u, "device node", "bandwidth") else {
        return Ok(false);
    };
    let num = if p == "infinity" {
        CGROUP_LIMIT_MAX
    } else {
        parse_size(p, 1000).unwrap_or(0)
    };
    if num == 0 {
        conf_log!(c, LOG_WARNING, "Invalid IO limit '{p}', ignoring.");
        return Ok(false);
    }
    let l = &mut m[u].cgroup_mut().io_device_limits;
    let i = l
        .iter()
        .position(|l| path_equal(&path, &l.path))
        .unwrap_or_else(|| {
            l.push(CGroupIoDeviceLimit {
                path,
                limits: [CGROUP_LIMIT_MAX; CGroupIoLimitType::COUNT],
            });
            l.len() - 1
        });
    l[i].limits[limit] = num;
    Ok(false)
}

pub fn config_parse_disable_controllers(
    c: &ParseContext<'_>,
    data: &mut CGroupContext,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.disable_controllers = CGroupMask::empty();
        return Ok(false);
    }
    match cg_mask_from_string(c.rvalue) {
        Ok(mask) if !mask.is_empty() => data.disable_controllers |= mask,
        r => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                r,
                "Invalid cgroup string: {}, ignoring",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_in_addr_prefixes(
    c: &ParseContext<'_>,
    data: &mut IndexSet<InAddrPrefix>,
) -> Result<bool> {
    let section = c.section.unwrap_or_default();
    sd_basic::in_addr_prefix_util::config_parse_in_addr_prefixes(
        c.at(),
        section,
        c.lvalue,
        c.ltype,
        c.rvalue,
        data,
    );
    Ok(true)
}

pub fn config_parse_ip_filter_bpf_progs(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<String>>,
) -> Result<bool> {
    static WARNED: AtomicBool = AtomicBool::new(false);

    if c.rvalue.is_empty() {
        field(&mut m[u]).clear();
        return Ok(false);
    }
    let Some(resolved) = expanded(c, unit_path_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    let Ok(resolved) = path_simplify_and_warn(
        &resolved,
        PathSimplifyWarnFlags::CHECK_ABSOLUTE,
        c,
        c.lvalue,
    ) else {
        return Ok(false);
    };
    let paths = field(&mut m[u]);
    if paths.contains(&resolved) {
        return Ok(false);
    }
    paths.push(resolved);

    if bpf_program_supported().is_err() {
        conf_log!(
            c,
            if WARNED.swap(true, Ordering::Relaxed) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            },
            "Configures an IP firewall with BPF programs ({}={}), but the local system does not support BPF/cgroup based firewalling with multiple filters. Starting this unit will fail! (This warning is only shown for the first loaded unit using IP firewalling.)",
            c.lvalue,
            c.rvalue
        );
    }
    Ok(false)
}

pub fn config_parse_bpf_foreign_program(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].cgroup_mut().bpf_foreign_programs.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    let word = match extract_first_word(&mut p, Some(":"), ExtractFlags::empty()) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse foreign BPF program, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    let (Some(word), Some(path)) = (word, p.filter(|p| !p.is_empty())) else {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid syntax in {}=, ignoring: {}",
            c.lvalue,
            c.rvalue
        );
        return Ok(false);
    };
    let Some(attach_type) = bpf_cgroup_attach_type_from_string(&word) else {
        conf_log!(
            c,
            LOG_WARNING,
            "Unknown BPF attach type={word}, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    };
    let resolved = match unit_path_printf(m, u, path) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to resolve unit specifiers in '{path}', ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    let Ok(resolved) = path_simplify_and_warn(
        &resolved,
        PathSimplifyWarnFlags::CHECK_ABSOLUTE,
        c,
        c.lvalue,
    ) else {
        return Ok(false);
    };
    cgroup_context_add_bpf_foreign_program(m[u].cgroup_mut(), attach_type, &resolved)
        .map_err(|e| log_error_errno!(e, "Failed to add foreign BPF program to cgroup context"))?;
    Ok(false)
}

pub fn config_parse_cgroup_socket_bind(
    c: &ParseContext<'_>,
    data: &mut Vec<CGroupSocketBindItem>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(false);
    }
    let item = match parse_socket_bind_item(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Unable to parse {}= assignment, ignoring: {}",
                c.lvalue,
                c.rvalue
            );
            return Ok(false);
        }
    };
    let item = CGroupSocketBindItem {
        address_family: item.address_family,
        ip_protocol: item.ip_protocol,
        nr_ports: item.nr_ports,
        port_min: item.port_min,
    };
    data.insert(0, item);
    Ok(false)
}

pub fn config_parse_restrict_network_interfaces(
    c: &ParseContext<'_>,
    data: &mut CGroupContext,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.restrict_network_interfaces.clear();
        return Ok(false);
    }
    let (rvalue, is_allow_rule) = c
        .rvalue
        .strip_prefix('~')
        .map_or((c.rvalue, true), |s| (s, false));
    let c = &ParseContext { rvalue, ..*c };
    // The first assignment decides what kind of list it is.
    if data.restrict_network_interfaces.is_empty() {
        data.restrict_network_interfaces_is_allow_list = is_allow_rule;
    }
    let mut p = Some(rvalue);
    let complaint = format!("Trailing garbage in {}", c.lvalue);
    while let Some(word) = next_word(c, &mut p, ExtractFlags::UNQUOTE, &complaint) {
        if !ifname_valid_full(&word, IfnameValidFlags::ALTERNATIVE) {
            conf_log!(c, LOG_WARNING, "Invalid interface name, ignoring: {word}");
        } else if data.restrict_network_interfaces_is_allow_list != is_allow_rule {
            data.restrict_network_interfaces.shift_remove(&word);
        } else {
            data.restrict_network_interfaces.insert(word);
        }
    }
    Ok(false)
}

pub fn config_parse_bind_network_interface(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].cgroup_mut().bind_network_interface = None;
        return Ok(false);
    }
    let Some(k) = expanded_unquoted(c, unit_full_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    if !ifname_valid_full(&k, IfnameValidFlags::ALTERNATIVE) {
        conf_log!(c, LOG_WARNING, "Invalid interface name, ignoring: {k}");
        return Ok(false);
    }
    m[u].cgroup_mut().bind_network_interface = Some(k);
    Ok(false)
}

/// Tuples of source, protocol family, table and set.
pub fn config_parse_cgroup_nft_set(c: &ParseContext<'_>, data: &mut Vec<NftSet>) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(true);
    }
    let bad = |what: &str, value: &str| {
        conf_log!(c, LOG_WARNING, "{what} {}, ignoring", cescape(value));
        Ok(false)
    };
    let mut p = Some(c.rvalue);
    loop {
        let tuple = match extract_first_word(
            &mut p,
            None,
            ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE,
        ) {
            Ok(Some(tuple)) => tuple,
            Ok(None) => return Ok(true),
            Err(e) => return c.parse_error(e),
        };
        let mut q = Some(&*tuple);
        let words =
            extract_many_words::<4>(&mut q, Some(":"), ExtractFlags::CUNESCAPE).unwrap_or_default();
        let ([Some(source), Some(family), Some(table), Some(set)], None | Some("")) = (words, q)
        else {
            return bad("Failed to parse NFT set", &tuple);
        };
        let Some(source_type) = NftSetSource::from_string(&source).filter(|s| {
            matches!(
                s,
                NftSetSource::Cgroup | NftSetSource::User | NftSetSource::Group
            )
        }) else {
            return bad("Unknown NFT source", &source);
        };
        let Some((_, nfproto)) = NFPROTO.iter().find(|(name, _)| *name == family) else {
            return bad("Unknown NFT protocol family", &family);
        };
        if !nft_identifier_valid(&table) {
            return bad("Invalid table name", &table);
        }
        if !nft_identifier_valid(&set) {
            return bad("Invalid set name", &set);
        }
        data.push(NftSet {
            source: source_type,
            nfproto: *nfproto,
            table,
            set,
        });
    }
}

pub fn config_parse_concurrency_max(c: &ParseContext<'_>, data: &mut u32) -> Result<bool> {
    if c.rvalue.is_empty() || c.rvalue == "infinity" {
        *data = u32::MAX;
        return Ok(false);
    }
    config_parse_unsigned(c, data)
}
