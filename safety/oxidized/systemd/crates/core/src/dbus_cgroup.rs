//! `src/core/dbus-cgroup.c`

use std::fmt::Write;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};

use indexmap::IndexSet;
use sd_basic::af_list::af_to_name;
use sd_basic::cgroup_util::{
    CGROUP_IO_LIMIT_DEFAULTS, CGROUP_WEIGHT_MAX, CGROUP_WEIGHT_MIN, CGroupController, CGroupMask,
    cg_mask_to_string, cg_needs_escape,
};
use sd_basic::cpu_set_util::{CpuSet, cpu_set_from_dbus, cpu_set_to_dbus, cpu_set_to_range_string};
use sd_basic::escape::cescape;
use sd_basic::in_addr_prefix_util::{in_addr_prefix_add, in_addr_prefixes_merge};
use sd_basic::in_addr_util::{InAddrPrefix, in_addr_size};
use sd_basic::limits_util::physical_memory_scale;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::parse_util::nft_identifier_valid;
use sd_basic::path_util::{
    path_equal, path_is_absolute, path_is_normalized, valid_device_allow_pattern,
};
use sd_basic::percent_util::{format_permyriad_as_percent, uint32_scale_to_permyriad};
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full};
use sd_basic::string_util::{
    StringSafeFlags, chars_intersect, empty_to_null, free_and_strdup, string_is_safe, yes_no,
};
use sd_basic::strv::{strv_contains, strv_join, strv_uniq};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, format_timespan};
use sd_basic::unit_def::UnitLoadState;
use sd_basic::{Errno, log_debug, log_full, log_warning};
use sd_bus::bus_message_util::bus_message_read_in_addr_auto;
use sd_bus::bus_objects::{SD_BUS_VTABLE_DEPRECATED, SD_BUS_VTABLE_HIDDEN};
use sd_bus::names::SD_BUS_ERROR_INVALID_ARGS;
use sd_bus::{BusResult, Error, Message};
use sd_netlink::firewall_util::nfproto_to_string;

use crate::bpf_program::{
    bpf_cgroup_attach_type_from_string, bpf_cgroup_attach_type_to_string, bpf_program_supported,
};
use crate::cgroup::{
    CGROUP_LIMIT_MAX, CGROUP_WEIGHT_IDLE, CGROUP_WEIGHT_INVALID, CGroupContext,
    CGroupDevicePermissions, CGroupDevicePolicy, CGroupIoDeviceLatency, CGroupIoDeviceLimit,
    CGroupIoDeviceWeight, CGroupIoLimitType, CGroupPressureWatch, CGroupSocketBindItem,
    CGroupTasksMax, CpuSetPartition, ManagedOomMode, ManagedOomPreference, NftSet, NftSetSource,
    PressureResource, cgroup_context_add_bpf_foreign_program,
    cgroup_context_add_or_update_device_allow, cgroup_device_permissions_from_string,
    cgroup_device_permissions_to_string, cgroup_socket_bind_item_to_string,
    cgroup_tasks_max_resolve, unit_invalidate_cgroup, unit_invalidate_cgroup_bpf_firewall,
};
use crate::dbus_util::{BusVtable, unit_property};
use crate::manager::Manager;
use crate::unit::{UnitIdx, UnitWriteFlags, unit_vtable, unit_write_setting};
use crate::varlink::manager_varlink_send_managed_oom_update;

const MEMORY: usize = PressureResource::Memory as usize;
const CPU: usize = PressureResource::Cpu as usize;
const IO: usize = PressureResource::Io as usize;

const OBSOLETE: u64 = SD_BUS_VTABLE_DEPRECATED | SD_BUS_VTABLE_HIDDEN;

/// The value is evaluated with the CGroupContext of the unit at hand. None of these properties
/// announces changes by itself, those that are set at runtime are part of the next signal.
macro_rules! cgroup_property {
    ($name:literal, $signature:literal, |$c:ident| $value:expr) => {
        cgroup_property!($name, $signature, |$c| $value, 0)
    };
    ($name:literal, $signature:literal, |$c:ident| $value:expr, $flags:expr) => {
        unit_property!(
            $name,
            $signature,
            |m, u| {
                let $c: &CGroupContext = m[u].cgroup();
                $value
            },
            $flags
        )
    };
}

/// `as`
fn property_get_cgroup_mask(mask: CGroupMask) -> Vec<&'static str> {
    mask.controllers().map(CGroupController::as_str).collect()
}

/// `a(st)`
fn property_get_io_device_limits(c: &CGroupContext, t: CGroupIoLimitType) -> Vec<(&str, u64)> {
    let limits = c
        .io_device_limits
        .iter()
        .map(|l| (l.path.as_str(), l.limits[t as usize]));
    limits
        .filter(|(_, limit)| *limit != CGROUP_IO_LIMIT_DEFAULTS[t as usize])
        .collect()
}

/// `a(iayu)`
fn property_get_ip_address_access(prefixes: &IndexSet<InAddrPrefix>) -> Vec<(i32, Vec<u8>, u32)> {
    let octets = |a: IpAddr| match a {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    };
    prefixes
        .iter()
        .map(|i| (i.family(), octets(i.address), i.prefixlen.into()))
        .collect()
}

/// `a(iiqq)`
fn property_get_socket_bind(items: &[CGroupSocketBindItem]) -> Vec<(i32, i32, u16, u16)> {
    items
        .iter()
        .map(|i| (i.address_family, i.ip_protocol, i.nr_ports, i.port_min))
        .collect()
}

fn property_get_blockio_ast() -> Vec<(&'static str, u64)> {
    Vec::new()
}

