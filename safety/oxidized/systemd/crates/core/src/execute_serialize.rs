//! `src/core/execute-serialize.c`: the format in which an invocation is handed
//! to the executor. It has to stay compatible with upstream's, so that each
//! side can be tested with the other one's counterpart.
//!
//! Five sections, for context, command, parameters, runtime and cgroup, each ended by an empty line.

use std::os::fd::{AsFd, BorrowedFd, IntoRawFd, OwnedFd, RawFd};
use std::rc::Rc;

use indexmap::IndexMap;
use sd_basic::af_list::af_max;
use sd_basic::capability_util::CAP_MASK_UNSET;
use sd_basic::cgroup_util::{CGROUP_IO_LIMIT_DEFAULTS, cg_mask_from_string, cg_mask_to_string};
use sd_basic::cpu_set_util::{CpuSet, cpu_set_to_range_string, parse_cpu_set};
use sd_basic::escape::{UnescapeFlags, cunescape, shell_escape, xescape};
use sd_basic::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use sd_basic::fd_util::{borrow_fd, read_nr_open, safe_close};
use sd_basic::fdset::FdSet;
use sd_basic::fileio::{LONG_LINE_MAX, ReadLineFlags, read_line_full};
use sd_basic::gpt::PartitionDesignator;
use sd_basic::hexdecoct::{base64mem, unbase64mem, unhexmem};
use sd_basic::id128::sd_id128_from_string;
use sd_basic::image_policy::{ImagePolicy, image_policy_from_string, image_policy_to_string};
use sd_basic::in_addr_prefix_util::in_addr_prefix_add;
use sd_basic::in_addr_util::in_addr_prefix_from_string_auto;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::mount_options::MountOptions;
use sd_basic::numa_util::{Mpol, numa_policy_get_type};
use sd_basic::open_file::{open_file_parse, open_file_to_string};
use sd_basic::parse_helpers::parse_socket_bind_item;
use sd_basic::parse_util::{
    parse_boolean, parse_mode, safe_atoi, safe_atou, safe_atou64, safe_atoux64, safe_atozu,
};
use sd_basic::path_util::path_equal;
use sd_basic::process_util::{
    personality_from_string, personality_to_string, sched_policy_from_string,
    sched_policy_to_string_alloc,
};
use sd_basic::rlimit_util::{rlimit_format, rlimit_from_string, rlimit_parse, rlimit_to_string};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::serialize::{
    deserialize_fd, deserialize_fd_many, deserialize_strv, deserialize_usec, serialize_bool,
    serialize_bool_elide, serialize_fd, serialize_fd_many, serialize_item,
    serialize_item_base64mem, serialize_item_escaped, serialize_item_format, serialize_item_hexmem,
    serialize_item_tristate, serialize_string_set, serialize_strv, serialize_usec,
};
use sd_basic::string_util::{WHITESPACE, split_pair, yes_no};
use sd_basic::time::NSEC_INFINITY;
use sd_basic::unit_def::ExecDirectoryType;
use sd_basic::{Errno, Result, log_debug_errno, log_full_errno_field, log_warning};

use crate::cgroup::{
    CGROUP_LIMIT_MAX, CGROUP_WEIGHT_INVALID, CGroupContext, CGroupDevicePermissions,
    CGroupDevicePolicy, CGroupIoDeviceLatency, CGroupIoDeviceLimit, CGroupIoDeviceWeight,
    CGroupIoLimitType, CGroupPressureWatch, CGroupSocketBindItem, CpuSetPartition, ManagedOomMode,
    ManagedOomPreference, PressureResource, cgroup_context_add_bpf_foreign_program,
    cgroup_context_add_or_update_device_allow, cgroup_socket_bind_item_to_string,
};
use crate::dynamic_user::{
    DynamicCreds, dynamic_user_deserialize_standalone, dynamic_user_serialize_one,
};
use crate::exec_credential::{
    exec_context_put_import_credential, exec_context_put_load_credential,
    exec_context_put_set_credential,
};
use crate::execute::{
    ExecCommand, ExecCommandFlags, ExecContext, ExecDirectoryFlags, ExecFlags, ExecInput,
    ExecKeyringMode, ExecMemoryThp, ExecOutput, ExecParameters, ExecPreserveMode, ExecRuntime,
    ExecSharedRuntime, ExecUtmpMode, NAMESPACE_FLAGS_INITIAL, PERSONALITY_INVALID,
    exec_context_restrict_filesystems_set, exec_directory_add,
};
use crate::namespace::{
    BindMount, MountImage, MountImageType, PrivateBPF, PrivatePIDs, PrivateTmp, PrivateUsers,
    ProcSubset, ProtectControlGroups, ProtectHome, ProtectHostname, ProtectProc, ProtectSystem,
    temporary_filesystem_add,
};

use crate::unit::LOG_EXTRA_FIELDS_MAX;

const NR_OPEN_MINIMUM: u32 = 64;

/// The next line of a section with its key and value, `None` at the end marker. Lines without a key
/// have an empty one, so that nobody knows it.
fn next_line(f: &mut &[u8]) -> Result<Option<(Vec<u8>, usize)>> {
    let line = read_line_full(f, LONG_LINE_MAX, ReadLineFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to read serialization line"))?;
    let Some(line) = line else { return Ok(None) };
    let line = line.trim_ascii().to_vec();
    if line.is_empty() {
        return Ok(None);
    }
    let key = line.iter().position(|b| *b == b'=').unwrap_or(0);
    Ok(Some((line, key)))
}

/// Runs `f` for the lines of a section. It returns false for keys that it does not know.
fn for_each_line(
    f: &mut &[u8],
    prefix: &str,
    mut parse: impl FnMut(&str, &[u8]) -> Result<bool>,
) -> Result {
    while let Some((line, eq)) = next_line(f)? {
        let known = match std::str::from_utf8(&line[..eq])
            .ok()
            .and_then(|key| key.strip_prefix(prefix))
        {
            Some(key) => parse(key, &line[eq + 1..])?,
            None => false,
        };
        if !known {
            log_warning!(
                "Failed to parse serialized line, ignoring: {}",
                String::from_utf8_lossy(&line)
            );
        }
    }
    Ok(())
}

fn text(value: &[u8]) -> Result<&str> {
    std::str::from_utf8(value).ok().ok_or(Errno::EILSEQ)
}

fn some<T>(value: Option<T>) -> Result<T> {
    value.ok_or(Errno::EINVAL)
}

/// How tristates are read: any number but 0 is true, negative ones are "not set".
fn parse_tristate_number(value: &str) -> Result<Option<bool>> {
    let i = safe_atoi(value)?;
    Ok((i >= 0).then_some(i > 0))
}

/// Adds an entry to a hashmap like `hashmap_ensure_put()`: again is fine, another value is not.
fn put(map: &mut IndexMap<i32, i32>, key: i32, value: i32) -> Result {
    match map.insert(key, value) {
        Some(old) if old != value => Err(Errno::EEXIST),
        _ => Ok(()),
    }
}

fn parse_cpu_set_once(value: &str, c: &mut CpuSet) -> Result {
    if c.is_set() {
        return Err(Errno::EINVAL);
    }
    *c = parse_cpu_set(value)?;
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "one item for each setting, mirrors exec_cgroup_context_serialize(), which is longer"
)]
fn exec_cgroup_context_serialize(c: Option<&CGroupContext>, f: &mut String) -> Result {
    let Some(c) = c else { return Ok(()) };

    serialize_bool_elide(f, "exec-cgroup-context-io-accounting", c.io_accounting)?;
    serialize_bool_elide(
        f,
        "exec-cgroup-context-memory-accounting",
        c.memory_accounting,
    )?;
    serialize_bool_elide(
        f,
        "exec-cgroup-context-tasks-accounting",
        c.tasks_accounting,
    )?;
    serialize_bool_elide(f, "exec-cgroup-context-ip-accounting", c.ip_accounting)?;
    serialize_bool_elide(
        f,
        "exec-cgroup-context-memory-oom-group",
        c.memory_oom_group,
    )?;
    if c.cpu_weight != CGROUP_WEIGHT_INVALID {
        serialize_item_format(f, "exec-cgroup-context-cpu-weight", c.cpu_weight)?;
    }
    if c.startup_cpu_weight != CGROUP_WEIGHT_INVALID {
        serialize_item_format(
            f,
            "exec-cgroup-context-startup-cpu-weight",
            c.startup_cpu_weight,
        )?;
    }
    serialize_usec(
        f,
        "exec-cgroup-context-cpu-quota-per-sec-usec",
        c.cpu_quota_per_sec_usec,
    )?;
    serialize_usec(
        f,
        "exec-cgroup-context-cpu-quota-period-usec",
        c.cpu_quota_period_usec,
    )?;

    for (key, set) in [
        ("exec-cgroup-context-allowed-cpus", &c.cpuset_cpus),
        (
            "exec-cgroup-context-startup-allowed-cpus",
            &c.startup_cpuset_cpus,
        ),
        ("exec-cgroup-context-allowed-memory-nodes", &c.cpuset_mems),
        (
            "exec-cgroup-context-startup-allowed-memory-nodes",
            &c.startup_cpuset_mems,
        ),
    ] {
        serialize_item(f, key, cpu_set_to_range_string(set).as_str())?;
    }
    serialize_item(
        f,
        "exec-cgroup-context-cpuset-partition",
        c.cpuset_partition.map(CpuSetPartition::as_str),
    )?;

    if c.io_weight != CGROUP_WEIGHT_INVALID {
        serialize_item_format(f, "exec-cgroup-context-io-weight", c.io_weight)?;
    }
    if c.startup_io_weight != CGROUP_WEIGHT_INVALID {
        serialize_item_format(
            f,
            "exec-cgroup-context-startup-io-weight",
            c.startup_io_weight,
        )?;
    }

    for (key, value, default) in [
        ("exec-cgroup-context-memory-min", c.memory_min, 0),
        ("exec-cgroup-context-memory-low", c.memory_low, 0),
        (
            "exec-cgroup-context-startup-memory-low",
            c.startup_memory_low,
            0,
        ),
        (
            "exec-cgroup-context-memory-high",
            c.memory_high,
            CGROUP_LIMIT_MAX,
        ),
        (
            "exec-cgroup-context-startup-memory-high",
            c.startup_memory_high,
            CGROUP_LIMIT_MAX,
        ),
        (
            "exec-cgroup-context-memory-max",
            c.memory_max,
            CGROUP_LIMIT_MAX,
        ),
        (
            "exec-cgroup-context-startup-memory-max",
            c.startup_memory_max,
            CGROUP_LIMIT_MAX,
        ),
        (
            "exec-cgroup-context-memory-swap-max",
            c.memory_swap_max,
            CGROUP_LIMIT_MAX,
        ),
        (
            "exec-cgroup-context-startup-memory-swap-max",
            c.startup_memory_swap_max,
            CGROUP_LIMIT_MAX,
        ),
        (
            "exec-cgroup-context-memory-zswap-max",
            c.memory_zswap_max,
            CGROUP_LIMIT_MAX,
        ),
        (
            "exec-cgroup-context-startup-memory-zswap-max",
            c.startup_memory_zswap_max,
            CGROUP_LIMIT_MAX,
        ),
    ] {
        if value != default {
            serialize_item_format(f, key, value)?;
        }
    }
    serialize_bool(
        f,
        "exec-cgroup-context-memory-zswap-writeback",
        c.memory_zswap_writeback,
    )?;

    if c.tasks_max.value != u64::MAX {
        serialize_item_format(f, "exec-cgroup-context-tasks-max-value", c.tasks_max.value)?;
    }
    if c.tasks_max.scale > 0 {
        serialize_item_format(f, "exec-cgroup-context-tasks-max-scale", c.tasks_max.scale)?;
    }

    serialize_bool_elide(
        f,
        "exec-cgroup-context-startup-memory-low-set",
        c.startup_memory_low_set,
    )?;
    serialize_bool_elide(
        f,
        "exec-cgroup-context-startup-memory-high-set",
        c.startup_memory_high_set,
    )?;
    serialize_bool_elide(
        f,
        "exec-cgroup-context-startup-memory-max-set",
        c.startup_memory_max_set,
    )?;
    serialize_bool_elide(
        f,
        "exec-cgroup-context-startup-memory-swap-max-set",
        c.startup_memory_swap_max_set,
    )?;
    serialize_bool_elide(
        f,
        "exec-cgroup-context-startup-memory-zswap-max-set",
        c.startup_memory_zswap_max_set,
    )?;

    serialize_item(
        f,
        "exec-cgroup-context-device-policy",
        c.device_policy.as_str(),
    )?;
    let disable_controllers = cg_mask_to_string(c.disable_controllers);
    serialize_item(
        f,
        "exec-cgroup-context-disable-controllers",
        disable_controllers.as_deref(),
    )?;
    let delegate_controllers = cg_mask_to_string(c.delegate_controllers);
    serialize_item(
        f,
        "exec-cgroup-context-delegate-controllers",
        delegate_controllers.as_deref(),
    )?;
    serialize_bool_elide(f, "exec-cgroup-context-delegate", c.delegate)?;

    serialize_item(
        f,
        "exec-cgroup-context-managed-oom-swap",
        c.moom_swap.as_str(),
    )?;
    serialize_item(
        f,
        "exec-cgroup-context-managed-oom-memory-pressure",
        c.moom_mem_pressure.as_str(),
    )?;
    serialize_item_format(
        f,
        "exec-cgroup-context-managed-oom-memory-pressure-limit",
        c.moom_mem_pressure_limit,
    )?;
    serialize_usec(
        f,
        "exec-cgroup-context-managed-oom-memory-pressure-duration-usec",
        c.moom_mem_pressure_duration_usec,
    )?;
    serialize_item(
        f,
        "exec-cgroup-context-managed-oom-preference",
        c.moom_preference.as_str(),
    )?;
    serialize_strv(f, "exec-cgroup-context-managed-oom-rules", &c.moom_rules)?;

    for (key, resource) in [
        (
            "exec-cgroup-context-memory-pressure-watch",
            PressureResource::Memory,
        ),
        (
            "exec-cgroup-context-cpu-pressure-watch",
            PressureResource::Cpu,
        ),
        (
            "exec-cgroup-context-io-pressure-watch",
            PressureResource::Io,
        ),
    ] {
        serialize_item(
            f,
            key,
            c.pressure[resource as usize]
                .watch
                .map(CGroupPressureWatch::as_str),
        )?;
    }
    serialize_item(
        f,
        "exec-cgroup-context-delegate-subgroup",
        c.delegate_subgroup.as_deref(),
    )?;
    for (key, resource) in [
        (
            "exec-cgroup-context-memory-pressure-threshold-usec",
            PressureResource::Memory,
        ),
        (
            "exec-cgroup-context-cpu-pressure-threshold-usec",
            PressureResource::Cpu,
        ),
        (
            "exec-cgroup-context-io-pressure-threshold-usec",
            PressureResource::Io,
        ),
    ] {
        serialize_usec(f, key, c.pressure[resource as usize].threshold_usec)?;
    }

    for a in &c.device_allow {
        let value = format!(
            "{} {}",
            a.path,
            cgroup_device_permissions_to_string(a.permissions)
        );
        serialize_item(f, "exec-cgroup-context-device-allow", value.as_str())?;
    }
    for w in &c.io_device_weights {
        serialize_item_format(
            f,
            "exec-cgroup-context-io-device-weight",
            format_args!("{} {}", w.path, w.weight),
        )?;
    }
    for l in &c.io_device_latencies {
        let value = format_args!("{} {}", l.path, l.target_usec);
        serialize_item_format(
            f,
            "exec-cgroup-context-io-device-latency-target-usec",
            value,
        )?;
    }
    for l in &c.io_device_limits {
        for t in CGroupIoLimitType::ALL {
            let limit = l.limits[*t as usize];
            if limit != CGROUP_IO_LIMIT_DEFAULTS[*t as usize] {
                let key = format!("exec-cgroup-context-io-device-limit-{t}");
                serialize_item_format(f, &key, format_args!("{} {limit}", l.path))?;
            }
        }
    }

    for a in &c.ip_address_allow {
        serialize_item_format(f, "exec-cgroup-context-ip-address-allow", a)?;
    }
    for a in &c.ip_address_deny {
        serialize_item_format(f, "exec-cgroup-context-ip-address-deny", a)?;
    }
    serialize_bool_elide(
        f,
        "exec-cgroup-context-ip-address-allow-reduced",
        c.ip_address_allow_reduced,
    )?;
    serialize_bool_elide(
        f,
        "exec-cgroup-context-ip-address-deny-reduced",
        c.ip_address_deny_reduced,
    )?;

    serialize_strv(
        f,
        "exec-cgroup-context-ip-ingress-filter-path",
        &c.ip_filters_ingress,
    )?;
    serialize_strv(
        f,
        "exec-cgroup-context-ip-egress-filter-path",
        &c.ip_filters_egress,
    )?;
    for p in &c.bpf_foreign_programs {
        let value = format_args!("{} {}", p.attach_type, p.bpffs_path);
        serialize_item_format(f, "exec-cgroup-context-bpf-program", value)?;
    }

    for item in &c.socket_bind_allow {
        let value = cgroup_socket_bind_item_to_string(item);
        serialize_item(f, "exec-cgroup-context-socket-bind-allow", value.as_str())?;
    }
    for item in &c.socket_bind_deny {
        let value = cgroup_socket_bind_item_to_string(item);
        serialize_item(f, "exec-cgroup-context-socket-bind-deny", value.as_str())?;
    }

    serialize_string_set(
        f,
        "exec-cgroup-context-restrict-network-interfaces",
        &c.restrict_network_interfaces,
    )?;
    serialize_bool_elide(
        f,
        "exec-cgroup-context-restrict-network-interfaces-is-allow-list",
        c.restrict_network_interfaces_is_allow_list,
    )?;
    serialize_item(
        f,
        "exec-cgroup-context-bind-iface",
        c.bind_network_interface.as_deref(),
    )?;

    f.push('\n');
    Ok(())
}

