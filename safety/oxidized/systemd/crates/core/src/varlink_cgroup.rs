//! `src/core/varlink-cgroup.c`

use std::net::IpAddr;

use indexmap::IndexSet;
use sd_basic::cgroup_util::{CGROUP_IO_LIMIT_DEFAULTS, CGroupController, CGroupMask};
use sd_basic::in_addr_util::InAddrPrefix;
use sd_basic::ip_protocol_list::ip_protocol_to_name;
use sd_basic::path_util::empty_to_root;
use sd_basic::{Errno, Result, log_debug_errno};
use sd_netlink::firewall_util::nfproto_to_string;
use sd_varlink::json::{self, Builder, Value};

use crate::bpf_program::bpf_cgroup_attach_type_to_string;
use crate::cgroup::{
    CGROUP_LIMIT_MAX, CGROUP_WEIGHT_INVALID, CGroupContext, CGroupIoAccountingMetric,
    CGroupIoLimitType, CGroupIpAccountingMetric, CGroupLimitType, CGroupMemoryAccountingMetric,
    CGroupPressureWatch, CGroupSocketBindItem, CGroupTasksMax, CpuSetPartition, PressureResource,
    cgroup_device_permissions_to_string, unit_get_cpu_usage, unit_get_cpuset,
    unit_get_effective_limit, unit_get_io_accounting, unit_get_ip_accounting,
    unit_get_memory_accounting, unit_get_memory_available, unit_get_tasks_current,
};
use crate::manager::Manager;
use crate::unit::{UnitIdx, unit_slice_name};
use crate::varlink_common::{
    counter_build_json, cpuset_build_json, list_build_json, string_set_build_json,
};

const MEMORY: usize = PressureResource::Memory as usize;
const CPU: usize = PressureResource::Cpu as usize;
const IO: usize = PressureResource::Io as usize;

fn tasks_max_build_json(tasks_max: &CGroupTasksMax) -> Value {
    if !tasks_max.is_set() {
        return Value::Null;
    }
    Builder::new()
        .unsigned("value", tasks_max.value)
        .unsigned("scale", tasks_max.scale)
        .build()
}

fn io_device_limits_build_json(c: &CGroupContext, t: CGroupIoLimitType) -> Value {
    let t = t as usize;
    list_build_json(
        c.io_device_limits
            .iter()
            .filter(|l| l.limits[t] != CGROUP_IO_LIMIT_DEFAULTS[t]),
        |l| {
            Builder::new()
                .string("path", l.path.as_str())
                .unsigned("limit", l.limits[t])
                .build()
        },
    )
}

fn ip_address_access_build_json(prefixes: &IndexSet<InAddrPrefix>) -> Value {
    list_build_json(prefixes, |i| {
        let address = match i.address {
            IpAddr::V4(a) => json::byte_array(&a.octets()),
            IpAddr::V6(a) => json::byte_array(&a.octets()),
        };
        Builder::new()
            .integer("family", i.family())
            .pair("address", address)
            .unsigned("prefixLength", i.prefixlen)
            .build()
    })
}

fn socket_bind_build_json(items: &[CGroupSocketBindItem]) -> Value {
    list_build_json(items, |i| {
        Builder::new()
            .integer("family", i.address_family)
            .string("protocol", ip_protocol_to_name(i.ip_protocol))
            .unsigned("numberOfPorts", i.nr_ports)
            .unsigned("minimumPort", i.port_min)
            .build()
    })
}

fn controllers_build_json(mask: CGroupMask) -> Value {
    list_build_json(mask.controllers(), |c: CGroupController| {
        Value::from(json::json_underscorify(c.as_str()))
    })
}