pub static BUS_CGROUP_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        cgroup_property!("Delegate", "b", |c| c.delegate),
        cgroup_property!("DelegateControllers", "as", |c| property_get_cgroup_mask(
            if c.delegate {
                c.delegate_controllers
            } else {
                CGroupMask::empty()
            }
        )),
        cgroup_property!("DelegateSubgroup", "s", |c| &c.delegate_subgroup),
        cgroup_property!("CPUWeight", "t", |c| c.cpu_weight),
        cgroup_property!("StartupCPUWeight", "t", |c| c.startup_cpu_weight),
        cgroup_property!("CPUQuotaPerSecUSec", "t", |c| c.cpu_quota_per_sec_usec),
        cgroup_property!("CPUQuotaPeriodUSec", "t", |c| c.cpu_quota_period_usec),
        cgroup_property!("AllowedCPUs", "ay", |c| cpu_set_to_dbus(&c.cpuset_cpus)),
        cgroup_property!("StartupAllowedCPUs", "ay", |c| cpu_set_to_dbus(
            &c.startup_cpuset_cpus
        )),
        cgroup_property!("AllowedMemoryNodes", "ay", |c| cpu_set_to_dbus(
            &c.cpuset_mems
        )),
        cgroup_property!("StartupAllowedMemoryNodes", "ay", |c| cpu_set_to_dbus(
            &c.startup_cpuset_mems
        )),
        cgroup_property!("CPUSetPartition", "s", |c| c
            .cpuset_partition
            .map(CpuSetPartition::as_str)),
        cgroup_property!("IOAccounting", "b", |c| c.io_accounting),
        cgroup_property!("IOWeight", "t", |c| c.io_weight),
        cgroup_property!("StartupIOWeight", "t", |c| c.startup_io_weight),
        cgroup_property!("IODeviceWeight", "a(st)", |c| c
            .io_device_weights
            .iter()
            .map(|w| (&w.path, w.weight))
            .collect::<Vec<_>>()),
        cgroup_property!("IOReadBandwidthMax", "a(st)", |c| {
            property_get_io_device_limits(c, CGroupIoLimitType::RbpsMax)
        }),
        cgroup_property!("IOWriteBandwidthMax", "a(st)", |c| {
            property_get_io_device_limits(c, CGroupIoLimitType::WbpsMax)
        }),
        cgroup_property!("IOReadIOPSMax", "a(st)", |c| property_get_io_device_limits(
            c,
            CGroupIoLimitType::RiopsMax
        )),
        cgroup_property!(
            "IOWriteIOPSMax",
            "a(st)",
            |c| property_get_io_device_limits(c, CGroupIoLimitType::WiopsMax)
        ),
        cgroup_property!("IODeviceLatencyTargetUSec", "a(st)", |c| c
            .io_device_latencies
            .iter()
            .map(|l| (&l.path, l.target_usec))
            .collect::<Vec<_>>()),
        cgroup_property!("MemoryAccounting", "b", |c| c.memory_accounting),
        cgroup_property!("MemoryMin", "t", |c| c.memory_min),
        cgroup_property!("MemoryLow", "t", |c| c.memory_low),
        cgroup_property!("StartupMemoryLow", "t", |c| c.startup_memory_low),
        cgroup_property!("MemoryHigh", "t", |c| c.memory_high),
        cgroup_property!("StartupMemoryHigh", "t", |c| c.startup_memory_high),
        cgroup_property!("MemoryMax", "t", |c| c.memory_max),
        cgroup_property!("StartupMemoryMax", "t", |c| c.startup_memory_max),
        cgroup_property!("MemorySwapMax", "t", |c| c.memory_swap_max),
        cgroup_property!("StartupMemorySwapMax", "t", |c| c.startup_memory_swap_max),
        cgroup_property!("MemoryZSwapMax", "t", |c| c.memory_zswap_max),
        cgroup_property!("StartupMemoryZSwapMax", "t", |c| c.startup_memory_zswap_max),
        cgroup_property!("MemoryZSwapWriteback", "b", |c| c.memory_zswap_writeback),
        cgroup_property!("DevicePolicy", "s", |c| c.device_policy.as_str()),
        cgroup_property!("DeviceAllow", "a(ss)", |c| c
            .device_allow
            .iter()
            .map(|a| (&a.path, cgroup_device_permissions_to_string(a.permissions)))
            .collect::<Vec<_>>()),
        cgroup_property!("TasksAccounting", "b", |c| c.tasks_accounting),
        cgroup_property!("TasksMax", "t", |c| cgroup_tasks_max_resolve(&c.tasks_max)),
        cgroup_property!("IPAccounting", "b", |c| c.ip_accounting),
        cgroup_property!("IPAddressAllow", "a(iayu)", |c| {
            property_get_ip_address_access(&c.ip_address_allow)
        }),
        cgroup_property!("IPAddressDeny", "a(iayu)", |c| {
            property_get_ip_address_access(&c.ip_address_deny)
        }),
        cgroup_property!("IPIngressFilterPath", "as", |c| &c.ip_filters_ingress),
        cgroup_property!("IPEgressFilterPath", "as", |c| &c.ip_filters_egress),
        cgroup_property!("DisableControllers", "as", |c| property_get_cgroup_mask(
            c.disable_controllers
        )),
        cgroup_property!("ManagedOOMSwap", "s", |c| c.moom_swap.as_str()),
        cgroup_property!("ManagedOOMMemoryPressure", "s", |c| c
            .moom_mem_pressure
            .as_str()),
        cgroup_property!("ManagedOOMMemoryPressureLimit", "u", |c| c
            .moom_mem_pressure_limit),
        cgroup_property!("ManagedOOMMemoryPressureDurationUSec", "t", |c| c
            .moom_mem_pressure_duration_usec),
        cgroup_property!("ManagedOOMPreference", "s", |c| c.moom_preference.as_str()),
        cgroup_property!("OOMRules", "as", |c| &c.moom_rules),
        cgroup_property!("BPFProgram", "a(ss)", |c| c
            .bpf_foreign_programs
            .iter()
            .map(|p| (
                bpf_cgroup_attach_type_to_string(p.attach_type),
                &p.bpffs_path
            ))
            .collect::<Vec<_>>()),
        cgroup_property!("SocketBindAllow", "a(iiqq)", |c| property_get_socket_bind(
            &c.socket_bind_allow
        )),
        cgroup_property!("SocketBindDeny", "a(iiqq)", |c| property_get_socket_bind(
            &c.socket_bind_deny
        )),
        cgroup_property!("RestrictNetworkInterfaces", "(bas)", |c| (
            c.restrict_network_interfaces_is_allow_list,
            c.restrict_network_interfaces.iter().collect::<Vec<_>>()
        )),
        cgroup_property!("BindNetworkInterface", "s", |c| &c.bind_network_interface),
        cgroup_property!("MemoryPressureWatch", "s", |c| c.pressure[MEMORY]
            .watch
            .map(CGroupPressureWatch::as_str)),
        cgroup_property!("MemoryPressureThresholdUSec", "t", |c| c.pressure[MEMORY]
            .threshold_usec),
        cgroup_property!("CPUPressureWatch", "s", |c| c.pressure[CPU]
            .watch
            .map(CGroupPressureWatch::as_str)),
        cgroup_property!("CPUPressureThresholdUSec", "t", |c| c.pressure[CPU]
            .threshold_usec),
        cgroup_property!("IOPressureWatch", "s", |c| c.pressure[IO]
            .watch
            .map(CGroupPressureWatch::as_str)),
        cgroup_property!("IOPressureThresholdUSec", "t", |c| c.pressure[IO]
            .threshold_usec),
        cgroup_property!("NFTSet", "a(iiss)", |c| c
            .nft_set_context
            .iter()
            .map(|s| (s.source as i32, s.nfproto, &s.table, &s.set))
            .collect::<Vec<_>>()),
        cgroup_property!("CoredumpReceive", "b", |c| c.coredump_receive),
        // What was there for cgroup v1
        cgroup_property!("MemoryLimit", "t", |_c| u64::MAX, OBSOLETE),
        cgroup_property!("CPUShares", "t", |_c| u64::MAX, OBSOLETE),
        cgroup_property!("StartupCPUShares", "t", |_c| u64::MAX, OBSOLETE),
        cgroup_property!("BlockIOAccounting", "b", |_c| false, OBSOLETE),
        cgroup_property!("BlockIOWeight", "t", |_c| u64::MAX, OBSOLETE),
        cgroup_property!("StartupBlockIOWeight", "t", |_c| u64::MAX, OBSOLETE),
        cgroup_property!(
            "BlockIODeviceWeight",
            "a(st)",
            |_c| property_get_blockio_ast(),
            OBSOLETE
        ),
        cgroup_property!(
            "BlockIOReadBandwidth",
            "a(st)",
            |_c| property_get_blockio_ast(),
            OBSOLETE
        ),
        cgroup_property!(
            "BlockIOWriteBandwidth",
            "a(st)",
            |_c| property_get_blockio_ast(),
            OBSOLETE
        ),
        // Since Linux 4.15 this needs no controller, so it is available everywhere.
        cgroup_property!("CPUAccounting", "b", |_c| true, OBSOLETE),
        // Since Linux 5.7 the kernel does this if the hierarchy is mounted with memory_recursiveprot.
        cgroup_property!("DefaultMemoryMin", "t", |_c| 0u64, OBSOLETE),
        cgroup_property!("DefaultMemoryLow", "t", |_c| 0u64, OBSOLETE),
        cgroup_property!("DefaultStartupMemoryLow", "t", |_c| 0u64, OBSOLETE),
    ],
);

fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

fn write_setting(m: &mut Manager, u: UnitIdx, flags: UnitWriteFlags, name: &str, setting: &str) {
    // Failures have been logged, and the unit works without its file.
    let _ = unit_write_setting(m, u, flags, name, setting);
}

fn check_can_delegate(m: &Manager, u: UnitIdx) -> BusResult {
    if unit_vtable(m, u).can_delegate {
        Ok(())
    } else {
        Err(invalid_args("Delegation not available for unit type"))
    }
}

fn set_transient_controllers(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let is_delegate = name == "DelegateControllers";
    if is_delegate {
        check_can_delegate(m, u)?;
    }

    let mut mask = CGroupMask::empty();
    for t in message.read::<Vec<&str>>()? {
        let cc = CGroupController::from_string(t)
            .ok_or_else(|| invalid_args(format!("Unknown cgroup controller '{t}'")))?;
        mask |= cc.mask();
    }

    if !flags.is_noop() {
        let c = m[u].cgroup_mut();
        let controllers = if is_delegate {
            c.delegate = true;
            &mut c.delegate_controllers
        } else {
            &mut c.disable_controllers
        };
        // An empty array resets.
        *controllers = if mask.is_empty() {
            mask
        } else {
            *controllers | mask
        };

        let setting = if is_delegate { "Delegate" } else { name };
        let setting = format!(
            "{setting}={}",
            cg_mask_to_string(mask).as_deref().unwrap_or("")
        );
        write_setting(m, u, flags, name, &setting);
    }
    Ok(true)
}

fn set_transient_ip_filter_path(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut CGroupContext) -> &mut Vec<String>,
) -> BusResult<bool> {
    static WARNED: AtomicBool = AtomicBool::new(false);

    let paths: Vec<&str> = message.read()?;
    if paths
        .iter()
        .any(|p| !path_is_normalized(p) || !path_is_absolute(p))
    {
        return Err(invalid_args(format!(
            "{name}= expects a normalized absolute path."
        )));
    }

    if !flags.is_noop() {
        let filters = field(m[u].cgroup_mut());
        if paths.is_empty() {
            filters.clear();
        }
        for path in paths {
            if !strv_contains(filters, path) {
                filters.push(path.into());
            }
        }
        let have_filters = !filters.is_empty();
        let mut buf = format!("{name}=\n");
        for entry in filters {
            let _ = writeln!(buf, "{name}={entry}");
        }

        unit_invalidate_cgroup_bpf_firewall(m, u);
        write_setting(m, u, flags, name, &buf);

        if have_filters && bpf_program_supported().is_err() {
            let level = if WARNED.swap(true, Ordering::Relaxed) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full!(
                level,
                "Transient unit {} configures an IP firewall with BPF, but the local system does not support \
                 BPF/cgroup firewalling with multiple filters.\n\
                 Starting this unit will fail! (This warning is only shown for the first started transient unit \
                 using IP firewalling.)",
                m[u].id
            );
        }
    }
    Ok(true)
}

fn set_transient_bpf_program(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let programs: Vec<(&str, &str)> = message.read()?;
    for (a, p) in &programs {
        let attach_type = bpf_cgroup_attach_type_from_string(a).ok_or_else(|| {
            invalid_args(format!(
                "{name} expects a valid BPF attach type, got '{a}'."
            ))
        })?;
        if !path_is_normalized(p) || !path_is_absolute(p) {
            return Err(invalid_args(format!(
                "{name}= expects a normalized absolute path."
            )));
        }
        if !flags.is_noop() {
            cgroup_context_add_bpf_foreign_program(m[u].cgroup_mut(), attach_type, p)?;
        }
    }

    if !flags.is_noop() {
        let c = m[u].cgroup_mut();
        if programs.is_empty() {
            c.bpf_foreign_programs.clear();
        }
        let mut buf = format!("{name}=\n");
        for p in &c.bpf_foreign_programs {
            let attach_type = bpf_cgroup_attach_type_to_string(p.attach_type).unwrap_or("");
            let _ = writeln!(buf, "{name}={attach_type}:{}", p.bpffs_path);
        }
        write_setting(m, u, flags, name, &buf);
    }
    Ok(true)
}