/// In upstream's order, which is not that of the bits.
fn cgroup_device_permissions_to_string(p: CGroupDevicePermissions) -> String {
    [
        (CGroupDevicePermissions::READ, 'r'),
        (CGroupDevicePermissions::WRITE, 'w'),
        (CGroupDevicePermissions::MKNOD, 'm'),
    ]
    .iter()
    .filter(|(flag, _)| p.contains(*flag))
    .map(|(_, c)| c)
    .collect()
}

fn cgroup_device_permissions_from_string(s: &str) -> Result<CGroupDevicePermissions> {
    s.chars()
        .try_fold(CGroupDevicePermissions::empty(), |p, c| match c {
            'r' => Ok(p | CGroupDevicePermissions::READ),
            'w' => Ok(p | CGroupDevicePermissions::WRITE),
            'm' => Ok(p | CGroupDevicePermissions::MKNOD),
            _ => Err(Errno::EINVAL),
        })
}

/// The position of the entry for the device, which is added in front if there is none.
fn device_entry<T>(
    list: &mut Vec<T>,
    path: &str,
    path_of: fn(&T) -> &str,
    new: impl FnOnce() -> T,
) -> usize {
    list.iter()
        .position(|e| path_equal(path_of(e), path))
        .unwrap_or_else(|| {
            list.insert(0, new());
            0
        })
}