/// Null for units without a cgroup.
#[expect(
    clippy::too_many_lines,
    reason = "mirrors unit_cgroup_context_build_json(), an entry per setting"
)]
pub fn unit_cgroup_context_build_json(m: &Manager, u: UnitIdx) -> Value {
    let Some(c) = m[u].cgroup_context.as_deref() else {
        return Value::Null;
    };
    let watch = |i: usize| c.pressure[i].watch.map(CGroupPressureWatch::as_str);

    let mut b = Builder::new()
        .string_non_empty("Slice", unit_slice_name(m, u))
        // CPU
        .unsigned_not_equal("CPUWeight", c.cpu_weight, CGROUP_WEIGHT_INVALID)
        .unsigned_not_equal(
            "StartupCPUWeight",
            c.startup_cpu_weight,
            CGROUP_WEIGHT_INVALID,
        )
        .finite_usec("CPUQuotaPerSecUSec", c.cpu_quota_per_sec_usec)
        .finite_usec("CPUQuotaPeriodUSec", c.cpu_quota_period_usec)
        .non_null("AllowedCPUs", cpuset_build_json(&c.cpuset_cpus))
        .non_null(
            "StartupAllowedCPUs",
            cpuset_build_json(&c.startup_cpuset_cpus),
        )
        .enumeration(
            "CPUSetPartition",
            c.cpuset_partition.map(CpuSetPartition::as_str),
        )
        // Memory
        .boolean("MemoryAccounting", c.memory_accounting)
        .unsigned_non_zero("MemoryMin", c.memory_min)
        .unsigned_non_zero("MemoryLow", c.memory_low)
        .pair_condition(
            c.startup_memory_low_set,
            "StartupMemoryLow",
            c.startup_memory_low,
        )
        .unsigned_not_equal("MemoryHigh", c.memory_high, CGROUP_LIMIT_MAX)
        .pair_condition(
            c.startup_memory_high_set,
            "StartupMemoryHigh",
            c.startup_memory_high,
        )
        .unsigned_not_equal("MemoryMax", c.memory_max, CGROUP_LIMIT_MAX)
        .pair_condition(
            c.startup_memory_max_set,
            "StartupMemoryMax",
            c.startup_memory_max,
        )
        .unsigned_not_equal("MemorySwapMax", c.memory_swap_max, CGROUP_LIMIT_MAX)
        .pair_condition(
            c.startup_memory_swap_max_set,
            "StartupMemorySwapMax",
            c.startup_memory_swap_max,
        )
        .unsigned_not_equal("MemoryZSwapMax", c.memory_zswap_max, CGROUP_LIMIT_MAX)
        .pair_condition(
            c.startup_memory_zswap_max_set,
            "StartupMemoryZSwapMax",
            c.startup_memory_zswap_max,
        )
        .boolean("MemoryZSwapWriteback", c.memory_zswap_writeback)
        .non_null("AllowedMemoryNodes", cpuset_build_json(&c.cpuset_mems))
        .non_null(
            "StartupAllowedMemoryNodes",
            cpuset_build_json(&c.startup_cpuset_mems),
        )
        // Processes
        .boolean("TasksAccounting", c.tasks_accounting)
        .non_null("TasksMax", tasks_max_build_json(&c.tasks_max))
        // IO
        .boolean("IOAccounting", c.io_accounting)
        .unsigned_not_equal("IOWeight", c.io_weight, CGROUP_WEIGHT_INVALID)
        .unsigned_not_equal(
            "StartupIOWeight",
            c.startup_io_weight,
            CGROUP_WEIGHT_INVALID,
        )
        .non_null(
            "IODeviceWeight",
            list_build_json(&c.io_device_weights, |w| {
                Builder::new()
                    .string("path", w.path.as_str())
                    .unsigned("weight", w.weight)
                    .build()
            }),
        );
    for t in [
        CGroupIoLimitType::RbpsMax,
        CGroupIoLimitType::WbpsMax,
        CGroupIoLimitType::RiopsMax,
        CGroupIoLimitType::WiopsMax,
    ] {
        b = b.non_null(t.as_str(), io_device_limits_build_json(c, t));
    }
    b = b
        .non_null(
            "IODeviceLatencyTargetUSec",
            list_build_json(&c.io_device_latencies, |l| {
                Builder::new()
                    .string("path", l.path.as_str())
                    .finite_usec("targetUSec", l.target_usec)
                    .build()
            }),
        )
        // Network
        .boolean("IPAccounting", c.ip_accounting)
        .non_null(
            "IPAddressAllow",
            ip_address_access_build_json(&c.ip_address_allow),
        )
        .non_null(
            "IPAddressDeny",
            ip_address_access_build_json(&c.ip_address_deny),
        )
        .non_null(
            "SocketBindAllow",
            socket_bind_build_json(&c.socket_bind_allow),
        )
        .non_null(
            "SocketBindDeny",
            socket_bind_build_json(&c.socket_bind_deny),
        );
    if !c.restrict_network_interfaces.is_empty() {
        b = b.pair(
            "RestrictNetworkInterfaces",
            Builder::new()
                .boolean("isAllowList", c.restrict_network_interfaces_is_allow_list)
                .pair(
                    "interfaces",
                    string_set_build_json(&c.restrict_network_interfaces),
                ),
        );
    }
    b.string_non_empty("BindNetworkInterface", c.bind_network_interface.as_deref())
        .non_null(
            "NFTSet",
            list_build_json(&c.nft_set_context, |s| {
                Builder::new()
                    .string("source", s.source.as_str())
                    .string("protocol", nfproto_to_string(s.nfproto))
                    .string("table", s.table.as_str())
                    .string("set", s.set.as_str())
                    .build()
            }),
        )
        // BPF
        .strv_non_empty("IPIngressFilterPath", &c.ip_filters_ingress)
        .strv_non_empty("IPEgressFilterPath", &c.ip_filters_egress)
        .non_null(
            "BPFProgram",
            list_build_json(&c.bpf_foreign_programs, |p| {
                Builder::new()
                    .string(
                        "attachType",
                        bpf_cgroup_attach_type_to_string(p.attach_type),
                    )
                    .string("path", p.bpffs_path.as_str())
                    .build()
            }),
        )
        // Devices
        .non_null(
            "DeviceAllow",
            list_build_json(&c.device_allow, |a| {
                Builder::new()
                    .string("path", a.path.as_str())
                    .string(
                        "permissions",
                        cgroup_device_permissions_to_string(a.permissions),
                    )
                    .build()
            }),
        )
        .enumeration("DevicePolicy", c.device_policy.as_str())
        // Delegation
        .boolean("Delegate", c.delegate)
        .string_non_empty("DelegateSubgroup", c.delegate_subgroup.as_deref())
        .non_null(
            "DelegateControllers",
            controllers_build_json(c.delegate_controllers),
        )
        .non_null(
            "DisableControllers",
            controllers_build_json(c.disable_controllers),
        )
        // Memory pressure
        .enumeration("ManagedOOMSwap", c.moom_swap.as_str())
        .enumeration("ManagedOOMMemoryPressure", c.moom_mem_pressure.as_str())
        .unsigned_non_zero("ManagedOOMMemoryPressureLimit", c.moom_mem_pressure_limit)
        .finite_usec(
            "ManagedOOMMemoryPressureDurationUSec",
            c.moom_mem_pressure_duration_usec,
        )
        .enumeration("ManagedOOMPreference", c.moom_preference.as_str())
        .strv_non_empty("OOMRules", &c.moom_rules)
        .enumeration("MemoryPressureWatch", watch(MEMORY))
        .finite_usec(
            "MemoryPressureThresholdUSec",
            c.pressure[MEMORY].threshold_usec,
        )
        .enumeration("CPUPressureWatch", watch(CPU))
        .finite_usec("CPUPressureThresholdUSec", c.pressure[CPU].threshold_usec)
        .enumeration("IOPressureWatch", watch(IO))
        .finite_usec("IOPressureThresholdUSec", c.pressure[IO].threshold_usec)
        .boolean("CoredumpReceive", c.coredump_receive)
        .build()
}