/// Properties that can only be set while a transient unit is being created, but for
/// `DisableControllers`.
fn bus_cgroup_set_transient_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let flags = flags | UnitWriteFlags::PRIVATE;

    match name {
        "Delegate" => {
            check_can_delegate(m, u)?;
            let b: bool = message.read()?;
            if !flags.is_noop() {
                let c = m[u].cgroup_mut();
                c.delegate = b;
                c.delegate_controllers = if b {
                    CGroupMask::DELEGATE
                } else {
                    CGroupMask::empty()
                };
                write_setting(m, u, flags, name, &format!("Delegate={}", yes_no(b)));
            }
            Ok(true)
        }

        "DelegateSubgroup" => {
            check_can_delegate(m, u)?;
            let s: &str = message.read()?;
            if !s.is_empty() && cg_needs_escape(s) {
                return Err(invalid_args(format!("Invalid control group name: {s}")));
            }
            if !flags.is_noop() {
                m[u].cgroup_mut().delegate_subgroup = empty_to_null(Some(s)).map(Into::into);
                write_setting(m, u, flags, name, &format!("DelegateSubgroup={s}"));
            }
            Ok(true)
        }

        "DelegateControllers" | "DisableControllers" => {
            set_transient_controllers(m, u, name, message, flags)
        }
        "IPIngressFilterPath" => {
            set_transient_ip_filter_path(m, u, name, message, flags, |c| &mut c.ip_filters_ingress)
        }
        "IPEgressFilterPath" => {
            set_transient_ip_filter_path(m, u, name, message, flags, |c| &mut c.ip_filters_egress)
        }
        "BPFProgram" => set_transient_bpf_program(m, u, name, message, flags),

        "MemoryPressureWatch" | "CPUPressureWatch" | "IOPressureWatch" => {
            let t: &str = message.read()?;
            let p = if t.is_empty() {
                None
            } else {
                let p = CGroupPressureWatch::from_string_with_boolean(t, CGroupPressureWatch::Yes);
                Some(p.ok_or(Errno::EINVAL)?)
            };
            if !flags.is_noop() {
                m[u].cgroup_mut().pressure[pressure_resource(name) as usize].watch = p;
                write_setting(
                    m,
                    u,
                    flags,
                    name,
                    &format!("{name}={}", p.map_or("", CGroupPressureWatch::as_str)),
                );
            }
            Ok(true)
        }

        "MemoryPressureThresholdUSec" | "CPUPressureThresholdUSec" | "IOPressureThresholdUSec" => {
            let t: u64 = message.read()?;
            if !flags.is_noop() {
                m[u].cgroup_mut().pressure[pressure_resource(name) as usize].threshold_usec = t;
                let value = if t == u64::MAX {
                    String::new()
                } else {
                    t.to_string()
                };
                write_setting(m, u, flags, name, &format!("{name}={value}"));
            }
            Ok(true)
        }

        "CoredumpReceive" => {
            check_can_delegate(m, u)?;
            let b: bool = message.read()?;
            if !flags.is_noop() {
                m[u].cgroup_mut().coredump_receive = b;
                write_setting(m, u, flags, name, &format!("CoredumpReceive={}", yes_no(b)));
            }
            Ok(true)
        }

        _ => Ok(false),
    }
}

fn pressure_resource(property: &str) -> PressureResource {
    if property.starts_with("Memory") {
        PressureResource::Memory
    } else if property.starts_with("CPU") {
        PressureResource::Cpu
    } else {
        PressureResource::Io
    }
}

fn out_of_range(name: &str) -> Error {
    invalid_args(format!("Value specified in {name} is out of range"))
}

fn bus_cgroup_set_boolean(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    mask: CGroupMask,
    field: fn(&mut CGroupContext) -> &mut bool,
) -> BusResult<bool> {
    let b: bool = message.read()?;
    if !flags.is_noop() {
        *field(m[u].cgroup_mut()) = b;
        unit_invalidate_cgroup(m, u, mask);
        write_setting(m, u, flags, name, &format!("{name}={}", yes_no(b)));
    }
    Ok(true)
}

fn cgroup_weight_is_ok(x: u64) -> bool {
    x == CGROUP_WEIGHT_INVALID || (CGROUP_WEIGHT_MIN..=CGROUP_WEIGHT_MAX).contains(&x)
}

fn bus_cgroup_set_io_weight(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut CGroupContext) -> &mut u64,
) -> BusResult<bool> {
    let v: u64 = message.read()?;
    if !cgroup_weight_is_ok(v) {
        return Err(out_of_range(name));
    }
    if !flags.is_noop() {
        *field(m[u].cgroup_mut()) = v;
        unit_invalidate_cgroup(m, u, CGroupMask::IO);
        let value = if v == CGROUP_WEIGHT_INVALID {
            String::new()
        } else {
            v.to_string()
        };
        write_setting(m, u, flags, name, &format!("{name}={value}"));
    }
    Ok(true)
}

fn bus_cgroup_set_cpu_weight(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut CGroupContext) -> &mut u64,
) -> BusResult<bool> {
    let v: u64 = message.read()?;
    if !cgroup_weight_is_ok(v) && v != CGROUP_WEIGHT_IDLE {
        return Err(out_of_range(name));
    }
    if !flags.is_noop() {
        *field(m[u].cgroup_mut()) = v;
        unit_invalidate_cgroup(m, u, CGroupMask::CPU);
        let value = match v {
            CGROUP_WEIGHT_INVALID => String::new(),
            CGROUP_WEIGHT_IDLE => "idle".into(),
            _ => v.to_string(),
        };
        write_setting(m, u, flags, name, &format!("{name}={value}"));
    }
    Ok(true)
}

fn limit_to_string(v: u64) -> String {
    if v == CGROUP_LIMIT_MAX {
        "infinity".into()
    } else {
        v.to_string()
    }
}

fn bus_cgroup_set_memory_limit(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    minimum: u64,
    field: fn(&mut CGroupContext) -> &mut u64,
) -> BusResult<bool> {
    let v: u64 = message.read()?;
    if v < minimum {
        return Err(out_of_range(name));
    }
    if !flags.is_noop() {
        *field(m[u].cgroup_mut()) = v;
        unit_invalidate_cgroup(m, u, CGroupMask::MEMORY);
        write_setting(m, u, flags, name, &format!("{name}={}", limit_to_string(v)));
    }
    Ok(true)
}

/// Relative to the physical memory. The name of the property ends in "Scale".
fn bus_cgroup_set_memory_limit_scale(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    minimum: u64,
    field: fn(&mut CGroupContext) -> &mut u64,
) -> BusResult<bool> {
    let raw: u32 = message.read()?;
    let v = physical_memory_scale(raw.into(), u32::MAX.into());
    if v < minimum || v == u64::MAX {
        return Err(out_of_range(name));
    }
    if !flags.is_noop() {
        *field(m[u].cgroup_mut()) = v;
        unit_invalidate_cgroup(m, u, CGroupMask::MEMORY);
        let setting = name.strip_suffix("Scale").unwrap_or(name);
        let value = format_permyriad_as_percent(uint32_scale_to_permyriad(raw));
        write_setting(m, u, flags, name, &format!("{setting}={value}"));
    }
    Ok(true)
}

fn bus_cgroup_set_tasks_max(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let v: u64 = message.read()?;
    if v < 1 {
        return Err(out_of_range(name));
    }
    if !flags.is_noop() {
        m[u].cgroup_mut().tasks_max = CGroupTasksMax { value: v, scale: 0 };
        unit_invalidate_cgroup(m, u, CGroupMask::PIDS);
        write_setting(m, u, flags, name, &format!("{name}={}", limit_to_string(v)));
    }
    Ok(true)
}