fn socket_bind_item(value: &str) -> Result<CGroupSocketBindItem> {
    let item = parse_socket_bind_item(value)?;
    Ok(CGroupSocketBindItem {
        address_family: item.address_family,
        ip_protocol: item.ip_protocol,
        nr_ports: item.nr_ports,
        port_min: item.port_min,
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "one arm for each setting, exec_cgroup_context_deserialize() has three times as many lines"
)]
fn exec_cgroup_context_deserialize_one(
    c: &mut CGroupContext,
    key: &str,
    val: &str,
) -> Result<bool> {
    let pressure = |c: &mut CGroupContext, r: PressureResource, value| {
        c.pressure[r as usize].watch = Some(value)
    };
    match key {
        "io-accounting" => c.io_accounting = parse_boolean(val)?,
        "memory-accounting" => c.memory_accounting = parse_boolean(val)?,
        "tasks-accounting" => c.tasks_accounting = parse_boolean(val)?,
        "ip-accounting" => c.ip_accounting = parse_boolean(val)?,
        "memory-oom-group" => c.memory_oom_group = parse_boolean(val)?,
        "cpu-weight" => c.cpu_weight = safe_atou64(val)?,
        "startup-cpu-weight" => c.startup_cpu_weight = safe_atou64(val)?,
        "cpu-quota-per-sec-usec" => c.cpu_quota_per_sec_usec = deserialize_usec(val)?,
        "cpu-quota-period-usec" => c.cpu_quota_period_usec = deserialize_usec(val)?,
        "allowed-cpus" => parse_cpu_set_once(val, &mut c.cpuset_cpus)?,
        "startup-allowed-cpus" => parse_cpu_set_once(val, &mut c.startup_cpuset_cpus)?,
        "allowed-memory-nodes" => parse_cpu_set_once(val, &mut c.cpuset_mems)?,
        "startup-allowed-memory-nodes" => parse_cpu_set_once(val, &mut c.startup_cpuset_mems)?,
        "cpuset-partition" => c.cpuset_partition = Some(some(CpuSetPartition::from_string(val))?),
        "io-weight" => c.io_weight = safe_atou64(val)?,
        "startup-io-weight" => c.startup_io_weight = safe_atou64(val)?,
        "memory-min" => c.memory_min = safe_atou64(val)?,
        "memory-low" => c.memory_low = safe_atou64(val)?,
        "startup-memory-low" => c.startup_memory_low = safe_atou64(val)?,
        "memory-high" => c.memory_high = safe_atou64(val)?,
        "startup-memory-high" => c.startup_memory_high = safe_atou64(val)?,
        "memory-max" => c.memory_max = safe_atou64(val)?,
        "startup-memory-max" => c.startup_memory_max = safe_atou64(val)?,
        "memory-swap-max" => c.memory_swap_max = safe_atou64(val)?,
        "startup-memory-swap-max" => c.startup_memory_swap_max = safe_atou64(val)?,
        "memory-zswap-max" => c.memory_zswap_max = safe_atou64(val)?,
        "startup-memory-zswap-max" => c.startup_memory_zswap_max = safe_atou64(val)?,
        "memory-zswap-writeback" => c.memory_zswap_writeback = parse_boolean(val)?,
        "tasks-max-value" => c.tasks_max.value = safe_atou64(val)?,
        "tasks-max-scale" => c.tasks_max.scale = safe_atou64(val)?,
        "startup-memory-low-set" => c.startup_memory_low_set = parse_boolean(val)?,
        "startup-memory-high-set" => c.startup_memory_high_set = parse_boolean(val)?,
        "startup-memory-max-set" => c.startup_memory_max_set = parse_boolean(val)?,
        "startup-memory-swap-max-set" => c.startup_memory_swap_max_set = parse_boolean(val)?,
        "startup-memory-zswap-max-set" => c.startup_memory_zswap_max_set = parse_boolean(val)?,
        "device-policy" => c.device_policy = some(CGroupDevicePolicy::from_string(val))?,
        "disable-controllers" => c.disable_controllers = cg_mask_from_string(val)?,
        "delegate-controllers" => c.delegate_controllers = cg_mask_from_string(val)?,
        "delegate" => c.delegate = parse_boolean(val)?,
        "managed-oom-swap" => c.moom_swap = some(ManagedOomMode::from_string(val))?,
        "managed-oom-memory-pressure" => {
            c.moom_mem_pressure = some(ManagedOomMode::from_string(val))?
        }
        "managed-oom-memory-pressure-limit" => c.moom_mem_pressure_limit = safe_atou(val)?,
        "managed-oom-preference" => {
            c.moom_preference = some(ManagedOomPreference::from_string(val))?
        }
        "managed-oom-memory-pressure-duration-usec" => {
            c.moom_mem_pressure_duration_usec = deserialize_usec(val)?;
        }
        "managed-oom-rules" => deserialize_strv(val, &mut c.moom_rules)?,
        "memory-pressure-watch" => {
            pressure(c, PressureResource::Memory, some(pressure_watch(val))?)
        }
        "cpu-pressure-watch" => pressure(c, PressureResource::Cpu, some(pressure_watch(val))?),
        "io-pressure-watch" => pressure(c, PressureResource::Io, some(pressure_watch(val))?),
        "delegate-subgroup" => c.delegate_subgroup = Some(val.into()),
        "memory-pressure-threshold-usec" => {
            c.pressure[PressureResource::Memory as usize].threshold_usec = deserialize_usec(val)?;
        }
        "cpu-pressure-threshold-usec" => {
            c.pressure[PressureResource::Cpu as usize].threshold_usec = deserialize_usec(val)?;
        }
        "io-pressure-threshold-usec" => {
            c.pressure[PressureResource::Io as usize].threshold_usec = deserialize_usec(val)?;
        }
        "device-allow" => {
            let [path, rwm] = extract_many_words(&mut Some(val), Some(" "), ExtractFlags::empty())?;
            let permissions =
                cgroup_device_permissions_from_string(rwm.as_deref().unwrap_or_default())?;
            cgroup_context_add_or_update_device_allow(c, &some(path)?, permissions);
        }
        "io-device-weight" => {
            let [path, weight] =
                extract_many_words(&mut Some(val), Some(" "), ExtractFlags::empty())?;
            let (path, weight) = (some(path)?, some(weight)?);
            let list = &mut c.io_device_weights;
            let i = device_entry(
                list,
                &path,
                |e| &e.path,
                || CGroupIoDeviceWeight {
                    path: path.clone(),
                    weight: 0,
                },
            );
            c.io_device_weights[i].weight = safe_atou64(&weight)?;
        }
        "io-device-latency-target-usec" => {
            let [path, target] =
                extract_many_words(&mut Some(val), Some(" "), ExtractFlags::empty())?;
            let (path, target) = (some(path)?, some(target)?);
            let new = || CGroupIoDeviceLatency {
                path: path.clone(),
                target_usec: 0,
            };
            let i = device_entry(&mut c.io_device_latencies, &path, |e| &e.path, new);
            c.io_device_latencies[i].target_usec = deserialize_usec(&target)?;
        }
        "ip-address-allow" => {
            in_addr_prefix_add(
                &mut c.ip_address_allow,
                &in_addr_prefix_from_string_auto(val)?,
            );
        }
        "ip-address-deny" => {
            in_addr_prefix_add(
                &mut c.ip_address_deny,
                &in_addr_prefix_from_string_auto(val)?,
            );
        }
        "ip-address-allow-reduced" => c.ip_address_allow_reduced = parse_boolean(val)?,
        "ip-address-deny-reduced" => c.ip_address_deny_reduced = parse_boolean(val)?,
        "ip-ingress-filter-path" => deserialize_strv(val, &mut c.ip_filters_ingress)?,
        "ip-egress-filter-path" => deserialize_strv(val, &mut c.ip_filters_egress)?,
        "bpf-program" => {
            let [attach_type, path] =
                extract_many_words(&mut Some(val), Some(" "), ExtractFlags::empty())?;
            let (attach_type, path) = (some(attach_type)?, some(path)?);
            cgroup_context_add_bpf_foreign_program(c, safe_atou(&attach_type)?, &path)?;
        }
        "socket-bind-allow" => c.socket_bind_allow.insert(0, socket_bind_item(val)?),
        "socket-bind-deny" => c.socket_bind_deny.insert(0, socket_bind_item(val)?),
        "restrict-network-interfaces" => {
            c.restrict_network_interfaces.insert(val.into());
        }
        "restrict-network-interfaces-is-allow-list" => {
            c.restrict_network_interfaces_is_allow_list = parse_boolean(val)?;
        }
        "bind-iface" => c.bind_network_interface = Some(val.into()),
        _ => {
            let Some(limit_type) = key.strip_prefix("io-device-limit-") else {
                return Ok(false);
            };
            let [path, limit] =
                extract_many_words(&mut Some(val), Some("= "), ExtractFlags::empty())?;
            let (path, limit) = (some(path)?, some(limit)?);
            let t = some(CGroupIoLimitType::from_string(limit_type))?;
            let new = || CGroupIoDeviceLimit {
                path: path.clone(),
                limits: CGROUP_IO_LIMIT_DEFAULTS,
            };
            let i = device_entry(&mut c.io_device_limits, &path, |e| &e.path, new);
            c.io_device_limits[i].limits[t as usize] = safe_atou64(&limit)?;
        }
    }
    Ok(true)
}

fn pressure_watch(val: &str) -> Option<CGroupPressureWatch> {
    CGroupPressureWatch::from_string_with_boolean(val, CGroupPressureWatch::Yes)
}

fn exec_cgroup_context_deserialize(f: &mut &[u8]) -> Result<CGroupContext> {
    let mut c = CGroupContext::default();
    for_each_line(f, "exec-cgroup-context-", |key, val| {
        exec_cgroup_context_deserialize_one(&mut c, key, text(val)?)
    })?;
    Ok(c)
}

fn exec_runtime_serialize(rt: Option<&ExecRuntime>, f: &mut String, fds: &mut FdSet) -> Result {
    let pair = |f: &mut String, fds: &mut FdSet, key, pair: &Option<[OwnedFd; 2]>| match pair {
        Some([a, b]) => serialize_fd_many(f, fds, key, &[a.as_fd(), b.as_fd()]),
        None => Ok(false),
    };

    if let Some(rt) = rt {
        if let Some(shared) = &rt.shared {
            // Empty if there was none in what we deserialized.
            serialize_item(
                f,
                "exec-runtime-id",
                Some(shared.id.as_str()).filter(|id| !id.is_empty()),
            )?;
            serialize_item(f, "exec-runtime-tmp-dir", shared.tmp_dir.as_deref())?;
            serialize_item(f, "exec-runtime-var-tmp-dir", shared.var_tmp_dir.as_deref())?;
            pair(
                f,
                fds,
                "exec-runtime-userns-storage-socket",
                &shared.userns_storage_socket,
            )?;
            pair(
                f,
                fds,
                "exec-runtime-netns-storage-socket",
                &shared.netns_storage_socket,
            )?;
            pair(
                f,
                fds,
                "exec-runtime-ipcns-storage-socket",
                &shared.ipcns_storage_socket,
            )?;
        }
        if let Some(DynamicCreds { user, group }) = &rt.dynamic_creds {
            dynamic_user_serialize_one(user.as_deref(), "exec-runtime-dynamic-creds-user", f, fds)?;
            match (user, group) {
                (Some(user), Some(group)) if Rc::ptr_eq(user, group) => {
                    serialize_bool(f, "exec-runtime-dynamic-creds-group-copy", true)?;
                }
                _ => dynamic_user_serialize_one(
                    group.as_deref(),
                    "exec-runtime-dynamic-creds-group",
                    f,
                    fds,
                )?,
            }
        }
        serialize_item(
            f,
            "exec-runtime-ephemeral-copy",
            rt.ephemeral_copy.as_deref(),
        )?;
        pair(
            f,
            fds,
            "exec-runtime-ephemeral-storage-socket",
            &rt.ephemeral_storage_socket,
        )?;
    }

    f.push('\n');
    Ok(())
}

/// The shared runtime and the dynamic credentials are always there, though possibly empty.
fn exec_runtime_deserialize(f: &mut &[u8], fds: &mut FdSet) -> Result<ExecRuntime> {
    fn pair(fds: &mut FdSet, val: &str, socket: &mut Option<[OwnedFd; 2]>) {
        if let Ok(pair) = deserialize_fd_many(fds, val, 2) {
            *socket = pair.try_into().ok();
        }
    }

    let mut shared = ExecSharedRuntime::new("");
    let mut creds = DynamicCreds {
        user: None,
        group: None,
    };
    let mut rt = ExecRuntime::default();
    for_each_line(f, "exec-runtime-", |key, val| {
        let val = text(val)?;
        match key {
            "id" => shared.id = val.into(),
            "tmp-dir" => shared.tmp_dir = Some(val.into()),
            "var-tmp-dir" => shared.var_tmp_dir = Some(val.into()),
            "userns-storage-socket" => pair(fds, val, &mut shared.userns_storage_socket),
            "netns-storage-socket" => pair(fds, val, &mut shared.netns_storage_socket),
            "ipcns-storage-socket" => pair(fds, val, &mut shared.ipcns_storage_socket),
            "dynamic-creds-user" => {
                if let Some(user) = dynamic_user_deserialize_standalone(val, fds) {
                    creds.user = Some(Rc::new(user));
                }
            }
            "dynamic-creds-group" => {
                if let Some(group) = dynamic_user_deserialize_standalone(val, fds) {
                    creds.group = Some(Rc::new(group));
                }
            }
            "dynamic-creds-group-copy" => {
                if parse_boolean(val)? {
                    creds.group = Some(Rc::clone(some(creds.user.as_ref())?));
                }
            }
            "ephemeral-copy" => rt.ephemeral_copy = Some(val.into()),
            "ephemeral-storage-socket" => pair(fds, val, &mut rt.ephemeral_storage_socket),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    rt.shared = Some(Rc::new(shared));
    rt.dynamic_creds = Some(creds);
    Ok(rt)
}

fn exec_parameters_serialize(
    p: &ExecParameters,
    c: &ExecContext,
    f: &mut String,
    fds: &mut FdSet,
) -> Result {
    let borrow = |fd: Option<RawFd>| {
        fd.filter(|fd| *fd >= 0)
            // SAFETY: the unit or the manager keeps open what is in the parameters. Here it is copied.
            .map(|fd| unsafe { borrow_fd(fd) })
    };
    let many = |list: &[RawFd]| -> Result<Vec<BorrowedFd<'_>>> {
        list.iter()
            .map(|fd| borrow(Some(*fd)).ok_or(Errno::EBADF))
            .collect()
    };

    serialize_item(
        f,
        "exec-parameters-runtime-scope",
        p.runtime_scope.map(RuntimeScope::as_str),
    )?;
    serialize_strv(f, "exec-parameters-environment", &p.environment)?;

    if !p.fds.is_empty() {
        if p.n_socket_fds > 0 {
            serialize_item_format(f, "exec-parameters-n-socket-fds", p.n_socket_fds)?;
        }
        if p.n_stashed_fds > 0 {
            serialize_item_format(f, "exec-parameters-n-stashed-fds", p.n_stashed_fds)?;
        }
        let passed = some(p.fds.get(..p.n_socket_fds + p.n_stashed_fds))?;
        serialize_fd_many(f, fds, "exec-parameters-fds", &many(passed)?)?;
        serialize_strv(f, "exec-parameters-fd-names", &p.fd_names)?;
    }

    if !p.flags.is_empty() {
        serialize_item_format(f, "exec-parameters-flags", p.flags.bits())?;
    }
    serialize_bool_elide(
        f,
        "exec-parameters-selinux-context-net",
        p.selinux_context_net,
    )?;
    serialize_item(f, "exec-parameters-cgroup-path", p.cgroup_path.as_deref())?;
    serialize_item_format(f, "exec-parameters-cgroup-id", p.cgroup_id)?;

    for dt in ExecDirectoryType::ALL {
        // Always, even if it is empty, since the other side expects all elements.
        let key = format!("exec-parameters-prefix-directories-{dt}");
        serialize_item(
            f,
            &key,
            p.prefix[*dt as usize].as_deref().unwrap_or_default(),
        )?;
    }

    serialize_item(
        f,
        "exec-parameters-received-credentials-directory",
        p.received_credentials_directory.as_deref(),
    )?;
    serialize_item(
        f,
        "exec-parameters-received-encrypted-credentials-directory",
        p.received_encrypted_credentials_directory.as_deref(),
    )?;
    serialize_item(
        f,
        "exec-parameters-confirm-spawn",
        p.confirm_spawn.as_deref(),
    )?;
    serialize_bool_elide(
        f,
        "exec-parameters-shall-confirm-spawn",
        p.shall_confirm_spawn,
    )?;
    if p.watchdog_usec > 0 {
        serialize_usec(f, "exec-parameters-watchdog-usec", p.watchdog_usec)?;
    }

    if let Some([Some(a), Some(b), Some(c), Some(d)]) = p.idle_pipe {
        serialize_fd_many(f, fds, "exec-parameters-idle-pipe", &many(&[a, b, c, d])?)?;
    }
    serialize_fd(f, fds, "exec-parameters-stdin-fd", borrow(p.stdin_fd))?;
    serialize_fd(f, fds, "exec-parameters-stdout-fd", borrow(p.stdout_fd))?;
    serialize_fd(f, fds, "exec-parameters-stderr-fd", borrow(p.stderr_fd))?;
    serialize_fd(
        f,
        fds,
        "exec-parameters-root-directory-fd",
        borrow(p.root_directory_fd),
    )?;
    serialize_fd(f, fds, "exec-parameters-exec-fd", borrow(p.exec_fd))?;
    serialize_fd(
        f,
        fds,
        "exec-parameters-handoff-timestamp-fd",
        borrow(p.handoff_timestamp_fd),
    )?;
    serialize_fd(
        f,
        fds,
        "exec-parameters-pidref-transport-fd",
        borrow(p.pidref_transport_fd),
    )?;
    if exec_context_restrict_filesystems_set(c) {
        serialize_fd(
            f,
            fds,
            "exec-parameters-bpf-outer-map-fd",
            borrow(p.bpf_restrict_fs_map_fd),
        )?;
    }

    serialize_item(
        f,
        "exec-parameters-notify-socket",
        p.notify_socket.as_deref(),
    )?;
    for file in &p.open_files {
        serialize_item(
            f,
            "exec-parameters-open-file",
            open_file_to_string(file)?.as_str(),
        )?;
    }
    serialize_item(
        f,
        "exec-parameters-fallback-smack-process-label",
        p.fallback_smack_process_label.as_deref(),
    )?;
    serialize_fd(
        f,
        fds,
        "exec-parameters-user-lookup-fd",
        borrow(p.user_lookup_fd),
    )?;
    serialize_strv(f, "exec-parameters-files-env", &p.files_env)?;
    serialize_item(f, "exec-parameters-unit-id", p.unit_id.as_deref())?;
    serialize_item_format(f, "exec-parameters-invocation-id-string", p.invocation_id)?;
    serialize_bool_elide(f, "exec-parameters-debug-invocation", p.debug_invocation)?;

    f.push('\n');
    Ok(())
}

/// The parameters own the descriptors, see [`crate::execute::exec_params_deep_clear`].
fn exec_parameters_deserialize(f: &mut &[u8], fds: &mut FdSet) -> Result<ExecParameters> {
    /// Something that is not a descriptor is ignored.
    fn fd(fds: &mut FdSet, val: &str, slot: &mut Option<RawFd>) {
        if let Ok(fd) = deserialize_fd(fds, val)
            && let Some(old) = slot.replace(fd.into_raw_fd())
        {
            // SAFETY: the parameters owned it.
            unsafe { safe_close(old) };
        }
    }

    let nr_open = read_nr_open().max(NR_OPEN_MINIMUM) as usize;
    let mut p = ExecParameters::default();
    // Too many descriptors means that someone is playing games with us.
    let count = |p: &ExecParameters, val: &str| {
        let n = if p.fds.is_empty() {
            safe_atozu(val)?
        } else {
            return Err(Errno::EINVAL);
        };
        if n > nr_open {
            Err(Errno::EINVAL)
        } else {
            Ok(n)
        }
    };

    for_each_line(f, "exec-parameters-", |key, val| {
        let val = text(val)?;
        match key {
            "runtime-scope" => p.runtime_scope = Some(some(RuntimeScope::from_string(val))?),
            "environment" => deserialize_strv(val, &mut p.environment)?,
            "n-socket-fds" => p.n_socket_fds = count(&p, val)?,
            "n-stashed-fds" => p.n_stashed_fds = count(&p, val)?,
            "fds" => {
                let n = p.n_socket_fds + p.n_stashed_fds;
                if n == 0 {
                    return Err(sd_basic::log_full_synthetic!(
                        LOG_WARNING,
                        Errno::EINVAL,
                        "Got exec-parameters-fds= without \
                         prior exec-parameters-n-socket-fds= or exec-parameters-n-stashed-fds="
                    ));
                }
                if n > nr_open || !p.fds.is_empty() {
                    return Err(Errno::EINVAL);
                }
                p.fds = match deserialize_fd_many(fds, val, n) {
                    Ok(list) => list.into_iter().map(IntoRawFd::into_raw_fd).collect(),
                    Err(_) => vec![-libc::EBADF; n],
                };
            }
            "fd-names" => deserialize_strv(val, &mut p.fd_names)?,
            "flags" => p.flags = ExecFlags::from_bits_retain(safe_atou(val)?),
            "selinux-context-net" => p.selinux_context_net = parse_boolean(val)?,
            "cgroup-path" => p.cgroup_path = Some(val.into()),
            "cgroup-id" => p.cgroup_id = safe_atou64(val)?,
            "received-credentials-directory" => p.received_credentials_directory = Some(val.into()),
            "received-encrypted-credentials-directory" => {
                p.received_encrypted_credentials_directory = Some(val.into());
            }
            "confirm-spawn" => p.confirm_spawn = Some(val.into()),
            "shall-confirm-spawn" => p.shall_confirm_spawn = parse_boolean(val)?,
            "watchdog-usec" => p.watchdog_usec = deserialize_usec(val)?,
            "idle-pipe" => {
                if p.idle_pipe.is_some() {
                    return Err(Errno::EINVAL);
                }
                p.idle_pipe = Some([None; 4]);
                if let Ok(list) = deserialize_fd_many(fds, val, 4) {
                    let mut list = list.into_iter().map(IntoRawFd::into_raw_fd);
                    p.idle_pipe = Some(std::array::from_fn(|_| list.next()));
                }
            }
            "stdin-fd" => fd(fds, val, &mut p.stdin_fd),
            "stdout-fd" => fd(fds, val, &mut p.stdout_fd),
            "stderr-fd" => fd(fds, val, &mut p.stderr_fd),
            "root-directory-fd" => fd(fds, val, &mut p.root_directory_fd),
            "exec-fd" => fd(fds, val, &mut p.exec_fd),
            "handoff-timestamp-fd" => fd(fds, val, &mut p.handoff_timestamp_fd),
            "pidref-transport-fd" => fd(fds, val, &mut p.pidref_transport_fd),
            "bpf-outer-map-fd" => fd(fds, val, &mut p.bpf_restrict_fs_map_fd),
            "notify-socket" => p.notify_socket = Some(val.into()),
            "open-file" => p.open_files.push(open_file_parse(val)?),
            "fallback-smack-process-label" => p.fallback_smack_process_label = Some(val.into()),
            "user-lookup-fd" => fd(fds, val, &mut p.user_lookup_fd),
            "files-env" => deserialize_strv(val, &mut p.files_env)?,
            "unit-id" => p.unit_id = Some(val.into()),
            "invocation-id-string" => {
                if val.len() > 32 {
                    return Err(Errno::EINVAL);
                }
                p.invocation_id = sd_id128_from_string(val)?;
            }
            "debug-invocation" => p.debug_invocation = parse_boolean(val)?,
            _ => {
                let Some(dt) = key.strip_prefix("prefix-directories-") else {
                    return Ok(false);
                };
                let prefix = extract_first_word(&mut Some(val), Some("= "), ExtractFlags::empty())?;
                p.prefix[some(ExecDirectoryType::from_string(dt))? as usize] =
                    prefix.filter(|s| !s.is_empty());
            }
        }
        Ok(true)
    })?;

    if p.n_socket_fds + p.n_stashed_fds > 0 && p.fds.is_empty() {
        return Err(Errno::EINVAL);
    }
    Ok(p)
}

/// Appends ` designator:options` for each partition that has options.
fn serialize_mount_options(mount_options: Option<&MountOptions>, s: &mut String) {
    for (designator, options) in mount_options
        .iter()
        .flat_map(|o| o.iter())
        .filter(|(_, o)| !o.is_empty())
    {
        *s += &format!(" {designator}:{}", shell_escape(options, ":"));
    }
}

fn deserialize_mount_options(s: Option<&str>) -> Result<Option<MountOptions>> {
    let mut options: Option<MountOptions> = None;
    let mut s = s;
    while let Some(word) = extract_first_word(&mut s, None, ExtractFlags::empty())? {
        let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNESCAPE_SEPARATORS;
        let [partition, mount_options] = extract_many_words(&mut Some(&word), Some(":"), flags)?;
        let Some(partition) = partition else { continue };
        let Some(mount_options) = mount_options else {
            log_warning!("Failed to parse mount options entry '{word}', ignoring.");
            continue;
        };
        let Some(designator) = PartitionDesignator::from_string(&partition) else {
            log_full_errno_field!(
                LOG_WARNING,
                Errno::EINVAL,
                "Unknown partition designator '{partition}' in exec-context-root-image-options= entry, ignoring."
            );
            continue;
        };
        options
            .get_or_insert_default()
            .set(designator, Some(mount_options));
    }
    Ok(options)
}

fn serialize_image_policy(f: &mut String, key: &str, p: Option<&ImagePolicy>) -> Result<bool> {
    let Some(p) = p else { return Ok(false) };
    serialize_item(f, key, image_policy_to_string(Some(p), false).as_str())
}

/// `out` gets bytes, not text, for the sake of LogExtraFields=.
#[expect(
    clippy::too_many_lines,
    reason = "one item for each setting, mirrors exec_context_serialize(), which is longer"
)]
fn exec_context_serialize(c: &ExecContext, out: &mut Vec<u8>) -> Result {
    let mut text = String::new();
    let f = &mut text;

    serialize_strv(f, "exec-context-environment", &c.environment)?;
    serialize_strv(f, "exec-context-environment-files", &c.environment_files)?;
    serialize_strv(f, "exec-context-pass-environment", &c.pass_environment)?;
    serialize_strv(f, "exec-context-unset-environment", &c.unset_environment)?;
    serialize_item_escaped(
        f,
        "exec-context-working-directory",
        c.working_directory.as_deref(),
    )?;
    serialize_bool_elide(
        f,
        "exec-context-working-directory-missing-ok",
        c.working_directory_missing_ok,
    )?;
    serialize_bool_elide(
        f,
        "exec-context-working-directory-home",
        c.working_directory_home,
    )?;
    serialize_item_escaped(
        f,
        "exec-context-root-directory",
        c.root_directory.as_deref(),
    )?;
    serialize_item_escaped(f, "exec-context-root-image", c.root_image.as_deref())?;
    if c.root_image_options.is_some() {
        let mut options = String::new();
        serialize_mount_options(c.root_image_options.as_deref(), &mut options);
        serialize_item(
            f,
            "exec-context-root-image-options",
            Some(options.as_str()).filter(|o| !o.is_empty()),
        )?;
    }
    serialize_item(f, "exec-context-root-verity", c.root_verity.as_deref())?;
    serialize_item(
        f,
        "exec-context-root-hash-path",
        c.root_hash_path.as_deref(),
    )?;
    serialize_item(
        f,
        "exec-context-root-hash-sig-path",
        c.root_hash_sig_path.as_deref(),
    )?;
    serialize_item_hexmem(f, "exec-context-root-hash", &c.root_hash)?;
    serialize_item_base64mem(f, "exec-context-root-hash-sig", &c.root_hash_sig)?;
    serialize_bool_elide(f, "exec-context-root-ephemeral", c.root_ephemeral)?;
    serialize_item_escaped(f, "exec-context-root-mstack", c.root_mstack.as_deref())?;
    serialize_item_format(f, "exec-context-umask", format_args!("{:04o}", c.umask))?;
    serialize_bool_elide(f, "exec-context-non-blocking", c.non_blocking)?;
    serialize_item_tristate(f, "exec-context-private-mounts", c.private_mounts)?;
    serialize_item_tristate(f, "exec-context-mount-api-vfs", c.mount_apivfs)?;
    serialize_item_tristate(f, "exec-context-bind-log-sockets", c.bind_log_sockets)?;
    serialize_item_tristate(f, "exec-context-memory-ksm", c.memory_ksm)?;
    serialize_item(f, "exec-context-memory-thp", c.memory_thp.as_str())?;
    serialize_item(f, "exec-context-private-tmp", c.private_tmp.as_str())?;
    // A unit that failed to load never goes through unit_patch_contexts(), but can be stopped.
    let Some(private_var_tmp) = c.private_var_tmp else {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::EINVAL,
            "PrivateVarTmp= is not set up, unit was not fully loaded, refusing."
        ));
    };
    serialize_item(f, "exec-context-private-var-tmp", private_var_tmp.as_str())?;
    serialize_bool_elide(f, "exec-context-private-devices", c.private_devices)?;
    serialize_bool_elide(
        f,
        "exec-context-protect-kernel-tunables",
        c.protect_kernel_tunables,
    )?;
    serialize_bool_elide(
        f,
        "exec-context-protect-kernel-modules",
        c.protect_kernel_modules,
    )?;
    serialize_bool_elide(f, "exec-context-protect-kernel-logs", c.protect_kernel_logs)?;
    serialize_bool_elide(f, "exec-context-protect-clock", c.protect_clock)?;
    serialize_item(
        f,
        "exec-context-protect-control-groups",
        c.protect_control_groups.as_str(),
    )?;
    serialize_bool_elide(f, "exec-context-private-network", c.private_network)?;
    serialize_item(f, "exec-context-private-users", c.private_users.as_str())?;
    serialize_bool_elide(f, "exec-context-private-ipc", c.private_ipc)?;
    serialize_item(f, "exec-context-private-pids", c.private_pids.as_str())?;
    serialize_bool_elide(f, "exec-context-remove-ipc", c.remove_ipc)?;
    serialize_item(f, "exec-context-protect-home", c.protect_home.as_str())?;
    serialize_item(f, "exec-context-protect-system", c.protect_system.as_str())?;
    serialize_bool_elide(f, "exec-context-same-pgrp", c.same_pgrp)?;
    serialize_bool(f, "exec-context-ignore-sigpipe", c.ignore_sigpipe)?;
    serialize_bool_elide(
        f,
        "exec-context-memory-deny-write-execute",
        c.memory_deny_write_execute,
    )?;
    serialize_bool_elide(f, "exec-context-restrict-realtime", c.restrict_realtime)?;
    serialize_bool_elide(f, "exec-context-restrict-suid-sgid", c.restrict_suid_sgid)?;
    serialize_item(f, "exec-context-keyring-mode", c.keyring_mode.as_str())?;
    serialize_item(
        f,
        "exec-context-protect-hostname",
        c.protect_hostname.as_str(),
    )?;
    serialize_item(
        f,
        "exec-context-private-hostname",
        c.private_hostname.as_deref(),
    )?;
    serialize_item(f, "exec-context-protect-proc", c.protect_proc.as_str())?;
    serialize_item(f, "exec-context-proc-subset", c.proc_subset.as_str())?;
    serialize_item(f, "exec-context-private-bpf", c.private_bpf.as_str())?;
    for (key, mask) in [
        (
            "exec-context-bpf-delegate-commands",
            c.bpf_delegate_commands,
        ),
        ("exec-context-bpf-delegate-maps", c.bpf_delegate_maps),
        (
            "exec-context-bpf-delegate-programs",
            c.bpf_delegate_programs,
        ),
        (
            "exec-context-bpf-delegate-attachments",
            c.bpf_delegate_attachments,
        ),
    ] {
        if mask != 0 {
            serialize_item_format(f, key, format_args!("{mask:#x}"))?;
        }
    }
    serialize_item(
        f,
        "exec-context-runtime-directory-preserve-mode",
        c.runtime_directory_preserve_mode.as_str(),
    )?;

    for dt in ExecDirectoryType::ALL {
        let d = &c.directories[*dt as usize];
        let mut value = format!("{:04o}", d.mode);
        for i in &d.items {
            let only_create = yes_no(i.flags.contains(ExecDirectoryFlags::ONLY_CREATE));
            let read_only = yes_no(i.flags.contains(ExecDirectoryFlags::READ_ONLY));
            value += &format!(" \"{}:{only_create}:{read_only}", xescape(&i.path, ":\""));
            for link in &i.symlinks {
                value += &format!(":{}", xescape(link, ":\""));
            }
            value += "\"";
        }
        serialize_item(f, &format!("exec-context-directories-{dt}"), value.as_str())?;

        let quota = &d.exec_quota;
        if quota.quota_enforce {
            let value = format_args!("{} {}", quota.quota_absolute, quota.quota_scale);
            serialize_item_format(f, &format!("exec-context-quota-directories-{dt}"), value)?;
        } else if quota.quota_accounting {
            serialize_bool(
                f,
                &format!("exec-context-quota-accounting-directories-{dt}"),
                true,
            )?;
        }
    }

    serialize_usec(f, "exec-context-timeout-clean-usec", c.timeout_clean_usec)?;
    if c.nice_set {
        serialize_item_format(f, "exec-context-nice", c.nice)?;
    }
    if c.oom_score_adjust_set {
        serialize_item_format(f, "exec-context-oom-score-adjust", c.oom_score_adjust)?;
    }
    if c.coredump_filter_set {
        serialize_item_format(
            f,
            "exec-context-coredump-filter",
            format_args!("{:x}", c.coredump_filter),
        )?;
    }
    for (i, limit) in c.rlimit.iter().enumerate() {
        if let Some(limit) = limit {
            let key = format!(
                "exec-context-limit-{}",
                rlimit_to_string(i as u32).unwrap_or_default()
            );
            serialize_item(f, &key, rlimit_format(limit).as_str())?;
        }
    }
    if c.ioprio_is_set {
        serialize_item_format(f, "exec-context-ioprio", c.ioprio)?;
    }
    if c.cpu_sched_set {
        let policy = sched_policy_to_string_alloc(c.cpu_sched_policy)?;
        serialize_item(f, "exec-context-cpu-scheduling-policy", policy.as_str())?;
        serialize_item_format(
            f,
            "exec-context-cpu-scheduling-priority",
            c.cpu_sched_priority,
        )?;
        serialize_bool_elide(
            f,
            "exec-context-cpu-scheduling-reset-on-fork",
            c.cpu_sched_reset_on_fork,
        )?;
    }
    if c.cpu_set.is_set() {
        serialize_item(
            f,
            "exec-context-cpu-affinity",
            cpu_set_to_range_string(&c.cpu_set).as_str(),
        )?;
    }
    if numa_policy_get_type(&c.numa_policy).is_some() {
        serialize_item(
            f,
            "exec-context-numa-mask",
            cpu_set_to_range_string(&c.numa_policy.nodes).as_str(),
        )?;
        let policy_type = c.numa_policy.policy_type.map_or(-1, |t| t as i32);
        serialize_item_format(f, "exec-context-numa-policy", policy_type)?;
    }
    serialize_bool_elide(
        f,
        "exec-context-cpu-affinity-from-numa",
        c.cpu_affinity_from_numa,
    )?;
    if c.timer_slack_nsec != NSEC_INFINITY {
        serialize_item_format(f, "exec-context-timer-slack-nsec", c.timer_slack_nsec)?;
    }

    serialize_bool_elide(
        f,
        "exec-context-root-directory-as-fd",
        c.root_directory_as_fd,
    )?;
    serialize_item(f, "exec-context-std-input", c.std_input.as_str())?;
    serialize_item(f, "exec-context-std-output", c.std_output.as_str())?;
    serialize_item(f, "exec-context-std-error", c.std_error.as_str())?;
    serialize_bool_elide(f, "exec-context-stdio-as-fds", c.stdio_as_fds)?;
    match c.std_input {
        ExecInput::NamedFd => {
            serialize_item(
                f,
                "exec-context-std-input-fd-name",
                c.stdio_fdname[0].as_deref(),
            )?;
        }
        ExecInput::File => {
            serialize_item_escaped(f, "exec-context-std-input-file", c.stdio_file[0].as_deref())?;
        }
        ExecInput::Data => {
            serialize_item_base64mem(f, "exec-context-std-input-data", &c.stdin_data)?;
        }
        _ => {}
    }
    for (output, i, fd_name, file) in [
        (
            c.std_output,
            1,
            "exec-context-std-output-fd-name",
            "exec-context-std-output-file",
        ),
        (
            c.std_error,
            2,
            "exec-context-std-error-fd-name",
            "exec-context-std-error-file",
        ),
    ] {
        match output {
            ExecOutput::NamedFd => serialize_item(f, fd_name, c.stdio_fdname[i].as_deref())?,
            ExecOutput::File | ExecOutput::FileAppend | ExecOutput::FileTruncate => {
                serialize_item_escaped(f, file, c.stdio_file[i].as_deref())?
            }
            _ => false,
        };
    }
    serialize_item(f, "exec-context-tty-path", c.tty_path.as_deref())?;
    serialize_bool_elide(f, "exec-context-tty-reset", c.tty_reset)?;
    serialize_bool_elide(f, "exec-context-tty-vhangup", c.tty_vhangup)?;
    serialize_bool_elide(f, "exec-context-tty-vt-disallocate", c.tty_vt_disallocate)?;
    serialize_item_format(f, "exec-context-tty-rows", c.tty_rows)?;
    serialize_item_format(f, "exec-context-tty-columns", c.tty_cols)?;

    serialize_item_format(f, "exec-context-syslog-priority", c.syslog_priority)?;
    serialize_bool(f, "exec-context-syslog-level-prefix", c.syslog_level_prefix)?;
    serialize_item(
        f,
        "exec-context-syslog-identifier",
        c.syslog_identifier.as_deref(),
    )?;
    serialize_item_format(
        f,
        "exec-context-log-level-max",
        c.log_level_max.unwrap_or(-1),
    )?;
    if c.log_ratelimit.interval > 0 {
        serialize_usec(
            f,
            "exec-context-log-ratelimit-interval-usec",
            c.log_ratelimit.interval,
        )?;
    }
    if c.log_ratelimit.burst > 0 {
        serialize_item_format(f, "exec-context-log-ratelimit-burst", c.log_ratelimit.burst)?;
    }
    serialize_string_set(
        f,
        "exec-context-log-filter-allowed-patterns",
        &c.log_filter_allowed_patterns,
    )?;
    serialize_string_set(
        f,
        "exec-context-log-filter-denied-patterns",
        &c.log_filter_denied_patterns,
    )?;
    out.append(&mut std::mem::take(f).into_bytes());
    for field in &c.log_extra_fields {
        const KEY: &[u8] = b"exec-context-log-extra-fields=";
        if KEY.len() + field.len() + 1 > LONG_LINE_MAX {
            log_warning!(
                "Attempted to serialize overly long item 'exec-context-log-extra-fields', refusing."
            );
            return Err(Errno::EINVAL);
        }
        out.extend_from_slice(KEY);
        out.extend_from_slice(field);
        out.push(b'\n');
    }
    serialize_item(f, "exec-context-log-namespace", c.log_namespace.as_deref())?;

    if c.secure_bits != 0 {
        serialize_item_format(f, "exec-context-secure-bits", c.secure_bits)?;
    }
    if c.capability_bounding_set != CAP_MASK_UNSET {
        serialize_item_format(
            f,
            "exec-context-capability-bounding-set",
            c.capability_bounding_set,
        )?;
    }
    if c.capability_ambient_set != 0 {
        serialize_item_format(
            f,
            "exec-context-capability-ambient-set",
            c.capability_ambient_set,
        )?;
    }
    serialize_item(f, "exec-context-user", c.user.as_deref())?;
    serialize_item(f, "exec-context-group", c.group.as_deref())?;
    serialize_bool_elide(f, "exec-context-dynamic-user", c.dynamic_user)?;
    serialize_strv(
        f,
        "exec-context-supplementary-groups",
        &c.supplementary_groups,
    )?;
    serialize_item_tristate(
        f,
        "exec-context-set-login-environment",
        c.set_login_environment,
    )?;
    serialize_item(f, "exec-context-pam-name", c.pam_name.as_deref())?;

    serialize_strv(f, "exec-context-read-write-paths", &c.read_write_paths)?;
    serialize_strv(f, "exec-context-read-only-paths", &c.read_only_paths)?;
    serialize_strv(f, "exec-context-inaccessible-paths", &c.inaccessible_paths)?;
    serialize_strv(f, "exec-context-exec-paths", &c.exec_paths)?;
    serialize_strv(f, "exec-context-no-exec-paths", &c.no_exec_paths)?;
    serialize_strv(f, "exec-context-exec-search-path", &c.exec_search_path)?;
    serialize_item_format(
        f,
        "exec-context-mount-propagation-flag",
        c.mount_propagation_flag,
    )?;
    for mount in &c.bind_mounts {
        let key = if mount.read_only {
            "exec-context-bind-read-only-path"
        } else {
            "exec-context-bind-path"
        };
        let value = format_args!(
            "\"{}{}:{}:{}\"",
            if mount.ignore_enoent { "-" } else { "" },
            shell_escape(&mount.source, ":\""),
            shell_escape(&mount.destination, ":\""),
            if mount.recursive { "rbind" } else { "norbind" }
        )
        .to_string();
        serialize_item(f, key, value.as_str())?;
    }
    for tmpfs in &c.temporary_filesystems {
        let mut value = tmpfs.path.clone();
        if let Some(options) = tmpfs.options.as_deref().filter(|o| !o.is_empty()) {
            value += ":";
            value += &shell_escape(options, ":");
        }
        serialize_item(f, "exec-context-temporary-filesystems", value.as_str())?;
    }

    serialize_item(f, "exec-context-utmp-id", c.utmp_id.as_deref())?;
    serialize_item(f, "exec-context-utmp-mode", c.utmp_mode.as_str())?;
    serialize_bool_elide(f, "exec-context-no-new-privileges", c.no_new_privileges)?;
    for (key, ignore, label) in [
        (
            "exec-context-selinux-context",
            c.selinux_context_ignore,
            &c.selinux_context,
        ),
        (
            "exec-context-apparmor-profile",
            c.apparmor_profile_ignore,
            &c.apparmor_profile,
        ),
        (
            "exec-context-smack-process-label",
            c.smack_process_label_ignore,
            &c.smack_process_label,
        ),
    ] {
        if let Some(label) = label {
            serialize_item_format(
                f,
                key,
                format_args!("{}{label}", if ignore { "-" } else { "" }),
            )?;
        }
    }
    if c.personality != PERSONALITY_INVALID {
        serialize_item(
            f,
            "exec-context-personality",
            personality_to_string(c.personality),
        )?;
    }
    serialize_bool_elide(f, "exec-context-lock-personality", c.lock_personality)?;

    for (id, errno_num) in &c.syscall_filter {
        serialize_item_format(
            f,
            "exec-context-syscall-filter",
            format_args!("{id} {errno_num}"),
        )?;
    }
    for id in &c.syscall_archs {
        serialize_item_format(f, "exec-context-syscall-archs", id)?;
    }
    if c.syscall_errno > 0 {
        serialize_item_format(f, "exec-context-syscall-errno", c.syscall_errno)?;
    }
    serialize_bool_elide(f, "exec-context-syscall-allow-list", c.syscall_allow_list)?;
    for (id, errno_num) in &c.syscall_log {
        serialize_item_format(
            f,
            "exec-context-syscall-log",
            format_args!("{id} {errno_num}"),
        )?;
    }
    serialize_bool_elide(
        f,
        "exec-context-syscall-log-allow-list",
        c.syscall_log_allow_list,
    )?;
    if c.restrict_namespaces != NAMESPACE_FLAGS_INITIAL {
        serialize_item_format(f, "exec-context-restrict-namespaces", c.restrict_namespaces)?;
    }
    if c.delegate_namespaces != NAMESPACE_FLAGS_INITIAL {
        serialize_item_format(f, "exec-context-delegate-namespaces", c.delegate_namespaces)?;
    }
    serialize_string_set(
        f,
        "exec-context-restrict-filesystems",
        &c.restrict_filesystems,
    )?;
    serialize_bool_elide(
        f,
        "exec-context-restrict-filesystems-allow-list",
        c.restrict_filesystems_allow_list,
    )?;
    for af in c
        .address_families
        .iter()
        .filter(|af| (1..af_max()).contains(*af))
    {
        serialize_item_format(f, "exec-context-address-families", af)?;
    }
    serialize_bool_elide(
        f,
        "exec-context-address-families-allow-list",
        c.address_families_allow_list,
    )?;

    serialize_item(
        f,
        "exec-context-user-namespace-path",
        c.user_namespace_path.as_deref(),
    )?;
    serialize_item(
        f,
        "exec-context-network-namespace-path",
        c.network_namespace_path.as_deref(),
    )?;
    serialize_item(
        f,
        "exec-context-ipc-namespace-path",
        c.ipc_namespace_path.as_deref(),
    )?;
    for mount in &c.mount_images {
        let mut value = format!(
            "{}{} {}",
            if mount.ignore_enoent { "-" } else { "" },
            shell_escape(&mount.source, WHITESPACE),
            shell_escape(mount.destination.as_deref().unwrap_or_default(), WHITESPACE)
        );
        serialize_mount_options(mount.mount_options.as_ref(), &mut value);
        serialize_item(f, "exec-context-mount-image", value.as_str())?;
    }
    for mount in &c.extension_images {
        let source = shell_escape(&mount.source, &format!(":{WHITESPACE}"));
        let mut value = format!("{}{source}", if mount.ignore_enoent { "-" } else { "" });
        serialize_mount_options(mount.mount_options.as_ref(), &mut value);
        serialize_item(f, "exec-context-extension-image", value.as_str())?;
    }
    serialize_strv(
        f,
        "exec-context-extension-directories",
        &c.extension_directories,
    )?;

    for sc in c.set_credentials.values() {
        let value =
            format_args!("{} {} {}", sc.id, base64mem(&sc.data), yes_no(sc.encrypted)).to_string();
        serialize_item(f, "exec-context-set-credentials", value.as_str())?;
    }
    for lc in c.load_credentials.values() {
        let value = format_args!("{} {} {}", lc.id, lc.path, yes_no(lc.encrypted)).to_string();
        serialize_item(f, "exec-context-load-credentials", value.as_str())?;
    }
    for ic in &c.import_credentials {
        let rename = ic
            .rename
            .as_ref()
            .map(|r| format!(" {r}"))
            .unwrap_or_default();
        serialize_item_format(
            f,
            "exec-context-import-credentials",
            format_args!("{}{rename}", ic.glob),
        )?;
    }

    serialize_image_policy(
        f,
        "exec-context-root-image-policy",
        c.root_image_policy.as_ref(),
    )?;
    serialize_image_policy(
        f,
        "exec-context-mount-image-policy",
        c.mount_image_policy.as_ref(),
    )?;
    serialize_image_policy(
        f,
        "exec-context-extension-image-policy",
        c.extension_image_policy.as_ref(),
    )?;

    f.push('\n');
    out.append(&mut text.into_bytes());
    Ok(())
}