fn effective_cpuset_build_json(m: &Manager, u: UnitIdx, cpuset_name: &str) -> Result<Value> {
    match unit_get_cpuset(m, u, cpuset_name) {
        Ok(cpus) => Ok(cpuset_build_json(&cpus)),
        Err(Errno::ENODATA) => Ok(Value::Null),
        Err(e) => Err(log_debug_errno!(e, "Failed to get cpu set '{cpuset_name}'")),
    }
}

/// Null for units that never had a cgroup.
pub fn unit_cgroup_runtime_build_json(m: &mut Manager, u: UnitIdx) -> Result<Value> {
    use CGroupIoAccountingMetric as I;
    use CGroupIpAccountingMetric as P;
    use CGroupLimitType as L;
    use CGroupMemoryAccountingMetric as M;

    let Some(crt) = m[u].cgroup_runtime.as_deref() else {
        return Ok(Value::Null);
    };
    let (oom_kill, managed_oom_kill) = (crt.oom_kill_last, crt.managed_oom_kill_last);
    let mut b = Builder::new()
        .unsigned_non_zero("ID", crt.cgroup_id)
        .string_non_empty(
            "Path",
            crt.cgroup_path.as_deref().map(|p| empty_to_root(Some(p))),
        );

    for metric in [
        M::Current,
        M::Peak,
        M::SwapCurrent,
        M::SwapPeak,
        M::ZswapCurrent,
    ] {
        let v = counter_build_json(metric.as_str(), unit_get_memory_accounting(m, u, metric))?;
        b = b.non_null(metric.as_str(), v);
    }
    let limit = |t: L| counter_build_json(t.as_str(), unit_get_effective_limit(m, u, t));
    b = b
        .non_null(
            "MemoryAvailable",
            counter_build_json("MemoryAvailable", unit_get_memory_available(m, u))?,
        )
        .non_null("EffectiveMemoryMax", limit(L::MemoryMax)?)
        .non_null("EffectiveMemoryHigh", limit(L::MemoryHigh)?)
        .non_null(
            "EffectiveMemoryNodes",
            effective_cpuset_build_json(m, u, "cpuset.mems.effective")?,
        );

    let tasks_max = limit(L::TasksMax)?;
    let cpu_usage = unit_get_cpu_usage(m, u);
    b = b
        .non_null(
            "CPUUsageNSec",
            counter_build_json("CPUUsageNSec", cpu_usage)?,
        )
        .non_null(
            "EffectiveCPUs",
            effective_cpuset_build_json(m, u, "cpuset.cpus.effective")?,
        )
        .non_null(
            "TasksCurrent",
            counter_build_json("TasksCurrent", unit_get_tasks_current(m, u))?,
        )
        .non_null("EffectiveTasksMax", tasks_max);

    for metric in [
        P::IngressBytes,
        P::IngressPackets,
        P::EgressBytes,
        P::EgressPackets,
    ] {
        let v = counter_build_json(metric.as_str(), unit_get_ip_accounting(m, u, metric))?;
        b = b.non_null(metric.as_str(), v);
    }
    for metric in [
        I::ReadBytes,
        I::ReadOperations,
        I::WriteBytes,
        I::WriteOperations,
    ] {
        let v = counter_build_json(metric.as_str(), unit_get_io_accounting(m, u, metric))?;
        b = b.non_null(metric.as_str(), v);
    }

    Ok(b.unsigned("OOMKills", oom_kill)
        .unsigned("ManagedOOMKills", managed_oom_kill)
        .build())
}