fn bus_cgroup_set_tasks_max_scale(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let v: u32 = message.read()?;
    if v < 1 || v == u32::MAX {
        return Err(out_of_range(name));
    }
    if !flags.is_noop() {
        m[u].cgroup_mut().tasks_max = CGroupTasksMax {
            value: v.into(),
            scale: u32::MAX.into(),
        };
        unit_invalidate_cgroup(m, u, CGroupMask::PIDS);
        let value = format_permyriad_as_percent(uint32_scale_to_permyriad(v));
        write_setting(m, u, flags, name, &format!("TasksMax={value}"));
    }
    Ok(true)
}

fn set_cpu_quota(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let v: u64 = message.read()?;
    if v == 0 {
        return Err(invalid_args("CPUQuotaPerSecUSec= value out of range"));
    }
    if !flags.is_noop() {
        m[u].cgroup_mut().cpu_quota_per_sec_usec = v;
        if let Some(crt) = &mut m[u].cgroup_runtime {
            crt.warned_clamping_cpu_quota_period = false;
        }
        unit_invalidate_cgroup(m, u, CGroupMask::CPU);
        let value = if v == USEC_INFINITY {
            String::new()
        } else {
            format!("{}.{:02}%", v / 10000, (v % 10000) / 100)
        };
        write_setting(m, u, flags, "CPUQuota", &format!("CPUQuota={value}"));
    }
    Ok(true)
}

fn set_cpu_quota_period(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let v: u64 = message.read()?;
    if !flags.is_noop() {
        m[u].cgroup_mut().cpu_quota_period_usec = v;
        if let Some(crt) = &mut m[u].cgroup_runtime {
            crt.warned_clamping_cpu_quota_period = false;
        }
        unit_invalidate_cgroup(m, u, CGroupMask::CPU);
        let value = if v == USEC_INFINITY {
            String::new()
        } else {
            format_timespan(v, 1)
        };
        write_setting(
            m,
            u,
            flags,
            "CPUQuotaPeriodSec",
            &format!("CPUQuotaPeriodSec={value}"),
        );
    }
    Ok(true)
}

fn set_cpuset(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut CGroupContext) -> &mut CpuSet,
) -> BusResult<bool> {
    let new_set = cpu_set_from_dbus(message.read()?)?;
    if !flags.is_noop() {
        let setstr = cpu_set_to_range_string(&new_set);
        *field(m[u].cgroup_mut()) = new_set;
        unit_invalidate_cgroup(m, u, CGroupMask::CPUSET);
        write_setting(m, u, flags, name, &format!("{name}=\n{name}={setstr}"));
    }
    Ok(true)
}

/// Upstream has the arguments of this message the wrong way round, too.
fn path_is_not_normalized(name: &str, path: &str) -> Error {
    invalid_args(format!(
        "Path '{name}' specified in {path}= is not normalized."
    ))
}

fn set_io_device_limits(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    iol_type: CGroupIoLimitType,
) -> BusResult<bool> {
    let t = iol_type as usize;
    let limits: Vec<(&str, u64)> = message.read()?;
    if let Some((path, _)) = limits.iter().find(|(path, _)| !path_is_normalized(path)) {
        return Err(path_is_not_normalized(name, path));
    }

    if !flags.is_noop() {
        let list = &mut m[u].cgroup_mut().io_device_limits;
        if limits.is_empty() {
            list.iter_mut()
                .for_each(|a| a.limits[t] = CGROUP_IO_LIMIT_DEFAULTS[t]);
        }
        for (path, limit) in limits {
            match list.iter_mut().find(|b| path_equal(path, &b.path)) {
                Some(a) => a.limits[t] = limit,
                None => {
                    let mut a = CGroupIoDeviceLimit {
                        path: path.into(),
                        limits: CGROUP_IO_LIMIT_DEFAULTS,
                    };
                    a.limits[t] = limit;
                    list.push(a);
                }
            }
        }

        let mut buf = format!("{name}=\n");
        for a in list
            .iter()
            .filter(|a| a.limits[t] != CGROUP_IO_LIMIT_DEFAULTS[t])
        {
            let _ = writeln!(buf, "{name}={} {}", a.path, a.limits[t]);
        }
        unit_invalidate_cgroup(m, u, CGroupMask::IO);
        write_setting(m, u, flags, name, &buf);
    }
    Ok(true)
}

fn set_io_device_weight(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let weights: Vec<(&str, u64)> = message.read()?;
    for (path, weight) in &weights {
        if !path_is_normalized(path) {
            return Err(path_is_not_normalized(name, path));
        }
        if !cgroup_weight_is_ok(*weight) || *weight == CGROUP_WEIGHT_INVALID {
            return Err(invalid_args("IODeviceWeight= value out of range"));
        }
    }

    if !flags.is_noop() {
        let list = &mut m[u].cgroup_mut().io_device_weights;
        if weights.is_empty() {
            list.clear();
        }
        for (path, weight) in weights {
            match list.iter_mut().find(|b| path_equal(&b.path, path)) {
                Some(a) => a.weight = weight,
                None => list.push(CGroupIoDeviceWeight {
                    path: path.into(),
                    weight,
                }),
            }
        }

        let mut buf = String::from("IODeviceWeight=\n");
        for a in list {
            let _ = writeln!(buf, "IODeviceWeight={} {}", a.path, a.weight);
        }
        unit_invalidate_cgroup(m, u, CGroupMask::IO);
        write_setting(m, u, flags, name, &buf);
    }
    Ok(true)
}

fn set_io_device_latency(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let latencies: Vec<(&str, u64)> = message.read()?;
    if let Some((path, _)) = latencies.iter().find(|(path, _)| !path_is_normalized(path)) {
        return Err(path_is_not_normalized(name, path));
    }

    if !flags.is_noop() {
        let list = &mut m[u].cgroup_mut().io_device_latencies;
        if latencies.is_empty() {
            list.clear();
        }
        for (path, target_usec) in latencies {
            match list.iter_mut().find(|b| path_equal(&b.path, path)) {
                Some(a) => a.target_usec = target_usec,
                None => list.push(CGroupIoDeviceLatency {
                    path: path.into(),
                    target_usec,
                }),
            }
        }

        let mut buf = String::from("IODeviceLatencyTargetSec=\n");
        for a in list {
            let _ = writeln!(
                buf,
                "IODeviceLatencyTargetSec={} {}",
                a.path,
                format_timespan(a.target_usec, 1)
            );
        }
        unit_invalidate_cgroup(m, u, CGroupMask::IO);
        write_setting(m, u, flags, name, &buf);
    }
    Ok(true)
}