fn exec_context_deserialize_bind_mount(
    c: &mut ExecContext,
    value: &str,
    read_only: bool,
) -> Result {
    let mut have_entry = false;
    let mut p = Some(value);
    let flags = ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE;
    while let Some(tuple) = extract_first_word(&mut p, None, flags)? {
        have_entry = true;
        let flags = ExtractFlags::CUNESCAPE
            | ExtractFlags::UNESCAPE_SEPARATORS
            | ExtractFlags::DONT_COALESCE_SEPARATORS;
        let [source, destination, options, extra] =
            extract_many_words(&mut Some(&tuple), Some(":"), flags)?;
        let (Some(source), None) = (source, extra) else {
            continue;
        };

        let ignore_enoent = source.starts_with('-');
        let source = source.strip_prefix('-').map_or(source.clone(), Into::into);
        let destination = match destination {
            Some(d) if d.is_empty() => continue,
            Some(d) => d,
            None => source.clone(),
        };
        let recursive = match options.as_deref() {
            None | Some("" | "rbind") => true,
            Some("norbind") => false,
            Some(_) => continue,
        };
        c.bind_mounts.push(BindMount {
            source,
            destination,
            read_only,
            recursive,
            ignore_enoent,
            ..Default::default()
        });
    }
    if have_entry {
        Ok(())
    } else {
        Err(Errno::EINVAL)
    }
}