fn set_cpuset_partition(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let partition_str: &str = message.read()?;
    let p = if partition_str.is_empty() {
        None
    } else {
        let p = CpuSetPartition::from_string(partition_str);
        Some(p.ok_or_else(|| {
            invalid_args(format!("Invalid CPUSetPartition value: {partition_str}"))
        })?)
    };
    if !flags.is_noop() {
        m[u].cgroup_mut().cpuset_partition = p;
        unit_invalidate_cgroup(m, u, CGroupMask::CPUSET);
        write_setting(m, u, flags, name, &format!("{name}={partition_str}"));
    }
    Ok(true)
}

fn set_device_allow(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let devices: Vec<(&str, &str)> = message.read()?;
    for (path, rwm) in &devices {
        if !valid_device_allow_pattern(path) || chars_intersect(path, " \t\n\r") {
            return Err(invalid_args("DeviceAllow= requires device node or pattern"));
        }
        let p = if rwm.is_empty() {
            CGroupDevicePermissions::all()
        } else {
            cgroup_device_permissions_from_string(rwm)
                .ok_or_else(|| invalid_args("DeviceAllow= requires combination of rwm flags"))?
        };
        if !flags.is_noop() {
            cgroup_context_add_or_update_device_allow(m[u].cgroup_mut(), path, p);
        }
    }

    if !flags.is_noop() {
        let list = &mut m[u].cgroup_mut().device_allow;
        if devices.is_empty() {
            list.clear();
        }
        let mut buf = String::from("DeviceAllow=\n");
        for a in list {
            let _ = writeln!(
                buf,
                "DeviceAllow={} {}",
                a.path,
                cgroup_device_permissions_to_string(a.permissions)
            );
        }
        unit_invalidate_cgroup(m, u, CGroupMask::BPF_DEVICES);
        write_setting(m, u, flags, name, &buf);
    }
    Ok(true)
}

fn set_ip_address_access(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut CGroupContext) -> (&mut IndexSet<InAddrPrefix>, &mut bool),
) -> BusResult<bool> {
    let mut new_prefixes = IndexSet::new();
    let mut n = 0;

    if !message.enter_container(b'a', Some("(iayu)"))? {
        return Err(Errno::ENXIO.into());
    }
    while message.enter_container(b'r', Some("iayu"))? {
        let address = bus_message_read_in_addr_auto(message)?;
        let prefixlen: u32 = message.read()?;
        let prefix = u8::try_from(prefixlen)
            .ok()
            .filter(|l| usize::from(*l) <= in_addr_size(address) * 8);
        let prefix = prefix
            .map(|prefixlen| InAddrPrefix { address, prefixlen })
            .ok_or_else(|| {
                let family = if address.is_ipv4() {
                    libc::AF_INET
                } else {
                    libc::AF_INET6
                };
                let family = af_to_name(family).unwrap_or("");
                invalid_args(format!(
                    "Prefix length {prefixlen} too large for address family {family}."
                ))
            })?;
        in_addr_prefix_add(&mut new_prefixes, &prefix);
        message.exit_container()?;
        n += 1;
    }
    message.exit_container()?;

    if !flags.is_noop() {
        let (prefixes, reduced) = field(m[u].cgroup_mut());
        let mut buf = format!("{name}=\n");
        if n == 0 {
            *reduced = true;
            prefixes.clear();
        } else {
            *reduced = false;
            in_addr_prefixes_merge(prefixes, &new_prefixes);
            for p in &*prefixes {
                let _ = writeln!(buf, "{name}={p}");
            }
        }
        unit_invalidate_cgroup_bpf_firewall(m, u);
        write_setting(m, u, flags, name, &buf);
    }
    Ok(true)
}

fn check_can_set_managed_oom(m: &Manager, u: UnitIdx, name: &str) -> BusResult {
    if unit_vtable(m, u).can_set_managed_oom {
        Ok(())
    } else {
        Err(invalid_args(format!(
            "Cannot set {name} for this unit type"
        )))
    }
}

/// oomd only looks at the limit and duration if killing for pressure is enabled.
fn send_managed_oom_pressure_update(m: &mut Manager, u: UnitIdx) {
    if m[u].cgroup().moom_mem_pressure == ManagedOomMode::Kill {
        let _ = manager_varlink_send_managed_oom_update(m, u);
    }
}

fn set_managed_oom_mode(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut CGroupContext) -> &mut ManagedOomMode,
) -> BusResult<bool> {
    check_can_set_managed_oom(m, u, name)?;
    let mode: &str = message.read()?;
    let v = ManagedOomMode::from_string(mode).ok_or(Errno::EINVAL)?;
    if !flags.is_noop() {
        *field(m[u].cgroup_mut()) = v;
        write_setting(m, u, flags, name, &format!("{name}={mode}"));
    }
    let _ = manager_varlink_send_managed_oom_update(m, u);
    Ok(true)
}

fn set_managed_oom_memory_pressure_limit(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    check_can_set_managed_oom(m, u, name)?;
    let v: u32 = message.read()?;
    if !flags.is_noop() {
        m[u].cgroup_mut().moom_mem_pressure_limit = v;
        let value = format_permyriad_as_percent(uint32_scale_to_permyriad(v));
        write_setting(
            m,
            u,
            flags,
            name,
            &format!("ManagedOOMMemoryPressureLimit={value}"),
        );
    }
    send_managed_oom_pressure_update(m, u);
    Ok(true)
}

fn set_managed_oom_memory_pressure_duration(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    check_can_set_managed_oom(m, u, name)?;
    let t: u64 = message.read()?;
    if t < USEC_PER_SEC {
        let text = format!(
            "{name}= must be at least 1s, got {}",
            format_timespan(t, USEC_PER_SEC)
        );
        return Err(invalid_args(text));
    }
    if !flags.is_noop() {
        m[u].cgroup_mut().moom_mem_pressure_duration_usec = t;
        let value = if t == USEC_INFINITY {
            String::new()
        } else {
            format_timespan(t, 1)
        };
        write_setting(
            m,
            u,
            flags,
            name,
            &format!("ManagedOOMMemoryPressureDurationSec={value}"),
        );
    }
    send_managed_oom_pressure_update(m, u);
    Ok(true)
}

fn set_oom_rules(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    check_can_set_managed_oom(m, u, name)?;
    let mut oom_rules: Vec<String> = message.read()?;
    if let Some(rule) = oom_rules
        .iter()
        .find(|r| !string_is_safe(r, StringSafeFlags::FILENAME))
    {
        return Err(invalid_args(format!("Invalid rule name: {rule}")));
    }
    strv_uniq(&mut oom_rules);

    if !flags.is_noop() {
        let setting = format!("OOMRules=\nOOMRules={}", strv_join(&oom_rules, " "));
        m[u].cgroup_mut().moom_rules = oom_rules;
        write_setting(m, u, flags, name, &setting);
        let _ = manager_varlink_send_managed_oom_update(m, u);
    }
    Ok(true)
}