fn exec_context_deserialize_directories(
    c: &mut ExecContext,
    dt: ExecDirectoryType,
    value: &str,
) -> Result {
    let d = &mut c.directories[dt as usize];
    let mut val = Some(value);
    let mode = some(extract_first_word(
        &mut val,
        Some("= "),
        ExtractFlags::empty(),
    )?)?;
    d.mode = parse_mode(&mode)?;

    let flags = ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE;
    while let Some(tuple) = extract_first_word(&mut val, Some(WHITESPACE), flags)? {
        let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNESCAPE_SEPARATORS;
        let mut p = Some(tuple.as_str());
        let [path, only_create, read_only] = extract_many_words(&mut p, Some(":"), flags)?;
        let (Some(path), Some(only_create)) = (path, only_create) else {
            continue;
        };

        let mut directory_flags = ExecDirectoryFlags::empty();
        directory_flags.set(
            ExecDirectoryFlags::ONLY_CREATE,
            parse_boolean(&only_create)?,
        );
        directory_flags.set(
            ExecDirectoryFlags::READ_ONLY,
            parse_boolean(&some(read_only)?)?,
        );
        exec_directory_add(d, &path, None, directory_flags)?;

        while let Some(link) = extract_first_word(&mut p, Some(":"), flags)? {
            some(d.items.last_mut())?.symlinks.push(link);
        }
    }
    Ok(())
}