fn set_socket_bind(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut CGroupContext) -> &mut Vec<CGroupSocketBindItem>,
) -> BusResult<bool> {
    let items: Vec<(i32, i32, u16, u16)> = message.read()?;
    for (family, ip_protocol, nr_ports, port_min) in &items {
        let problem = if !matches!(*family, libc::AF_UNSPEC | libc::AF_INET | libc::AF_INET6) {
            "INET or INET6 family, if specified."
        } else if !matches!(*ip_protocol, 0 | libc::IPPROTO_TCP | libc::IPPROTO_UDP) {
            "TCP or UDP protocol, if specified."
        } else if u32::from(*port_min) + u32::from(*nr_ports) > 1 << 16 {
            "maximum port value lesser than 65536."
        } else if *port_min == 0 && *nr_ports != 0 {
            "port range starting with positive value."
        } else {
            continue;
        };
        return Err(invalid_args(format!("{name}= expects {problem}")));
    }

    if !flags.is_noop() {
        if !items.is_empty() && !m.cgroup_supported.contains(CGroupMask::BPF_SOCKET_BIND) {
            log_debug!(
                "Unit {} configures source compiled BPF programs but the local system does not support that.\n\
                 Starting this unit will fail!",
                m[u].id
            );
        }

        let list = field(m[u].cgroup_mut());
        let mut buf = String::new();
        if items.is_empty() {
            list.clear();
            buf = format!("{name}=\n");
        } else {
            for (address_family, ip_protocol, nr_ports, port_min) in items {
                list.insert(
                    0,
                    CGroupSocketBindItem {
                        address_family,
                        ip_protocol,
                        nr_ports,
                        port_min,
                    },
                );
            }
            for item in list {
                let _ = writeln!(buf, "{name}={}", cgroup_socket_bind_item_to_string(item));
            }
        }
        write_setting(m, u, flags, name, &buf);
    }
    Ok(true)
}

fn set_restrict_network_interfaces(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let (is_allow_list, l): (bool, Vec<&str>) = message.read()?;
    if flags.is_noop() {
        return Ok(true);
    }

    let c = m[u].cgroup_mut();
    if l.is_empty() {
        c.restrict_network_interfaces_is_allow_list = false;
        c.restrict_network_interfaces.clear();
        write_setting(m, u, flags, name, &format!("{name}="));
        return Ok(true);
    }

    if c.restrict_network_interfaces.is_empty() {
        c.restrict_network_interfaces_is_allow_list = is_allow_list;
    }
    for s in &l {
        if !ifname_valid_full(s, IfnameValidFlags::ALTERNATIVE) {
            log_warning!("Invalid interface name, ignoring: {s}");
            continue;
        }
        if c.restrict_network_interfaces_is_allow_list != is_allow_list {
            c.restrict_network_interfaces.shift_remove(*s);
        } else {
            c.restrict_network_interfaces.insert((*s).into());
        }
    }

    let setting = format!(
        "{name}={}{}",
        if is_allow_list { "" } else { "~" },
        strv_join(&l, " ")
    );
    write_setting(m, u, flags, name, &setting);
    Ok(true)
}

fn set_nft_set(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let sets: Vec<(i32, i32, &str, &str)> = message.read()?;
    for (source, nfproto, table, set) in &sets {
        let source = [
            NftSetSource::Cgroup,
            NftSetSource::User,
            NftSetSource::Group,
        ]
        .into_iter()
        .find(|s| *s as i32 == *source)
        .ok_or_else(|| invalid_args(format!("Invalid source {source}.")))?;
        let nfproto_name = nfproto_to_string(*nfproto)
            .ok_or_else(|| invalid_args(format!("Invalid protocol {nfproto}.")))?;
        if !nft_identifier_valid(table) {
            return Err(invalid_args(format!(
                "Invalid NFT table name {}.",
                cescape(table)
            )));
        }
        if !nft_identifier_valid(set) {
            return Err(invalid_args(format!(
                "Invalid NFT set name {}.",
                cescape(set)
            )));
        }

        if !flags.is_noop() {
            let nft_set = NftSet {
                source,
                nfproto: *nfproto,
                table: (*table).into(),
                set: (*set).into(),
            };
            m[u].cgroup_mut().nft_set_context.push(nft_set);
            let setting = format!("{name}={source}:{nfproto_name}:{table}:{set}");
            write_setting(
                m,
                u,
                flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
                name,
                &setting,
            );
        }
    }

    if sets.is_empty() && !flags.is_noop() {
        m[u].cgroup_mut().nft_set_context.clear();
        write_setting(m, u, flags, name, &format!("{name}="));
    }
    Ok(true)
}

/// Reads the value from `message` and stores it, if there is a property of that name that can be set
/// at this time. Most of them can be set at any time.
#[expect(
    clippy::too_many_lines,
    reason = "a table of all properties, upstream's function of the same name is six times as long"
)]
pub fn bus_cgroup_set_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let flags = flags | UnitWriteFlags::PRIVATE;

    macro_rules! boolean {
        ($mask:ident, $field:ident) => {
            bus_cgroup_set_boolean(m, u, name, message, flags, CGroupMask::$mask, |c| {
                &mut c.$field
            })
        };
    }
    macro_rules! limit {
        ($minimum:literal, $field:ident) => {
            bus_cgroup_set_memory_limit(m, u, name, message, flags, $minimum, |c| &mut c.$field)
        };
        // Upstream sets the second field even if the value is only being checked.
        ($minimum:literal, $field:ident, $is_set:ident) => {{
            limit!($minimum, $field)?;
            m[u].cgroup_mut().$is_set = true;
            Ok(true)
        }};
    }
    macro_rules! limit_scale {
        ($minimum:literal, $field:ident) => {
            bus_cgroup_set_memory_limit_scale(m, u, name, message, flags, $minimum, |c| {
                &mut c.$field
            })
        };
    }

    match name {
        "CPUWeight" => bus_cgroup_set_cpu_weight(m, u, name, message, flags, |c| &mut c.cpu_weight),
        "StartupCPUWeight" => {
            bus_cgroup_set_cpu_weight(m, u, name, message, flags, |c| &mut c.startup_cpu_weight)
        }
        "IOAccounting" => boolean!(IO, io_accounting),
        "IOWeight" => bus_cgroup_set_io_weight(m, u, name, message, flags, |c| &mut c.io_weight),
        "StartupIOWeight" => {
            bus_cgroup_set_io_weight(m, u, name, message, flags, |c| &mut c.startup_io_weight)
        }
        "MemoryAccounting" => boolean!(MEMORY, memory_accounting),
        "MemoryMin" => limit!(0, memory_min),
        "MemoryLow" => limit!(0, memory_low),
        "StartupMemoryLow" => limit!(0, startup_memory_low, startup_memory_low_set),
        "MemoryHigh" => limit!(1, memory_high),
        "StartupMemoryHigh" => limit!(1, startup_memory_high, startup_memory_high_set),
        "MemorySwapMax" => limit!(0, memory_swap_max),
        "StartupMemorySwapMax" => limit!(0, startup_memory_swap_max, startup_memory_swap_max_set),
        "MemoryZSwapMax" => limit!(0, memory_zswap_max),
        "StartupMemoryZSwapMax" => {
            limit!(0, startup_memory_zswap_max, startup_memory_zswap_max_set)
        }
        "MemoryMax" => limit!(1, memory_max),
        "StartupMemoryMax" => limit!(1, startup_memory_max, startup_memory_max_set),
        "MemoryMinScale" => limit_scale!(0, memory_min),
        "MemoryLowScale" => limit_scale!(0, memory_low),
        "MemoryHighScale" => limit_scale!(1, memory_high),
        "MemorySwapMaxScale" => limit_scale!(0, memory_swap_max),
        "MemoryZSwapMaxScale" => limit_scale!(0, memory_zswap_max),
        "MemoryMaxScale" => limit_scale!(1, memory_max),
        "MemoryZSwapWriteback" => boolean!(MEMORY, memory_zswap_writeback),
        "TasksAccounting" => boolean!(PIDS, tasks_accounting),
        "TasksMax" => bus_cgroup_set_tasks_max(m, u, name, message, flags),
        "TasksMaxScale" => bus_cgroup_set_tasks_max_scale(m, u, name, message, flags),
        "CPUQuotaPerSecUSec" => set_cpu_quota(m, u, message, flags),
        "CPUQuotaPeriodUSec" => set_cpu_quota_period(m, u, message, flags),
        "AllowedCPUs" => set_cpuset(m, u, name, message, flags, |c| &mut c.cpuset_cpus),
        "StartupAllowedCPUs" => {
            set_cpuset(m, u, name, message, flags, |c| &mut c.startup_cpuset_cpus)
        }
        "AllowedMemoryNodes" => set_cpuset(m, u, name, message, flags, |c| &mut c.cpuset_mems),
        "StartupAllowedMemoryNodes" => {
            set_cpuset(m, u, name, message, flags, |c| &mut c.startup_cpuset_mems)
        }
        "IODeviceWeight" => set_io_device_weight(m, u, name, message, flags),
        "IODeviceLatencyTargetUSec" => set_io_device_latency(m, u, name, message, flags),
        "DevicePolicy" => {
            let policy: &str = message.read()?;
            let p = CGroupDevicePolicy::from_string(policy).ok_or(Errno::EINVAL)?;
            if !flags.is_noop() {
                m[u].cgroup_mut().device_policy = p;
                unit_invalidate_cgroup(m, u, CGroupMask::BPF_DEVICES);
                write_setting(m, u, flags, name, &format!("DevicePolicy={policy}"));
            }
            Ok(true)
        }
        "CPUSetPartition" => set_cpuset_partition(m, u, name, message, flags),
        "DeviceAllow" => set_device_allow(m, u, name, message, flags),
        "IPAccounting" => {
            let b: bool = message.read()?;
            if !flags.is_noop() {
                m[u].cgroup_mut().ip_accounting = b;
                unit_invalidate_cgroup_bpf_firewall(m, u);
                write_setting(m, u, flags, name, &format!("IPAccounting={}", yes_no(b)));
            }
            Ok(true)
        }
        "IPAddressAllow" => set_ip_address_access(m, u, name, message, flags, |c| {
            (&mut c.ip_address_allow, &mut c.ip_address_allow_reduced)
        }),
        "IPAddressDeny" => set_ip_address_access(m, u, name, message, flags, |c| {
            (&mut c.ip_address_deny, &mut c.ip_address_deny_reduced)
        }),
        "ManagedOOMSwap" => set_managed_oom_mode(m, u, name, message, flags, |c| &mut c.moom_swap),
        "ManagedOOMMemoryPressure" => {
            set_managed_oom_mode(m, u, name, message, flags, |c| &mut c.moom_mem_pressure)
        }
        "ManagedOOMMemoryPressureLimit" => {
            set_managed_oom_memory_pressure_limit(m, u, name, message, flags)
        }
        "ManagedOOMMemoryPressureDurationUSec" => {
            set_managed_oom_memory_pressure_duration(m, u, name, message, flags)
        }
        "ManagedOOMPreference" => {
            let pref: &str = message.read()?;
            let p = ManagedOomPreference::from_string(pref).ok_or(Errno::EINVAL)?;
            if !flags.is_noop() {
                m[u].cgroup_mut().moom_preference = p;
                write_setting(m, u, flags, name, &format!("ManagedOOMPreference={pref}"));
            }
            Ok(true)
        }
        "OOMRules" => set_oom_rules(m, u, name, message, flags),
        "SocketBindAllow" => {
            set_socket_bind(m, u, name, message, flags, |c| &mut c.socket_bind_allow)
        }
        "SocketBindDeny" => {
            set_socket_bind(m, u, name, message, flags, |c| &mut c.socket_bind_deny)
        }
        "RestrictNetworkInterfaces" => set_restrict_network_interfaces(m, u, name, message, flags),
        "BindNetworkInterface" => {
            let s: &str = message.read()?;
            if !s.is_empty() && !ifname_valid_full(s, IfnameValidFlags::ALTERNATIVE) {
                return Err(invalid_args(format!("Invalid interface name: {s}")));
            }
            if !flags.is_noop()
                && free_and_strdup(
                    &mut m[u].cgroup_mut().bind_network_interface,
                    empty_to_null(Some(s)),
                )
            {
                write_setting(m, u, flags, name, &format!("BindNetworkInterface={s}"));
            }
            Ok(true)
        }
        "NFTSet" => set_nft_set(m, u, name, message, flags),

        // Of cgroup v1, and what the table of properties says about the last ones.
        "MemoryLimit"
        | "MemoryLimitScale"
        | "CPUShares"
        | "StartupCPUShares"
        | "BlockIOAccounting"
        | "BlockIOWeight"
        | "StartupBlockIOWeight"
        | "BlockIODeviceWeight"
        | "BlockIOReadBandwidth"
        | "BlockIOWriteBandwidth"
        | "CPUAccounting"
        | "DefaultMemoryMin"
        | "DefaultMemoryMinScale"
        | "DefaultMemoryLow"
        | "DefaultMemoryLowScale"
        | "DefaultStartupMemoryLow" => {
            message.skip(None)?;
            Ok(true)
        }

        _ => {
            if let Some(iol_type) = CGroupIoLimitType::from_string(name) {
                return set_io_device_limits(m, u, name, message, flags, iol_type);
            }
            if name == "DisableControllers"
                || (m[u].transient && m[u].load_state == UnitLoadState::Stub)
            {
                return bus_cgroup_set_transient_property(m, u, name, message, flags);
            }
            Ok(false)
        }
    }
}