fn syscall_entry(val: &str, separators: Option<&str>) -> Result<Option<(i32, i32)>> {
    let [id, errno_num] = extract_many_words(&mut Some(val), separators, ExtractFlags::empty())?;
    let (Some(id), Some(errno_num)) = (id, errno_num) else {
        return Ok(None);
    };
    Ok(Some((safe_atoi(&id)?, safe_atoi(&errno_num)?)))
}

fn deserialize_label(val: &str, ignore: &mut bool, label: &mut Option<String>) {
    *ignore = val.starts_with('-');
    *label = Some(val.strip_prefix('-').unwrap_or(val).into());
}

fn image_policy_once(val: &str, policy: &mut Option<ImagePolicy>) -> Result {
    if policy.is_some() {
        return Err(Errno::EINVAL);
    }
    *policy = Some(image_policy_from_string(val, false)?);
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "one arm for each setting, exec_context_deserialize() has three times as many lines"
)]
fn exec_context_deserialize_one(c: &mut ExecContext, key: &str, val: &str) -> Result<bool> {
    let unescape = |val| cunescape(val, UnescapeFlags::empty()).map(Some);
    match key {
        "environment" => deserialize_strv(val, &mut c.environment)?,
        "environment-files" => deserialize_strv(val, &mut c.environment_files)?,
        "pass-environment" => deserialize_strv(val, &mut c.pass_environment)?,
        "unset-environment" => deserialize_strv(val, &mut c.unset_environment)?,
        "working-directory" => c.working_directory = unescape(val)?,
        "working-directory-missing-ok" => c.working_directory_missing_ok = parse_boolean(val)?,
        "working-directory-home" => c.working_directory_home = parse_boolean(val)?,
        "root-directory" => c.root_directory = unescape(val)?,
        "root-image" => c.root_image = unescape(val)?,
        "root-image-options" => {
            c.root_image_options = deserialize_mount_options(Some(val))?.map(Box::new)
        }
        "root-verity" => c.root_verity = Some(val.into()),
        "root-hash-path" => c.root_hash_path = Some(val.into()),
        "root-hash-sig-path" => c.root_hash_sig_path = Some(val.into()),
        "root-hash" => c.root_hash = unhexmem(val)?,
        "root-hash-sig" => c.root_hash_sig = unbase64mem(val)?,
        "root-ephemeral" => c.root_ephemeral = parse_boolean(val)?,
        "root-mstack" => c.root_mstack = unescape(val)?,
        "umask" => c.umask = parse_mode(val)?,
        "non-blocking" | "private-non-blocking" => c.non_blocking = parse_boolean(val)?,
        "private-mounts" => c.private_mounts = parse_tristate_number(val)?,
        "mount-api-vfs" => c.mount_apivfs = parse_tristate_number(val)?,
        "bind-log-sockets" => c.bind_log_sockets = parse_tristate_number(val)?,
        "memory-ksm" => c.memory_ksm = parse_tristate_number(val)?,
        "memory-thp" => c.memory_thp = some(ExecMemoryThp::from_string(val))?,
        "private-tmp" => {
            c.private_tmp = some(PrivateTmp::from_string_with_boolean(
                val,
                PrivateTmp::Connected,
            ))?;
        }
        "private-var-tmp" => {
            c.private_var_tmp = Some(some(PrivateTmp::from_string_with_boolean(
                val,
                PrivateTmp::Connected,
            ))?);
        }
        "private-devices" => c.private_devices = parse_boolean(val)?,
        "protect-kernel-tunables" => c.protect_kernel_tunables = parse_boolean(val)?,
        "protect-kernel-modules" => c.protect_kernel_modules = parse_boolean(val)?,
        "protect-kernel-logs" => c.protect_kernel_logs = parse_boolean(val)?,
        "protect-clock" => c.protect_clock = parse_boolean(val)?,
        "protect-control-groups" => {
            let yes = ProtectControlGroups::Yes;
            c.protect_control_groups =
                some(ProtectControlGroups::from_string_with_boolean(val, yes))?;
        }
        "private-network" => c.private_network = parse_boolean(val)?,
        "private-users" => {
            c.private_users = some(PrivateUsers::from_string_with_boolean(
                val,
                PrivateUsers::OnlySelf,
            ))?;
        }
        "private-ipc" => c.private_ipc = parse_boolean(val)?,
        "private-pids" => {
            c.private_pids = some(PrivatePIDs::from_string_with_boolean(val, PrivatePIDs::Yes))?;
        }
        "remove-ipc" => c.remove_ipc = parse_boolean(val)?,
        "protect-home" => {
            c.protect_home = some(ProtectHome::from_string_with_boolean(val, ProtectHome::Yes))?;
        }
        "protect-system" => {
            c.protect_system = some(ProtectSystem::from_string_with_boolean(
                val,
                ProtectSystem::Yes,
            ))?;
        }
        "same-pgrp" => c.same_pgrp = parse_boolean(val)?,
        "ignore-sigpipe" => c.ignore_sigpipe = parse_boolean(val)?,
        "memory-deny-write-execute" => c.memory_deny_write_execute = parse_boolean(val)?,
        "restrict-realtime" => c.restrict_realtime = parse_boolean(val)?,
        "restrict-suid-sgid" => c.restrict_suid_sgid = parse_boolean(val)?,
        "keyring-mode" => c.keyring_mode = some(ExecKeyringMode::from_string(val))?,
        "protect-hostname" => {
            c.protect_hostname = some(ProtectHostname::from_string_with_boolean(
                val,
                ProtectHostname::Yes,
            ))?;
        }
        "private-hostname" => c.private_hostname = Some(val.into()),
        "protect-proc" => c.protect_proc = some(ProtectProc::from_string(val))?,
        "proc-subset" => c.proc_subset = some(ProcSubset::from_string(val))?,
        "private-bpf" => {
            c.private_bpf = some(PrivateBPF::from_string_with_boolean(val, PrivateBPF::Yes))?;
        }
        "bpf-delegate-commands" => c.bpf_delegate_commands = safe_atoux64(val)?,
        "bpf-delegate-maps" => c.bpf_delegate_maps = safe_atoux64(val)?,
        "bpf-delegate-programs" => c.bpf_delegate_programs = safe_atoux64(val)?,
        "bpf-delegate-attachments" => c.bpf_delegate_attachments = safe_atoux64(val)?,
        "runtime-directory-preserve-mode" => {
            let yes = ExecPreserveMode::Yes;
            c.runtime_directory_preserve_mode =
                some(ExecPreserveMode::from_string_with_boolean(val, yes))?;
        }
        "timeout-clean-usec" => c.timeout_clean_usec = deserialize_usec(val)?,
        "nice" => (c.nice, c.nice_set) = (safe_atoi(val)?, true),
        "oom-score-adjust" => {
            (c.oom_score_adjust, c.oom_score_adjust_set) = (safe_atoi(val)?, true)
        }
        "coredump-filter" => {
            (c.coredump_filter, c.coredump_filter_set) = (safe_atoux64(val)?, true)
        }
        "ioprio" => (c.ioprio, c.ioprio_is_set) = (safe_atoi(val)?, true),
        "cpu-scheduling-policy" => {
            c.cpu_sched_policy = sched_policy_from_string(val)?;
            c.cpu_sched_set = true;
        }
        "cpu-scheduling-priority" => {
            (c.cpu_sched_priority, c.cpu_sched_set) = (safe_atoi(val)?, true)
        }
        "cpu-scheduling-reset-on-fork" => {
            (c.cpu_sched_reset_on_fork, c.cpu_sched_set) = (parse_boolean(val)?, true);
        }
        "cpu-affinity" => parse_cpu_set_once(val, &mut c.cpu_set)?,
        "numa-mask" => parse_cpu_set_once(val, &mut c.numa_policy.nodes)?,
        "numa-policy" => {
            let i = safe_atoi(val)?;
            c.numa_policy.policy_type = Mpol::ALL.iter().copied().find(|t| *t as i32 == i);
        }
        "cpu-affinity-from-numa" => c.cpu_affinity_from_numa = parse_boolean(val)?,
        "timer-slack-nsec" => c.timer_slack_nsec = deserialize_usec(val)?,
        "root-directory-as-fd" => c.root_directory_as_fd = parse_boolean(val)?,
        "std-input" => c.std_input = some(ExecInput::from_string(val))?,
        "std-output" => c.std_output = some(ExecOutput::from_string(val))?,
        "std-error" => c.std_error = some(ExecOutput::from_string(val))?,
        "stdio-as-fds" => c.stdio_as_fds = parse_boolean(val)?,
        "std-input-data" => {
            if !c.stdin_data.is_empty() {
                return Err(Errno::EINVAL);
            }
            c.stdin_data = unbase64mem(val)?;
        }
        "std-input-fd-name" => c.stdio_fdname[0] = Some(val.into()),
        "std-output-fd-name" => c.stdio_fdname[1] = Some(val.into()),
        "std-error-fd-name" => c.stdio_fdname[2] = Some(val.into()),
        "std-input-file" => c.stdio_file[0] = unescape(val)?,
        "std-output-file" => c.stdio_file[1] = unescape(val)?,
        "std-error-file" => c.stdio_file[2] = unescape(val)?,
        "tty-path" => c.tty_path = Some(val.into()),
        "tty-reset" => c.tty_reset = parse_boolean(val)?,
        "tty-vhangup" => c.tty_vhangup = parse_boolean(val)?,
        "tty-vt-disallocate" => c.tty_vt_disallocate = parse_boolean(val)?,
        "tty-rows" => c.tty_rows = safe_atou(val)?,
        "tty-columns" => c.tty_cols = safe_atou(val)?,
        "syslog-priority" => c.syslog_priority = safe_atoi(val)?,
        "syslog-level-prefix" => c.syslog_level_prefix = parse_boolean(val)?,
        "syslog-identifier" => c.syslog_identifier = Some(val.into()),
        "log-level-max" => c.log_level_max = Some(safe_atoi(val)?).filter(|l| *l >= 0),
        "log-ratelimit-interval-usec" => c.log_ratelimit.interval = deserialize_usec(val)?,
        "log-ratelimit-burst" => c.log_ratelimit.burst = safe_atou(val)?,
        "log-filter-allowed-patterns" => {
            c.log_filter_allowed_patterns.insert(val.into());
        }
        "log-filter-denied-patterns" => {
            c.log_filter_denied_patterns.insert(val.into());
        }
        "log-namespace" => c.log_namespace = Some(val.into()),
        "secure-bits" => c.secure_bits = safe_atoi(val)?,
        "capability-bounding-set" => c.capability_bounding_set = safe_atou64(val)?,
        "capability-ambient-set" => c.capability_ambient_set = safe_atou64(val)?,
        "user" => c.user = Some(val.into()),
        "group" => c.group = Some(val.into()),
        "dynamic-user" => c.dynamic_user = parse_boolean(val)?,
        "supplementary-groups" => deserialize_strv(val, &mut c.supplementary_groups)?,
        "set-login-environment" => c.set_login_environment = parse_tristate_number(val)?,
        "pam-name" => c.pam_name = Some(val.into()),
        "read-write-paths" => deserialize_strv(val, &mut c.read_write_paths)?,
        "read-only-paths" => deserialize_strv(val, &mut c.read_only_paths)?,
        "inaccessible-paths" => deserialize_strv(val, &mut c.inaccessible_paths)?,
        "exec-paths" => deserialize_strv(val, &mut c.exec_paths)?,
        "no-exec-paths" => deserialize_strv(val, &mut c.no_exec_paths)?,
        "exec-search-path" => deserialize_strv(val, &mut c.exec_search_path)?,
        "mount-propagation-flag" => c.mount_propagation_flag = safe_atou64(val)?,
        "bind-read-only-path" => exec_context_deserialize_bind_mount(c, val, true)?,
        "bind-path" => exec_context_deserialize_bind_mount(c, val, false)?,
        "temporary-filesystems" => {
            let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNESCAPE_SEPARATORS;
            let [path, options] = extract_many_words(&mut Some(val), Some(":"), flags)?;
            if let Some(path) = path {
                temporary_filesystem_add(&mut c.temporary_filesystems, &path, options.as_deref());
            }
        }
        "utmp-id" => c.utmp_id = Some(val.into()),
        "utmp-mode" => c.utmp_mode = some(ExecUtmpMode::from_string(val))?,
        "no-new-privileges" => c.no_new_privileges = parse_boolean(val)?,
        "selinux-context" => {
            deserialize_label(val, &mut c.selinux_context_ignore, &mut c.selinux_context)
        }
        "apparmor-profile" => {
            deserialize_label(val, &mut c.apparmor_profile_ignore, &mut c.apparmor_profile)
        }
        "smack-process-label" => {
            deserialize_label(
                val,
                &mut c.smack_process_label_ignore,
                &mut c.smack_process_label,
            );
        }
        "personality" => c.personality = some(personality_from_string(val))?,
        "lock-personality" => c.lock_personality = parse_boolean(val)?,
        "syscall-filter" => {
            if let Some((id, errno_num)) = syscall_entry(val, None)? {
                put(&mut c.syscall_filter, id, errno_num)?;
            }
        }
        "syscall-archs" => {
            c.syscall_archs.insert(safe_atou(val)?);
        }
        "syscall-errno" => c.syscall_errno = safe_atoi(val)?,
        "syscall-allow-list" => c.syscall_allow_list = parse_boolean(val)?,
        "syscall-log" => {
            if let Some((id, errno_num)) = syscall_entry(val, Some(" "))? {
                put(&mut c.syscall_log, id, errno_num)?;
            }
        }
        "syscall-log-allow-list" => c.syscall_log_allow_list = parse_boolean(val)?,
        "restrict-namespaces" => c.restrict_namespaces = safe_atou64(val)?,
        "delegate-namespaces" => c.delegate_namespaces = safe_atou64(val)?,
        "restrict-filesystems" => {
            c.restrict_filesystems.insert(val.into());
        }
        "restrict-filesystems-allow-list" => {
            c.restrict_filesystems_allow_list = parse_boolean(val)?
        }
        "address-families" => {
            c.address_families.insert(safe_atoi(val)?);
        }
        "address-families-allow-list" => c.address_families_allow_list = parse_boolean(val)?,
        "network-namespace-path" => c.network_namespace_path = Some(val.into()),
        "user-namespace-path" => c.user_namespace_path = Some(val.into()),
        "ipc-namespace-path" => c.ipc_namespace_path = Some(val.into()),
        "mount-image" => {
            let mut p = Some(val);
            let flags =
                ExtractFlags::UNQUOTE | ExtractFlags::CUNESCAPE | ExtractFlags::UNESCAPE_SEPARATORS;
            let [source, destination] = extract_many_words(&mut p, None, flags)?;
            let source = some(source)?;
            if let Some(destination) = destination.filter(|d| !d.is_empty()) {
                c.mount_images.push(MountImage {
                    source: source.strip_prefix('-').unwrap_or(&source).into(),
                    destination: Some(destination),
                    mount_options: deserialize_mount_options(p)?,
                    ignore_enoent: source.starts_with('-'),
                    kind: MountImageType::Discrete,
                });
            }
        }
        "extension-image" => {
            let mut p = Some(val);
            let flags =
                ExtractFlags::UNQUOTE | ExtractFlags::CUNESCAPE | ExtractFlags::UNESCAPE_SEPARATORS;
            let source = some(extract_first_word(&mut p, None, flags)?)?;
            c.extension_images.push(MountImage {
                source: source.strip_prefix('-').unwrap_or(&source).into(),
                destination: None,
                mount_options: deserialize_mount_options(p)?,
                ignore_enoent: source.starts_with('-'),
                kind: MountImageType::Extension,
            });
        }
        "extension-directories" => deserialize_strv(val, &mut c.extension_directories)?,
        "set-credentials" => {
            let flags = ExtractFlags::DONT_COALESCE_SEPARATORS;
            let [id, data, encrypted] = extract_many_words(&mut Some(val), Some(" "), flags)?;
            let (id, data, encrypted) = (some(id)?, some(data)?, parse_boolean(&some(encrypted)?)?);
            exec_context_put_set_credential(c, &id, unbase64mem(data)?, encrypted)?;
        }
        "load-credentials" => {
            let flags = ExtractFlags::DONT_COALESCE_SEPARATORS;
            let [id, path, encrypted] = extract_many_words(&mut Some(val), Some(" "), flags)?;
            let (id, path, encrypted) = (some(id)?, some(path)?, parse_boolean(&some(encrypted)?)?);
            exec_context_put_load_credential(c, &id, &path, encrypted)?;
        }
        "import-credentials" => {
            let flags = ExtractFlags::DONT_COALESCE_SEPARATORS;
            let [glob, rename] = extract_many_words(&mut Some(val), Some(" "), flags)?;
            exec_context_put_import_credential(c, &some(glob)?, rename.as_deref())?;
        }
        "root-image-policy" => image_policy_once(val, &mut c.root_image_policy)?,
        "mount-image-policy" => image_policy_once(val, &mut c.mount_image_policy)?,
        "extension-image-policy" => image_policy_once(val, &mut c.extension_image_policy)?,
        _ => return exec_context_deserialize_family(c, key, val),
    }
    Ok(true)
}

/// Keys that end in the name of a directory type or resource limit.
fn exec_context_deserialize_family(c: &mut ExecContext, key: &str, val: &str) -> Result<bool> {
    if let Some(dt) = key.strip_prefix("directories-") {
        exec_context_deserialize_directories(c, some(ExecDirectoryType::from_string(dt))?, val)?;
    } else if let Some(dt) = key.strip_prefix("quota-accounting-directories-") {
        let dt = some(ExecDirectoryType::from_string(dt))?;
        c.directories[dt as usize].exec_quota.quota_accounting = parse_boolean(val)?;
    } else if let Some(dt) = key.strip_prefix("quota-directories-") {
        let (quota_absolute, quota_scale) = split_pair(val, " ")?;
        let quota =
            &mut c.directories[some(ExecDirectoryType::from_string(dt))? as usize].exec_quota;
        quota.quota_absolute = safe_atou64(quota_absolute)?;
        quota.quota_scale = safe_atou(quota_scale)?;
        quota.quota_enforce = true;
    } else if let Some(limit) = key.strip_prefix("limit-") {
        let resource = some(rlimit_from_string(limit))?;
        c.rlimit[resource as usize] = Some(rlimit_parse(resource, val)?);
    } else {
        return Ok(false);
    }
    Ok(true)
}

fn exec_context_deserialize(f: &mut &[u8]) -> Result<ExecContext> {
    let mut c = ExecContext::default();
    for_each_line(f, "exec-context-", |key, val| {
        if key == "log-extra-fields" {
            if c.log_extra_fields.len() >= LOG_EXTRA_FIELDS_MAX {
                log_warning!("Too many extra log fields, ignoring.");
            } else {
                c.log_extra_fields.push(val.into());
            }
            return Ok(true);
        }
        exec_context_deserialize_one(&mut c, key, text(val)?)
    })?;
    Ok(c)
}

fn exec_command_serialize(c: &ExecCommand, f: &mut String) -> Result {
    serialize_item(
        f,
        "exec-command-path",
        Some(c.path.as_str()).filter(|p| !p.is_empty()),
    )?;
    serialize_strv(f, "exec-command-argv", &c.argv)?;
    serialize_item_format(f, "exec-command-flags", c.flags.bits())?;
    f.push('\n');
    Ok(())
}

fn exec_command_deserialize(f: &mut &[u8]) -> Result<ExecCommand> {
    let mut c = ExecCommand::default();
    for_each_line(f, "exec-command-", |key, val| {
        let val = text(val)?;
        match key {
            "path" => c.path = val.into(),
            "argv" => deserialize_strv(val, &mut c.argv)?,
            "flags" => c.flags = ExecCommandFlags::from_bits_retain(safe_atoi(val)? as u32),
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    Ok(c)
}

/// Descriptors are duplicated into `fds`, and referred to by the numbers they have there.
pub fn exec_serialize_invocation(
    f: &mut Vec<u8>,
    fds: &mut FdSet,
    ctx: &ExecContext,
    cmd: &ExecCommand,
    p: &ExecParameters,
    rt: Option<&ExecRuntime>,
    cg: Option<&CGroupContext>,
) -> Result {
    exec_context_serialize(ctx, f)
        .map_err(|e| log_debug_errno!(e, "Failed to serialize context"))?;

    let mut text = String::new();
    exec_command_serialize(cmd, &mut text)
        .map_err(|e| log_debug_errno!(e, "Failed to serialize command"))?;
    exec_parameters_serialize(p, ctx, &mut text, fds)
        .map_err(|e| log_debug_errno!(e, "Failed to serialize parameters"))?;
    exec_runtime_serialize(rt, &mut text, fds)
        .map_err(|e| log_debug_errno!(e, "Failed to serialize runtime"))?;
    exec_cgroup_context_serialize(cg, &mut text)
        .map_err(|e| log_debug_errno!(e, "Failed to serialize cgroup context"))?;
    f.append(&mut text.into_bytes());
    Ok(())
}

/// What the executor gets to know.
pub struct ExecInvocation {
    pub context: ExecContext,
    pub command: ExecCommand,
    pub params: ExecParameters,
    pub runtime: ExecRuntime,
    pub cgroup_context: CGroupContext,
}

/// Takes the descriptors that are mentioned out of `fds`.
pub fn exec_deserialize_invocation(f: &[u8], fds: &mut FdSet) -> Result<ExecInvocation> {
    let f = &mut &*f;
    let context = exec_context_deserialize(f)
        .map_err(|e| log_debug_errno!(e, "Failed to deserialize context"))?;
    let command = exec_command_deserialize(f)
        .map_err(|e| log_debug_errno!(e, "Failed to deserialize command"))?;
    let params = exec_parameters_deserialize(f, fds)
        .map_err(|e| log_debug_errno!(e, "Failed to deserialize parameters"))?;
    let runtime = exec_runtime_deserialize(f, fds)
        .map_err(|e| log_debug_errno!(e, "Failed to deserialize runtime"))?;
    let cgroup_context = exec_cgroup_context_deserialize(f)
        .map_err(|e| log_debug_errno!(e, "Failed to deserialize cgroup context"))?;
    Ok(ExecInvocation {
        context,
        command,
        params,
        runtime,
        cgroup_context,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> ExecContext {
        ExecContext {
            private_var_tmp: Some(PrivateTmp::Disconnected),
            ..Default::default()
        }
    }

    fn write(c: &ExecContext) -> Vec<u8> {
        let mut f = Vec::new();
        let (command, params, cgroup) = Default::default();
        exec_serialize_invocation(
            &mut f,
            &mut FdSet::new(),
            c,
            &command,
            &params,
            None,
            Some(&cgroup),
        )
        .unwrap();
        f
    }

    fn read(f: impl AsRef<[u8]>) -> Result<ExecContext> {
        exec_deserialize_invocation(f.as_ref(), &mut FdSet::new()).map(|i| i.context)
    }

    /// `TEST(executor_directory_roundtrip)` of upstream's test-exec-directory.c
    #[test]
    fn directory_roundtrip() {
        for path in [
            "plain",
            "with space",
            "with'quote",
            "with\"quote",
            "with:colon",
            "with\\backslash",
            "with\ttab",
            "with\nnewline",
            "with%specifier",
            "private-other",
        ] {
            let mut c = context();
            for t in ExecDirectoryType::ALL {
                let link = (*t != ExecDirectoryType::Configuration).then_some(path);
                exec_directory_add(
                    &mut c.directories[*t as usize],
                    path,
                    link,
                    ExecDirectoryFlags::READ_ONLY,
                )
                .unwrap();
            }
            let parsed = read(write(&c)).unwrap();
            for (d, expected) in parsed.directories.iter().zip(&c.directories) {
                assert_eq!(d.items, expected.items);
            }
        }
    }

    /// Of upstream's test/fuzz/fuzz-execute-serialize/mount-images.
    #[test]
    fn mount_images() {
        let c = read(
            "exec-context-mount-image=/dev/foo / root:suid\n\
             exec-context-mount-image=/tmp/tmp.RcqHuV/minimal_0.gpt /run/img1 root:noatime home:relatime\n",
        )
        .unwrap();
        let options = |i: usize| c.mount_images[i].mount_options.as_ref().unwrap();
        assert_eq!(c.mount_images[0].destination.as_deref(), Some("/"));
        assert_eq!(options(0).get(PartitionDesignator::Root), Some("suid"));
        assert_eq!(options(1).get(PartitionDesignator::Home), Some("relatime"));
    }

    #[test]
    fn extra_fields_can_be_any_bytes() {
        let mut c = context();
        c.log_extra_fields = vec![b"A=\xff\xfe".to_vec(), b"B=x".to_vec()];
        c.log_namespace = Some("after".into());
        let parsed = read(write(&c)).unwrap();
        assert_eq!(parsed.log_extra_fields, c.log_extra_fields);
        assert_eq!(parsed.log_namespace, c.log_namespace);
    }

    #[test]
    fn unknown_keys_are_ignored_but_bad_values_are_not() {
        assert!(read("exec-context-from-the-future=1\nnonsense\n").is_ok());
        assert_eq!(
            read("exec-context-private-tmp=maybe\n").err(),
            Some(Errno::EINVAL)
        );
        // A set cannot say two things about the same system call.
        assert!(read("exec-context-syscall-filter=1 2\nexec-context-syscall-filter=1 2\n").is_ok());
        assert_eq!(
            read("exec-context-syscall-filter=1 2\nexec-context-syscall-filter=1 3\n").err(),
            Some(Errno::EEXIST)
        );
        // These come after the marks of the end of context and command.
        assert_eq!(
            read("\n\nexec-parameters-n-socket-fds=1\n").err(),
            Some(Errno::EINVAL)
        );
        assert_eq!(
            read("\n\nexec-parameters-fds=1\n").err(),
            Some(Errno::EINVAL)
        );
    }

    #[test]
    fn unit_that_was_not_fully_loaded() {
        let r = exec_context_serialize(&ExecContext::default(), &mut Vec::new());
        assert_eq!(r, Err(Errno::EINVAL));
    }
}
