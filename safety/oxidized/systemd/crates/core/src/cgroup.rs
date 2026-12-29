//! `src/core/cgroup.c`: resource control, systemd.resource-control(5).

use std::fmt::Write;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use bitflags::bitflags;
use indexmap::{IndexMap, IndexSet};
use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, stat};
use sd_basic::af_list::af_to_ipv4_ipv6;
use sd_basic::blockdev_util::{
    block_get_originating, block_get_whole_disk, btrfs_get_block_device_at,
};
use sd_basic::cgroup_util::{
    CGroupController, CGroupFlags, CGroupMask, bfq_weight, cg_attach, cg_create,
    cg_create_and_attach, cg_enable, cg_enumerate_processes, cg_escape, cg_get_attribute,
    cg_get_attribute_as_uint64, cg_get_keyed_attribute, cg_get_keyed_attribute_uint64, cg_get_path,
    cg_get_xattr, cg_is_empty, cg_mask_from_string, cg_mask_supported_subtree, cg_mask_to_string,
    cg_migrate, cg_pid_get_path, cg_pidref_get_path, cg_read_pidref, cg_remove_xattr,
    cg_set_attribute, cg_set_xattr, cg_slice_to_path, cg_trim,
};
use sd_basic::cpu_set_util::{CpuSet, cpu_set_to_range_string, parse_cpu_set};
use sd_basic::devnum_util::{device_path_parse_major_minor, format_devnum};
use sd_basic::errno::{
    errno_is_fs_write_refused, errno_is_not_supported, errno_is_privilege, errno_is_transient,
    errno_is_xattr_absent, strerror,
};
use sd_basic::extract_word::{ExtractFlags, extract_many_words};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fdset::FdSet;
use sd_basic::fileio::{WriteStringFileFlags, read_full_file_string, write_string_file};
use sd_basic::format_util::format_bytes;
use sd_basic::in_addr_util::{InAddrPrefix, in_addr_prefix_to_string};
use sd_basic::inotify_util::{INOTIFY_EVENT_MAX, inotify_add_watch, inotify_events, inotify_init1};
use sd_basic::ip_protocol_list::ip_protocol_to_tcp_udp;
use sd_basic::limits_util::{physical_memory, system_tasks_max, system_tasks_max_scale};
use sd_basic::log::{LOG_DEBUG, LOG_INFO, LOG_NOTICE, LOG_WARNING};
use sd_basic::mountpoint_util::path_to_handle_u64;
use sd_basic::parse_util::{parse_tristate, safe_atou64};
use sd_basic::path_util::{
    PathStartsWithFlags, empty_or_root, empty_to_root, path_equal, path_is_absolute,
    path_is_normalized, path_join, path_startswith, path_startswith_full,
};
use sd_basic::percent_util::{format_permyriad_as_percent, uint32_scale_to_permyriad};
use sd_basic::pidref::{PidRef, pidref_equal, pidref_is_self, pidref_is_set, pidref_verify};
use sd_basic::process_util::{TASKS_MAX, pidref_is_my_child};
use sd_basic::procfs_util::{
    procfs_cpu_get_usage, procfs_memory_get_used, procfs_tasks_get_current, procfs_tasks_set_limit,
};
use sd_basic::sd_messages::{SD_MESSAGE_UNIT_OOMD_KILL, SD_MESSAGE_UNIT_OUT_OF_MEMORY};
use sd_basic::serialize::{deserialize_fd, serialize_item, serialize_item_format};
use sd_basic::special::{SPECIAL_INIT_SCOPE, SPECIAL_ROOT_SLICE};
use sd_basic::string_util::{one_zero, strna, yes_no};
use sd_basic::time::{
    NSEC_INFINITY, NSEC_PER_USEC, Nsec, USEC_INFINITY, USEC_PER_MSEC, USEC_PER_SEC, Usec,
    format_timespan,
};
use sd_basic::unit_def::{FreezerState, UnitLoadState, UnitType};
use sd_basic::virt::in_container;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_full_errno_field,
    log_warning, log_warning_errno, string_table,
};
use sd_event::{Enabled, Fired, SourceId};
use sd_netlink::Netlink;
use sd_netlink::firewall_util::{nfproto_to_string, nft_set_element_modify_any};

use crate::bpf_bind_iface::{
    bpf_bind_network_interface_install, bpf_bind_network_interface_serialize,
    bpf_bind_network_interface_supported,
};
use crate::bpf_devices::{
    DeviceType, bpf_devices_allow_list_device, bpf_devices_allow_list_major,
    bpf_devices_allow_list_static, bpf_devices_apply_policy, bpf_devices_cgroup_init,
};
use crate::bpf_firewall::{
    bpf_firewall_compile, bpf_firewall_install, bpf_firewall_load_custom,
    bpf_firewall_read_accounting_bytes, bpf_firewall_read_accounting_packets,
    bpf_firewall_reset_accounting, emit_bpf_firewall_warning,
};
use crate::bpf_foreign::{BpfForeignKey, bpf_foreign_install};
use crate::bpf_program::{
    BpfProgram, bpf_cgroup_attach_type_to_string, bpf_program_deserialize_attachment,
    bpf_program_serialize_attachment, bpf_program_serialize_attachment_set, bpf_program_supported,
};
use crate::bpf_restrict_fs::bpf_restrict_fs_cleanup;
use crate::bpf_restrict_ifaces::{
    bpf_restrict_ifaces_add_initial_link_fd, bpf_restrict_ifaces_install,
    bpf_restrict_ifaces_serialize, bpf_restrict_ifaces_supported,
};
use crate::bpf_socket_bind::{
    bpf_socket_bind_add_initial_link_fd, bpf_socket_bind_install, bpf_socket_bind_serialize,
    bpf_socket_bind_supported,
};
use crate::manager::{
    EVENT_PRIORITY_CGROUP_EMPTY, EVENT_PRIORITY_CGROUP_INOTIFY, EVENT_PRIORITY_CGROUP_OOM, Manager,
    ManagerState, ManagerTestRunFlags, manager_setup_pressure_event_source, manager_state,
};
use crate::unit::{
    Unit, UnitIdx, unit_active_state, unit_add_to_gc_queue, unit_freezer_complete,
    unit_next_freezer_state, unit_notify_cgroup_oom, unit_set_freezer_state,
    unit_setup_cgroup_runtime, unit_vtable,
};
use crate::unit_dependency_atom::UnitDependencyAtom;

pub const CGROUP_WEIGHT_INVALID: u64 = u64::MAX;
pub const CGROUP_WEIGHT_IDLE: u64 = 0;
pub const CGROUP_WEIGHT_DEFAULT: u64 = 100;
pub const CGROUP_LIMIT_MAX: u64 = u64::MAX;
pub const PRESSURE_DEFAULT_THRESHOLD_USEC: Usec = 200 * USEC_PER_MSEC;

string_table! {
    pub enum CGroupDevicePolicy {
        /// Everything is allowed, unless DeviceAllow= is used.
        Auto = "auto",
        /// Like `Strict`, plus /dev/null, /dev/zero and the like.
        Closed = "closed",
        Strict = "strict",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FreezerAction {
    Freeze,
    /// On behalf of the slice the unit is in.
    ParentFreeze,
    Thaw,
    ParentThaw,
}

string_table! {
    pub enum CpuSetPartition {
        Member = "member",
        Root = "root",
        Isolated = "isolated",
    }
}

string_table! {
    pub enum CGroupPressureWatch {
        No = "no",
        Yes = "yes",
        Auto = "auto",
        Skip = "skip",
    }
}

string_table! {
    pub enum CGroupIpAccountingMetric {
        IngressBytes = "IPIngressBytes",
        IngressPackets = "IPIngressPackets",
        EgressBytes = "IPEgressBytes",
        EgressPackets = "IPEgressPackets",
    }
}

string_table! {
    pub enum CGroupIoAccountingMetric {
        ReadBytes = "IOReadBytes",
        WriteBytes = "IOWriteBytes",
        ReadOperations = "IOReadOperations",
        WriteOperations = "IOWriteOperations",
    }
}

string_table! {
    pub enum CGroupMemoryAccountingMetric {
        Peak = "MemoryPeak",
        SwapPeak = "MemorySwapPeak",
        Current = "MemoryCurrent",
        SwapCurrent = "MemorySwapCurrent",
        ZswapCurrent = "MemoryZSwapCurrent",
    }
}

string_table! {
    pub enum CGroupLimitType {
        MemoryMax = "EffectiveMemoryMax",
        MemoryHigh = "EffectiveMemoryHigh",
        TasksMax = "EffectiveTasksMax",
    }
}

string_table! {
    pub enum NftSetSource {
        Address = "address",
        Prefix = "prefix",
        Ifindex = "ifindex",
        Cgroup = "cgroup",
        User = "user",
        Group = "group",
    }
}

pub use sd_basic::psi_util::PressureResource;

string_table! {
    pub enum ManagedOomMode {
        Auto = "auto",
        Kill = "kill",
    }
}

string_table! {
    pub enum ManagedOomPreference {
        None = "none",
        Avoid = "avoid",
        Omit = "omit",
    }
}

string_table! {
    pub enum CGroupIoLimitType {
        RbpsMax = "IOReadBandwidthMax",
        WbpsMax = "IOWriteBandwidthMax",
        RiopsMax = "IOReadIOPSMax",
        WiopsMax = "IOWriteIOPSMax",
    }
}

/// How many of [`CGroupMemoryAccountingMetric`] are remembered after the
/// cgroup is gone: the peaks, which come first.
pub const CGROUP_MEMORY_METRICS_CACHED: usize = 2;

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct CGroupDevicePermissions: u32 {
        const MKNOD = 1 << 0;
        const READ = 1 << 1;
        const WRITE = 1 << 2;
    }
}

/// `value` tasks, or `value / scale` of what the system supports if `scale`
/// is not 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CGroupTasksMax {
    pub value: u64,
    pub scale: u64,
}

impl CGroupTasksMax {
    pub const UNSET: Self = Self {
        value: u64::MAX,
        scale: 0,
    };

    pub fn is_set(&self) -> bool {
        *self != Self::UNSET
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CGroupDeviceAllow {
    pub path: String,
    pub permissions: CGroupDevicePermissions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CGroupIoDeviceWeight {
    pub path: String,
    pub weight: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CGroupIoDeviceLimit {
    pub path: String,
    pub limits: [u64; CGroupIoLimitType::COUNT],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CGroupIoDeviceLatency {
    pub path: String,
    pub target_usec: Usec,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CGroupBpfForeignProgram {
    pub attach_type: u32,
    pub bpffs_path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CGroupSocketBindItem {
    /// `AF_UNSPEC` for all.
    pub address_family: i32,
    /// 0 for all.
    pub ip_protocol: i32,
    /// 0 for all ports.
    pub nr_ports: u16,
    pub port_min: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CGroupPressure {
    /// `None` for the default of the manager.
    pub watch: Option<CGroupPressureWatch>,
    pub threshold_usec: Usec,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NftSet {
    pub source: NftSetSource,
    pub nfproto: i32,
    pub table: String,
    pub set: String,
}

#[derive(Clone, Debug)]
pub struct CGroupContext {
    pub io_accounting: bool,
    pub memory_accounting: bool,
    pub tasks_accounting: bool,
    pub ip_accounting: bool,
    /// The kernel's memory.oom.group.
    pub memory_oom_group: bool,

    pub delegate: bool,
    pub delegate_controllers: CGroupMask,
    pub disable_controllers: CGroupMask,
    pub delegate_subgroup: Option<String>,

    pub cpu_weight: u64,
    pub startup_cpu_weight: u64,
    pub cpu_quota_per_sec_usec: Usec,
    pub cpu_quota_period_usec: Usec,

    pub cpuset_cpus: CpuSet,
    pub startup_cpuset_cpus: CpuSet,
    pub cpuset_mems: CpuSet,
    pub startup_cpuset_mems: CpuSet,
    /// `None` if not set.
    pub cpuset_partition: Option<CpuSetPartition>,

    pub io_weight: u64,
    pub startup_io_weight: u64,
    pub io_device_weights: Vec<CGroupIoDeviceWeight>,
    pub io_device_limits: Vec<CGroupIoDeviceLimit>,
    pub io_device_latencies: Vec<CGroupIoDeviceLatency>,

    pub memory_min: u64,
    pub memory_low: u64,
    pub startup_memory_low: u64,
    pub memory_high: u64,
    pub startup_memory_high: u64,
    pub memory_max: u64,
    pub startup_memory_max: u64,
    pub memory_swap_max: u64,
    pub startup_memory_swap_max: u64,
    pub memory_zswap_max: u64,
    pub startup_memory_zswap_max: u64,
    pub startup_memory_low_set: bool,
    pub startup_memory_high_set: bool,
    pub startup_memory_max_set: bool,
    pub startup_memory_swap_max_set: bool,
    pub startup_memory_zswap_max_set: bool,
    pub memory_zswap_writeback: bool,

    pub ip_address_allow: IndexSet<InAddrPrefix>,
    pub ip_address_deny: IndexSet<InAddrPrefix>,
    /// Whether overlapping entries were removed already.
    pub ip_address_allow_reduced: bool,
    pub ip_address_deny_reduced: bool,

    pub ip_filters_ingress: Vec<String>,
    pub ip_filters_egress: Vec<String>,
    pub bpf_foreign_programs: Vec<CGroupBpfForeignProgram>,

    pub restrict_network_interfaces: IndexSet<String>,
    pub restrict_network_interfaces_is_allow_list: bool,

    pub device_policy: CGroupDevicePolicy,
    pub device_allow: Vec<CGroupDeviceAllow>,

    pub socket_bind_allow: Vec<CGroupSocketBindItem>,
    pub socket_bind_deny: Vec<CGroupSocketBindItem>,

    pub bind_network_interface: Option<String>,

    pub tasks_max: CGroupTasksMax,

    pub moom_swap: ManagedOomMode,
    pub moom_mem_pressure: ManagedOomMode,
    /// Normalized to 2^32 - 1 being 100%. 0 stands for oomd's default.
    pub moom_mem_pressure_limit: u32,
    pub moom_mem_pressure_duration_usec: Usec,
    pub moom_preference: ManagedOomPreference,
    pub moom_rules: Vec<String>,

    pub pressure: [CGroupPressure; PressureResource::COUNT],

    pub nft_set_context: Vec<NftSet>,

    /// Forward core dumps of processes in this cgroup into it.
    pub coredump_receive: bool,
}

impl Default for CGroupContext {
    /// `cgroup_context_init()`
    fn default() -> Self {
        Self {
            io_accounting: false,
            memory_accounting: false,
            tasks_accounting: false,
            ip_accounting: false,
            memory_oom_group: false,
            delegate: false,
            delegate_controllers: CGroupMask::empty(),
            disable_controllers: CGroupMask::empty(),
            delegate_subgroup: None,
            cpu_weight: CGROUP_WEIGHT_INVALID,
            startup_cpu_weight: CGROUP_WEIGHT_INVALID,
            cpu_quota_per_sec_usec: USEC_INFINITY,
            cpu_quota_period_usec: USEC_INFINITY,
            cpuset_cpus: CpuSet::default(),
            startup_cpuset_cpus: CpuSet::default(),
            cpuset_mems: CpuSet::default(),
            startup_cpuset_mems: CpuSet::default(),
            cpuset_partition: None,
            io_weight: CGROUP_WEIGHT_INVALID,
            startup_io_weight: CGROUP_WEIGHT_INVALID,
            io_device_weights: Vec::new(),
            io_device_limits: Vec::new(),
            io_device_latencies: Vec::new(),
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
            startup_memory_low_set: false,
            startup_memory_high_set: false,
            startup_memory_max_set: false,
            startup_memory_swap_max_set: false,
            startup_memory_zswap_max_set: false,
            memory_zswap_writeback: true,
            ip_address_allow: IndexSet::new(),
            ip_address_deny: IndexSet::new(),
            ip_address_allow_reduced: false,
            ip_address_deny_reduced: false,
            ip_filters_ingress: Vec::new(),
            ip_filters_egress: Vec::new(),
            bpf_foreign_programs: Vec::new(),
            restrict_network_interfaces: IndexSet::new(),
            restrict_network_interfaces_is_allow_list: false,
            device_policy: CGroupDevicePolicy::Auto,
            device_allow: Vec::new(),
            socket_bind_allow: Vec::new(),
            socket_bind_deny: Vec::new(),
            bind_network_interface: None,
            tasks_max: CGroupTasksMax::UNSET,
            moom_swap: ManagedOomMode::Auto,
            moom_mem_pressure: ManagedOomMode::Auto,
            moom_mem_pressure_limit: 0,
            moom_mem_pressure_duration_usec: USEC_INFINITY,
            moom_preference: ManagedOomPreference::None,
            moom_rules: Vec::new(),
            pressure: [CGroupPressure {
                watch: None,
                threshold_usec: USEC_INFINITY,
            }; PressureResource::COUNT],
            nft_set_context: Vec::new(),
            coredump_receive: false,
        }
    }
}

/// What a unit has set up in the kernel for its cgroup.
pub struct CGroupRuntime {
    /// Usage of earlier cgroups of the unit, and of the last one that existed.
    pub cpu_usage_base: Nsec,
    pub cpu_usage_last: Nsec,
    pub memory_accounting_last: [u64; CGROUP_MEMORY_METRICS_CACHED],

    pub managed_oom_kill_last: u64,
    pub oom_kill_last: u64,

    pub io_accounting_base: [u64; CGroupIoAccountingMetric::COUNT],
    pub io_accounting_last: [u64; CGroupIoAccountingMetric::COUNT],

    /// Relative to the root of the hierarchy, `None` if there is no cgroup.
    pub cgroup_path: Option<String>,
    /// The inode number, 0 if not known.
    pub cgroup_id: u64,
    pub cgroup_realized_mask: CGroupMask,
    pub cgroup_enabled_mask: CGroupMask,
    /// Controllers whose attributes have to be written again.
    pub cgroup_invalidated_mask: CGroupMask,
    /// Cached, see `unit_get_members_mask()`.
    pub cgroup_members_mask: Option<CGroupMask>,

    pub cgroup_control_inotify_wd: Option<i32>,
    pub cgroup_memory_inotify_wd: Option<i32>,

    pub bpf_device_control_installed: Option<BpfProgram>,

    pub ip_accounting_ingress_map_fd: Option<OwnedFd>,
    pub ip_accounting_egress_map_fd: Option<OwnedFd>,
    pub ip_accounting_extra: [u64; CGroupIpAccountingMetric::COUNT],

    pub ipv4_allow_map_fd: Option<OwnedFd>,
    pub ipv6_allow_map_fd: Option<OwnedFd>,
    pub ipv4_deny_map_fd: Option<OwnedFd>,
    pub ipv6_deny_map_fd: Option<OwnedFd>,
    pub ip_bpf_ingress: Option<BpfProgram>,
    pub ip_bpf_ingress_installed: Option<BpfProgram>,
    pub ip_bpf_egress: Option<BpfProgram>,
    pub ip_bpf_egress_installed: Option<BpfProgram>,

    pub ip_bpf_custom_ingress: Vec<BpfProgram>,
    pub ip_bpf_custom_ingress_installed: Vec<BpfProgram>,
    pub ip_bpf_custom_egress: Vec<BpfProgram>,
    pub ip_bpf_custom_egress_installed: Vec<BpfProgram>,

    pub bpf_foreign_by_key: IndexMap<BpfForeignKey, BpfProgram>,

    /// Links from before a reload, kept until the new ones are in place.
    pub initial_socket_bind_link_fds: Vec<OwnedFd>,
    pub ipv4_socket_bind_link: Option<OwnedFd>,
    pub ipv6_socket_bind_link: Option<OwnedFd>,

    pub initial_restrict_ifaces_link_fds: Vec<OwnedFd>,
    pub restrict_ifaces_ingress_bpf_link: Option<OwnedFd>,
    pub restrict_ifaces_egress_bpf_link: Option<OwnedFd>,

    pub initial_bind_network_interface_link_fd: Option<OwnedFd>,
    pub bpf_bind_network_interface_link: Option<OwnedFd>,

    pub reset_accounting: bool,
    pub warned_clamping_cpu_quota_period: bool,

    /// `None` if the serialization did not say.
    pub deserialized_cgroup_realized: Option<bool>,
}

impl Default for CGroupRuntime {
    /// `cgroup_runtime_new()`
    fn default() -> Self {
        Self {
            cpu_usage_base: 0,
            cpu_usage_last: u64::MAX,
            memory_accounting_last: [u64::MAX; CGROUP_MEMORY_METRICS_CACHED],
            managed_oom_kill_last: 0,
            oom_kill_last: 0,
            io_accounting_base: [0; CGroupIoAccountingMetric::COUNT],
            io_accounting_last: [u64::MAX; CGroupIoAccountingMetric::COUNT],
            cgroup_path: None,
            cgroup_id: 0,
            cgroup_realized_mask: CGroupMask::empty(),
            cgroup_enabled_mask: CGroupMask::empty(),
            cgroup_invalidated_mask: CGroupMask::all(),
            cgroup_members_mask: None,
            cgroup_control_inotify_wd: None,
            cgroup_memory_inotify_wd: None,
            bpf_device_control_installed: None,
            ip_accounting_ingress_map_fd: None,
            ip_accounting_egress_map_fd: None,
            ip_accounting_extra: [0; CGroupIpAccountingMetric::COUNT],
            ipv4_allow_map_fd: None,
            ipv6_allow_map_fd: None,
            ipv4_deny_map_fd: None,
            ipv6_deny_map_fd: None,
            ip_bpf_ingress: None,
            ip_bpf_ingress_installed: None,
            ip_bpf_egress: None,
            ip_bpf_egress_installed: None,
            ip_bpf_custom_ingress: Vec::new(),
            ip_bpf_custom_ingress_installed: Vec::new(),
            ip_bpf_custom_egress: Vec::new(),
            ip_bpf_custom_egress_installed: Vec::new(),
            bpf_foreign_by_key: IndexMap::new(),
            initial_socket_bind_link_fds: Vec::new(),
            ipv4_socket_bind_link: None,
            ipv6_socket_bind_link: None,
            initial_restrict_ifaces_link_fds: Vec::new(),
            restrict_ifaces_ingress_bpf_link: None,
            restrict_ifaces_egress_bpf_link: None,
            initial_bind_network_interface_link_fd: None,
            bpf_bind_network_interface_link: None,
            reset_accounting: false,
            warned_clamping_cpu_quota_period: false,
            deserialized_cgroup_realized: None,
        }
    }
}

const CGROUP_CPU_QUOTA_DEFAULT_PERIOD_USEC: Usec = 100 * USEC_PER_MSEC;

/// Container managers and kernels may leave attributes out or refuse to change them, which is not
/// worth a warning.
fn log_level_cgroup_write(e: Errno) -> i32 {
    if e == Errno::ENOENT || errno_is_fs_write_refused(e) {
        LOG_DEBUG
    } else {
        LOG_WARNING
    }
}

fn until_newline(s: &str) -> &str {
    s.split(['\n', '\r']).next().unwrap_or_default()
}

/// Whether the Startup*= settings apply.
fn is_startup(state: ManagerState) -> bool {
    matches!(
        state,
        ManagerState::Starting | ManagerState::Initializing | ManagerState::Stopping
    )
}

fn cgroup_path(m: &Manager, u: UnitIdx) -> Option<&str> {
    m[u].cgroup_runtime.as_deref()?.cgroup_path.as_deref()
}

/// For messages.
fn root_path(path: &str) -> &str {
    empty_to_root(Some(path))
}

/// Upstream's `RET_GATHER()`: goes on after a failure, the first one counts.
fn ret_gather(ret: &mut Result, r: Result) {
    *ret = ret.and(r);
}

pub fn cgroup_tasks_max_resolve(tasks_max: &CGroupTasksMax) -> u64 {
    if tasks_max.scale == 0 {
        return tasks_max.value;
    }
    system_tasks_max_scale(tasks_max.value, tasks_max.scale)
}

/// In a cgroup namespace our root is `/` as well, so that alone does not say anything.
pub fn manager_owns_host_root_cgroup(m: &Manager) -> bool {
    !m.is_user() && !in_container() && empty_or_root(Some(&m.cgroup_root))
}

pub fn unit_has_host_root_cgroup(m: &Manager, u: UnitIdx) -> bool {
    manager_owns_host_root_cgroup(m) && m[u].has_name(SPECIAL_ROOT_SLICE)
}

pub fn unit_has_startup_cgroup_constraints(u: &Unit) -> bool {
    let Some(c) = &u.cgroup_context else {
        return false;
    };
    c.startup_io_weight != CGROUP_WEIGHT_INVALID
        || c.startup_cpuset_cpus.is_set()
        || c.startup_cpuset_mems.is_set()
        || c.startup_memory_high_set
        || c.startup_memory_max_set
        || c.startup_memory_swap_max_set
        || c.startup_memory_zswap_max_set
        || c.startup_memory_low_set
}

fn set_attribute_and_warn(m: &Manager, u: UnitIdx, attribute: &str, value: &str) -> Result {
    let path = cgroup_path(m, u).ok_or(Errno::EOWNERDEAD)?;
    cg_set_attribute(path, attribute, value).map_err(|e| {
        log_unit_full_errno!(
            m,
            u,
            log_level_cgroup_write(e),
            e,
            "Failed to set '{attribute}' attribute on '{}' to '{}'",
            root_path(path),
            until_newline(value)
        )
    })
}

fn unit_get_kernel_memory_limit(m: &Manager, u: UnitIdx, file: &str) -> Result<u64> {
    cg_get_attribute_as_uint64(cgroup_path(m, u).ok_or(Errno::EOWNERDEAD)?, file)
}

fn page_size() -> u64 {
    // SAFETY: has no preconditions.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as u64 }
}

/// Whether the kernel has the value that is configured, and the value it has.
fn unit_compare_memory_limit(m: &Manager, u: UnitIdx, property_name: &str) -> Result<(bool, u64)> {
    // The root slice has none of these attributes, and other units do not if the controller is
    // disabled, which is no error.
    if m[u].has_name(SPECIAL_ROOT_SLICE) || !target_mask(m, u).contains(CGroupMask::MEMORY) {
        return Err(Errno::ENODATA);
    }

    let startup = is_startup(manager_state(m));
    let c = m[u].cgroup();
    let (unit_value, file) = match property_name {
        "MemoryLow" => (c.memory_low, "memory.low"),
        "StartupMemoryLow" if startup => (c.startup_memory_low, "memory.low"),
        "MemoryMin" => (c.memory_min, "memory.min"),
        "MemoryHigh" => (c.memory_high, "memory.high"),
        "StartupMemoryHigh" if startup => (c.startup_memory_high, "memory.high"),
        "MemoryMax" => (c.memory_max, "memory.max"),
        "StartupMemoryMax" if startup => (c.startup_memory_max, "memory.max"),
        "MemorySwapMax" => (c.memory_swap_max, "memory.swap.max"),
        "StartupMemorySwapMax" if startup => (c.startup_memory_swap_max, "memory.swap.max"),
        "MemoryZSwapMax" => (c.memory_zswap_max, "memory.zswap.max"),
        "StartupMemoryZSwapMax" if startup => (c.startup_memory_zswap_max, "memory.zswap.max"),
        _ => return Err(Errno::EINVAL),
    };

    let kernel_value = unit_get_kernel_memory_limit(m, u, file)
        .map_err(|e| log_unit_debug_errno!(m, u, e, "Failed to parse {file}"))?;

    // The kernel keeps limits in pages, and returns them rounded down so far.
    let page_size = page_size();
    let aligned = if unit_value == CGROUP_LIMIT_MAX {
        unit_value
    } else {
        unit_value / page_size * page_size
    };
    Ok((
        kernel_value == unit_value || kernel_value == aligned,
        kernel_value,
    ))
}

fn format_cgroup_memory_limit_comparison(m: &Manager, u: UnitIdx, property_name: &str) -> String {
    match unit_compare_memory_limit(m, u, property_name) {
        Ok((true, _)) | Err(Errno::ENODATA | Errno::EOWNERDEAD) => String::new(),
        // These depend on the configuration of the kernel, which cannot be found out reliably.
        Err(Errno::ENOENT)
            if matches!(
                property_name,
                "MemorySwapMax"
                    | "StartupMemorySwapMax"
                    | "MemoryZSwapMax"
                    | "StartupMemoryZSwapMax"
            ) =>
        {
            String::new()
        }
        Err(e) => format!(" (error getting kernel value: {})", strerror(e)),
        Ok((false, kernel_value)) => format!(" (different value in kernel: {kernel_value})"),
    }
}

/// `r`, `w` and `m`, in this order.
pub fn cgroup_device_permissions_to_string(p: CGroupDevicePermissions) -> &'static str {
    type P = CGroupDevicePermissions;
    match (
        p.contains(P::READ),
        p.contains(P::WRITE),
        p.contains(P::MKNOD),
    ) {
        (false, false, false) => "",
        (true, false, false) => "r",
        (false, true, false) => "w",
        (false, false, true) => "m",
        (true, true, false) => "rw",
        (true, false, true) => "rm",
        (false, true, true) => "wm",
        (true, true, true) => "rwm",
    }
}

pub fn cgroup_device_permissions_from_string(s: &str) -> Option<CGroupDevicePermissions> {
    let mut p = CGroupDevicePermissions::empty();
    for c in s.chars() {
        p |= match c {
            'r' => CGroupDevicePermissions::READ,
            'w' => CGroupDevicePermissions::WRITE,
            'm' => CGroupDevicePermissions::MKNOD,
            _ => return None,
        };
    }
    Some(p)
}

#[expect(
    clippy::too_many_lines,
    reason = "a list of all settings, mirrors cgroup_context_dump(), which is as long"
)]
pub fn cgroup_context_dump(m: &Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    const COMPARED: [&str; 11] = [
        "MemoryMin",
        "MemoryLow",
        "StartupMemoryLow",
        "MemoryHigh",
        "StartupMemoryHigh",
        "MemoryMax",
        "StartupMemoryMax",
        "MemorySwapMax",
        "StartupMemorySwapMax",
        "MemoryZSwapMax",
        "StartupMemoryZSwapMax",
    ];
    let comparisons = COMPARED.map(|name| format_cgroup_memory_limit_comparison(m, u, name));

    let c = m[u].cgroup();
    let mut item = |name: &str, value: &dyn std::fmt::Display| {
        let _ = writeln!(f, "{prefix}{name}: {value}");
    };

    item("IOAccounting", &yes_no(c.io_accounting));
    item("MemoryAccounting", &yes_no(c.memory_accounting));
    item("TasksAccounting", &yes_no(c.tasks_accounting));
    item("IPAccounting", &yes_no(c.ip_accounting));
    item("CPUWeight", &c.cpu_weight);
    item("StartupCPUWeight", &c.startup_cpu_weight);
    item(
        "CPUQuotaPerSecSec",
        &format_timespan(c.cpu_quota_per_sec_usec, 1),
    );
    item(
        "CPUQuotaPeriodSec",
        &format_timespan(c.cpu_quota_period_usec, 1),
    );
    item("AllowedCPUs", &cpu_set_to_range_string(&c.cpuset_cpus));
    item(
        "StartupAllowedCPUs",
        &cpu_set_to_range_string(&c.startup_cpuset_cpus),
    );
    item(
        "AllowedMemoryNodes",
        &cpu_set_to_range_string(&c.cpuset_mems),
    );
    item(
        "StartupAllowedMemoryNodes",
        &cpu_set_to_range_string(&c.startup_cpuset_mems),
    );
    item(
        "CPUSetPartition",
        &strna(c.cpuset_partition.map(CpuSetPartition::as_str)),
    );
    item("IOWeight", &c.io_weight);
    item("StartupIOWeight", &c.startup_io_weight);
    let limits = [
        c.memory_min,
        c.memory_low,
        c.startup_memory_low,
        c.memory_high,
        c.startup_memory_high,
        c.memory_max,
        c.startup_memory_max,
        c.memory_swap_max,
        c.startup_memory_swap_max,
        c.memory_zswap_max,
        c.startup_memory_zswap_max,
    ];
    for ((name, limit), comparison) in COMPARED.iter().zip(limits).zip(&comparisons) {
        item(name, &format_args!("{limit}{comparison}"));
    }
    item("MemoryZSwapWriteback", &yes_no(c.memory_zswap_writeback));
    item("TasksMax", &cgroup_tasks_max_resolve(&c.tasks_max));
    item("DevicePolicy", &c.device_policy);
    item(
        "DisableControllers",
        &cg_mask_to_string(c.disable_controllers).unwrap_or_default(),
    );
    // Delegate= without a value turns delegation on, but no controllers.
    let delegate = cg_mask_to_string(c.delegate_controllers)
        .unwrap_or_else(|| if c.delegate { "(none)" } else { "no" }.to_owned());
    item("Delegate", &delegate);
    item("ManagedOOMSwap", &c.moom_swap);
    item("ManagedOOMMemoryPressure", &c.moom_mem_pressure);
    item(
        "ManagedOOMMemoryPressureLimit",
        &format_permyriad_as_percent(uint32_scale_to_permyriad(c.moom_mem_pressure_limit)),
    );
    item("ManagedOOMPreference", &c.moom_preference);
    let watch = |t: PressureResource| {
        c.pressure[t as usize]
            .watch
            .map_or("(null)", CGroupPressureWatch::as_str)
    };
    item("MemoryPressureWatch", &watch(PressureResource::Memory));
    item("CPUPressureWatch", &watch(PressureResource::Cpu));
    item("IOPressureWatch", &watch(PressureResource::Io));
    item("CoredumpReceive", &yes_no(c.coredump_receive));

    if let Some(subgroup) = &c.delegate_subgroup {
        item("DelegateSubgroup", subgroup);
    }
    if let Some(interface) = &c.bind_network_interface {
        item("BindNetworkInterface", interface);
    }
    for (name, t) in [
        ("MemoryPressureThresholdSec", PressureResource::Memory),
        ("CPUPressureThresholdSec", PressureResource::Cpu),
        ("IOPressureThresholdSec", PressureResource::Io),
    ] {
        let threshold = c.pressure[t as usize].threshold_usec;
        if threshold != USEC_INFINITY {
            item(name, &format_timespan(threshold, 1));
        }
    }
    if c.moom_mem_pressure_duration_usec != USEC_INFINITY {
        item(
            "ManagedOOMMemoryPressureDurationSec",
            &format_timespan(c.moom_mem_pressure_duration_usec, 1),
        );
    }

    for a in &c.device_allow {
        item(
            "DeviceAllow",
            &format_args!(
                "{} {}",
                a.path,
                cgroup_device_permissions_to_string(a.permissions)
            ),
        );
    }
    for w in &c.io_device_weights {
        item("IODeviceWeight", &format_args!("{} {}", w.path, w.weight));
    }
    for l in &c.io_device_latencies {
        item(
            "IODeviceLatencyTargetSec",
            &format_args!("{} {}", l.path, format_timespan(l.target_usec, 1)),
        );
    }
    for l in &c.io_device_limits {
        for t in CGroupIoLimitType::ALL {
            let limit = l.limits[*t as usize];
            if limit != CGROUP_LIMIT_MAX {
                item(
                    t.as_str(),
                    &format_args!("{} {}", l.path, format_bytes(limit)),
                );
            }
        }
    }

    for a in &c.ip_address_allow {
        item(
            "IPAddressAllow",
            &in_addr_prefix_to_string(a.address, u32::from(a.prefixlen)),
        );
    }
    for a in &c.ip_address_deny {
        item(
            "IPAddressDeny",
            &in_addr_prefix_to_string(a.address, u32::from(a.prefixlen)),
        );
    }
    for path in &c.ip_filters_ingress {
        item("IPIngressFilterPath", path);
    }
    for path in &c.ip_filters_egress {
        item("IPEgressFilterPath", path);
    }

    for p in &c.bpf_foreign_programs {
        // Upstream has no newline here.
        let _ = write!(
            f,
            "{prefix}BPFProgram: {}:{}",
            bpf_cgroup_attach_type_to_string(p.attach_type).unwrap_or("(null)"),
            p.bpffs_path
        );
    }
    let mut item = |name: &str, value: &dyn std::fmt::Display| {
        let _ = writeln!(f, "{prefix}{name}: {value}");
    };

    if !c.socket_bind_allow.is_empty() {
        item(
            "SocketBindAllow",
            &cgroup_context_dump_socket_bind_items(&c.socket_bind_allow),
        );
    }
    if !c.socket_bind_deny.is_empty() {
        item(
            "SocketBindDeny",
            &cgroup_context_dump_socket_bind_items(&c.socket_bind_deny),
        );
    }
    for interface in &c.restrict_network_interfaces {
        item("RestrictNetworkInterfaces", interface);
    }
    for s in &c.nft_set_context {
        let nfproto = nfproto_to_string(s.nfproto).unwrap_or("(null)");
        item(
            "NFTSet",
            &format_args!("{}:{nfproto}:{}:{}", s.source, s.table, s.set),
        );
    }
    for rule in &c.moom_rules {
        item("OOMRules", rule);
    }
}

/// `cgroup_context_dump_socket_bind_item()`, e.g. `ipv4:tcp:80-90`.
pub fn cgroup_socket_bind_item_to_string(item: &CGroupSocketBindItem) -> String {
    let mut s = String::new();
    if let Some(family) = af_to_ipv4_ipv6(item.address_family) {
        s += family;
        s.push(':');
    }
    if item.ip_protocol != 0 {
        s += ip_protocol_to_tcp_udp(item.ip_protocol).unwrap_or("(null)");
        s.push(':');
    }
    match item.nr_ports {
        0 => s += "any",
        1 => s += &item.port_min.to_string(),
        n => s += &format!("{}-{}", item.port_min, item.port_min.wrapping_add(n - 1)),
    }
    s
}

pub fn cgroup_context_dump_socket_bind_items(items: &[CGroupSocketBindItem]) -> String {
    items
        .iter()
        .map(cgroup_socket_bind_item_to_string)
        .collect::<Vec<_>>()
        .join(" ")
}

/// No permissions stand for all of them, here and in the following one.
pub fn cgroup_context_add_device_allow(
    c: &mut CGroupContext,
    dev: &str,
    p: CGroupDevicePermissions,
) {
    let permissions = if p.is_empty() {
        CGroupDevicePermissions::all()
    } else {
        p
    };
    c.device_allow.insert(
        0,
        CGroupDeviceAllow {
            path: dev.to_owned(),
            permissions,
        },
    );
}

pub fn cgroup_context_add_or_update_device_allow(
    c: &mut CGroupContext,
    dev: &str,
    p: CGroupDevicePermissions,
) {
    match c.device_allow.iter_mut().find(|a| path_equal(&a.path, dev)) {
        Some(a) => {
            a.permissions = if p.is_empty() {
                CGroupDevicePermissions::all()
            } else {
                p
            }
        }
        None => cgroup_context_add_device_allow(c, dev, p),
    }
}

pub fn cgroup_context_add_bpf_foreign_program(
    c: &mut CGroupContext,
    attach_type: u32,
    path: &str,
) -> Result {
    if !path_is_normalized(path) || !path_is_absolute(path) {
        log_error!("Path is not normalized.");
        return Err(Errno::EINVAL);
    }
    c.bpf_foreign_programs.insert(
        0,
        CGroupBpfForeignProgram {
            attach_type,
            bpffs_path: path.to_owned(),
        },
    );
    Ok(())
}

pub fn cgroup_context_has_device_policy(c: &CGroupContext) -> bool {
    c.device_policy != CGroupDevicePolicy::Auto || !c.device_allow.is_empty()
}

/// `nft_set_add()`. The set has to be a valid one, nothing is checked here.
pub fn nft_set_add(
    sets: &mut Vec<NftSet>,
    source: NftSetSource,
    nfproto: i32,
    table: &str,
    set: &str,
) -> Result {
    sets.push(NftSet {
        source,
        nfproto,
        table: table.to_owned(),
        set: set.to_owned(),
    });
    Ok(())
}

pub fn cgroup_context_want_pressure(c: &CGroupContext, t: PressureResource) -> bool {
    match c.pressure[t as usize].watch {
        Some(CGroupPressureWatch::Yes) => true,
        Some(CGroupPressureWatch::Auto) => match t {
            PressureResource::Memory => c.memory_accounting,
            PressureResource::Cpu => {
                cgroup_context_has_cpu_weight(c) || c.cpu_quota_per_sec_usec != USEC_INFINITY
            }
            PressureResource::Io => c.io_accounting || cgroup_context_has_io_config(c),
        },
        _ => false,
    }
}

fn unit_set_xattr_graceful(m: &Manager, u: UnitIdx, name: &str, data: &[u8]) {
    let Some(path) = cgroup_path(m, u) else {
        return;
    };
    if let Err(e) = cg_set_xattr(path, name, data, 0) {
        log_unit_debug_errno!(
            m,
            u,
            e,
            "Failed to set '{name}' xattr on control group {}, ignoring",
            root_path(path)
        );
    }
}

fn unit_remove_xattr_graceful(m: &Manager, u: UnitIdx, name: &str) {
    let Some(path) = cgroup_path(m, u) else {
        return;
    };
    if let Err(e) = cg_remove_xattr(path, name)
        && !errno_is_xattr_absent(e)
    {
        log_unit_debug_errno!(
            m,
            u,
            e,
            "Failed to remove '{name}' xattr flag on control group {}, ignoring",
            root_path(path)
        );
    }
}

fn set_or_remove_xattr(m: &Manager, u: UnitIdx, name: &str, value: Option<&[u8]>) {
    match value {
        Some(value) => unit_set_xattr_graceful(m, u, name, value),
        None => unit_remove_xattr_graceful(m, u, name),
    }
}

fn cgroup_oomd_xattr_apply(m: &Manager, u: UnitIdx) {
    let Some(c) = &m[u].cgroup_context else {
        return;
    };
    let is_avoid = c.moom_preference == ManagedOomPreference::Avoid;
    let is_omit = c.moom_preference == ManagedOomPreference::Omit;
    if is_omit {
        unit_set_xattr_graceful(m, u, "user.oomd_omit", b"1");
    }
    if is_avoid {
        unit_set_xattr_graceful(m, u, "user.oomd_avoid", b"1");
    }
    if !is_avoid {
        unit_remove_xattr_graceful(m, u, "user.oomd_avoid");
    }
    if !is_omit {
        unit_remove_xattr_graceful(m, u, "user.oomd_omit");
    }
}

/// journald expects the patterns separated by NUL, and 0xff between allowed and denied ones.
fn cgroup_log_xattr_apply(m: &Manager, u: UnitIdx) {
    let Some(c) = &m[u].exec_context else { return };
    let join = |patterns: &IndexSet<String>| {
        patterns
            .iter()
            .map(String::as_bytes)
            .collect::<Vec<_>>()
            .join(&0u8)
    };
    let patterns = [
        join(&c.log_filter_allowed_patterns),
        join(&c.log_filter_denied_patterns),
    ]
    .join(&0xffu8);
    let any = !c.log_filter_allowed_patterns.is_empty() || !c.log_filter_denied_patterns.is_empty();
    set_or_remove_xattr(
        m,
        u,
        "user.journald_log_filter_patterns",
        any.then_some(patterns.as_slice()),
    );
}

fn cgroup_invocation_id_xattr_apply(m: &Manager, u: UnitIdx) {
    let id = m[u].invocation_id;
    let value = id.to_string();
    for name in ["trusted.invocation_id", "user.invocation_id"] {
        set_or_remove_xattr(m, u, name, (!id.is_null()).then_some(value.as_bytes()));
    }
}

fn cgroup_coredump_xattr_apply(m: &Manager, u: UnitIdx) {
    let Some(c) = &m[u].cgroup_context else {
        return;
    };
    let receive = unit_cgroup_delegate(m, u) && c.coredump_receive;
    set_or_remove_xattr(m, u, "user.coredump_receive", receive.then_some(b"1"));
}

/// For others to see. Users can change the second one of a cgroup that is theirs, which is why the
/// manager itself never reads it.
fn cgroup_delegate_xattr_apply(m: &Manager, u: UnitIdx) {
    let delegate = unit_cgroup_delegate(m, u);
    for name in ["trusted.delegate", "user.delegate"] {
        set_or_remove_xattr(m, u, name, delegate.then_some(b"1"));
    }
}

fn cgroup_survive_xattr_apply(m: &Manager, u: UnitIdx) {
    let survive = m[u].survive_final_kill_signal;
    set_or_remove_xattr(
        m,
        u,
        "user.survive_final_kill_signal",
        survive.then_some(b"1"),
    );
}

fn cgroup_xattr_apply(m: &Manager, u: UnitIdx) {
    cgroup_oomd_xattr_apply(m, u);
    cgroup_log_xattr_apply(m, u);
    cgroup_coredump_xattr_apply(m, u);

    if !m.is_system() {
        return;
    }
    cgroup_invocation_id_xattr_apply(m, u);
    cgroup_delegate_xattr_apply(m, u);
    cgroup_survive_xattr_apply(m, u);
}

/// The disk behind a device node, or behind the file system of any other file.
fn lookup_block_device(p: &str) -> Result<libc::dev_t> {
    let (mode, rdev, dev) = match device_path_parse_major_minor(p) {
        Ok((mode, rdev)) => (mode, rdev, 0),
        Err(Errno::ENODEV) => {
            let st = stat(p).map_err(|e| log_warning_errno!(e, "Couldn't stat device '{p}'"))?;
            (st.st_mode, st.st_rdev, st.st_dev)
        }
        Err(e) => {
            return Err(log_warning_errno!(
                e,
                "Failed to parse major/minor from path '{p}'"
            ));
        }
    };

    let mut d = match mode & libc::S_IFMT {
        libc::S_IFCHR => {
            log_warning!("Device node '{p}' is a character device, but block device needed.");
            return Err(Errno::ENOTBLK);
        }
        libc::S_IFBLK => rdev,
        _ if libc::major(dev) != 0 => dev,
        _ => match btrfs_get_block_device_at(AT_FDCWD, p) {
            // On more than one device.
            Ok(d) => d.unwrap_or(0),
            Err(Errno::ENOTTY) => {
                log_warning!(
                    "'{p}' is not a block device node, and file system block device cannot be determined or is not local."
                );
                return Err(Errno::ENODEV);
            }
            Err(e) => {
                return Err(log_warning_errno!(
                    e,
                    "Failed to determine block device backing btrfs file system '{p}'"
                ));
            }
        },
    };

    d = block_get_originating(d, true).unwrap_or(d);
    Ok(block_get_whole_disk(d).unwrap_or(d))
}

fn cgroup_context_has_cpu_weight(c: &CGroupContext) -> bool {
    c.cpu_weight != CGROUP_WEIGHT_INVALID || c.startup_cpu_weight != CGROUP_WEIGHT_INVALID
}

fn cgroup_context_has_allowed_cpus(c: &CGroupContext) -> bool {
    c.cpuset_cpus.is_set() || c.startup_cpuset_cpus.is_set()
}

fn cgroup_context_has_allowed_mems(c: &CGroupContext) -> bool {
    c.cpuset_mems.is_set() || c.startup_cpuset_mems.is_set()
}

pub fn cgroup_context_cpu_weight(c: &CGroupContext, state: ManagerState) -> u64 {
    if is_startup(state) && c.startup_cpu_weight != CGROUP_WEIGHT_INVALID {
        c.startup_cpu_weight
    } else if c.cpu_weight != CGROUP_WEIGHT_INVALID {
        c.cpu_weight
    } else {
        CGROUP_WEIGHT_DEFAULT
    }
}

fn cgroup_context_allowed_cpus(c: &CGroupContext, state: ManagerState) -> &CpuSet {
    if is_startup(state) && c.startup_cpuset_cpus.is_set() {
        &c.startup_cpuset_cpus
    } else {
        &c.cpuset_cpus
    }
}

fn cgroup_context_allowed_mems(c: &CGroupContext, state: ManagerState) -> &CpuSet {
    if is_startup(state) && c.startup_cpuset_mems.is_set() {
        &c.startup_cpuset_mems
    } else {
        &c.cpuset_mems
    }
}

/// The kernel wants both the period and the time granted in it to be at least 1 ms, the
/// `resolution`. `quota` is per second.
pub fn cgroup_cpu_adjust_period(
    period: Usec,
    quota: Usec,
    resolution: Usec,
    max_period: Usec,
) -> Usec {
    period
        .max(resolution)
        .max(resolution * USEC_PER_SEC / quota)
        .min(max_period)
}

fn cgroup_cpu_adjust_period_and_log(
    m: &mut Manager,
    u: UnitIdx,
    period: Usec,
    quota: Usec,
) -> Usec {
    let Some(crt) = &m[u].cgroup_runtime else {
        return USEC_INFINITY;
    };
    let warned = crt.warned_clamping_cpu_quota_period;
    if quota == USEC_INFINITY {
        return CGROUP_CPU_QUOTA_DEFAULT_PERIOD_USEC;
    }
    let period = if period == USEC_INFINITY {
        CGROUP_CPU_QUOTA_DEFAULT_PERIOD_USEC
    } else {
        period
    };

    let new_period = cgroup_cpu_adjust_period(period, quota, USEC_PER_MSEC, USEC_PER_SEC);
    if new_period != period {
        log_unit_full!(
            m,
            u,
            if warned { LOG_DEBUG } else { LOG_WARNING },
            "Clamping CPU interval for cpu.max: period is now {}",
            format_timespan(new_period, 1)
        );
        if let Some(crt) = &mut m[u].cgroup_runtime {
            crt.warned_clamping_cpu_quota_period = true;
        }
    }
    new_period
}

fn cgroup_apply_cpu_weight(m: &Manager, u: UnitIdx, weight: u64) {
    if weight != CGROUP_WEIGHT_IDLE {
        let _ = set_attribute_and_warn(m, u, "cpu.weight", &format!("{weight}\n"));
    }
}

fn cgroup_apply_cpu_idle(m: &Manager, u: UnitIdx, weight: u64) {
    let Some(path) = cgroup_path(m, u) else {
        return;
    };
    let is_idle = weight == CGROUP_WEIGHT_IDLE;
    let idle_val = one_zero(is_idle);
    if let Err(e) = cg_set_attribute(path, "cpu.idle", idle_val)
        && (e != Errno::ENOENT || is_idle)
    {
        log_unit_full_errno!(
            m,
            u,
            log_level_cgroup_write(e),
            e,
            "Failed to set 'cpu.idle' attribute on '{}' to '{idle_val}'",
            root_path(path)
        );
    }
}

fn cgroup_apply_cpu_quota(m: &mut Manager, u: UnitIdx, quota: Usec, period: Usec) {
    let period = cgroup_cpu_adjust_period_and_log(m, u, period, quota);
    let value = if quota != USEC_INFINITY {
        format!(
            "{} {period}\n",
            (quota.wrapping_mul(period) / USEC_PER_SEC).max(USEC_PER_MSEC)
        )
    } else {
        format!("max {period}\n")
    };
    let _ = set_attribute_and_warn(m, u, "cpu.max", &value);
}

fn cgroup_apply_cpuset(m: &Manager, u: UnitIdx, name: &str, cpus: &CpuSet) {
    let _ = set_attribute_and_warn(m, u, name, &cpu_set_to_range_string(cpus));
}

/// The kernel then says `root invalid (reason)`.
fn cgroup_cpuset_partition_invalid(partition: &str) -> Result<bool> {
    let [_, invalid] = extract_many_words::<2>(&mut Some(partition), None, ExtractFlags::empty())?;
    Ok(invalid.as_deref() == Some("invalid"))
}

fn cgroup_apply_cpuset_partition(m: &Manager, u: UnitIdx, name: &str, partition: &str) {
    if set_attribute_and_warn(m, u, name, partition).is_err() {
        return;
    }
    let Some(path) = cgroup_path(m, u) else {
        return;
    };
    let state = cg_get_attribute(path, name)
        .and_then(|state| Ok(cgroup_cpuset_partition_invalid(&state)?.then_some(state)));
    match state {
        Ok(None) => {}
        Ok(Some(state)) => log_unit_warning!(
            m,
            u,
            "Failed to set '{name}' attribute on '{}' to '{partition}': {state}",
            root_path(path)
        ),
        Err(e) => {
            log_unit_full_errno!(
                m,
                u,
                log_level_cgroup_write(e),
                e,
                "Failed to read back '{name}' attribute on '{}' as '{partition}'",
                root_path(path)
            );
        }
    }
}

fn cgroup_context_has_io_config(c: &CGroupContext) -> bool {
    c.io_weight != CGROUP_WEIGHT_INVALID
        || c.startup_io_weight != CGROUP_WEIGHT_INVALID
        || !c.io_device_weights.is_empty()
        || !c.io_device_latencies.is_empty()
        || !c.io_device_limits.is_empty()
}

fn cgroup_context_io_weight(c: &CGroupContext, state: ManagerState) -> u64 {
    if is_startup(state) && c.startup_io_weight != CGROUP_WEIGHT_INVALID {
        c.startup_io_weight
    } else if c.io_weight != CGROUP_WEIGHT_INVALID {
        c.io_weight
    } else {
        CGROUP_WEIGHT_DEFAULT
    }
}

/// The BFQ scheduler has an attribute of its own, with another range. `dev` is `None` for the
/// default.
fn set_bfq_weight(m: &Manager, u: UnitIdx, dev: Option<libc::dev_t>, io_weight: u64) -> Result {
    let path = cgroup_path(m, u).ok_or(Errno::EOWNERDEAD)?;
    let dev = dev.filter(|d| libc::major(*d) > 0);
    let bfq_weight = bfq_weight(io_weight);
    let value = match dev {
        Some(dev) => format!("{} {bfq_weight}\n", format_devnum(dev)),
        None => format!("{bfq_weight}\n"),
    };
    cg_set_attribute(path, "io.bfq.weight", &value)?;
    if io_weight != bfq_weight {
        let setting = if dev.is_some() {
            "IODeviceWeight"
        } else {
            "IOWeight"
        };
        log_unit_debug!(
            m,
            u,
            "{setting}={io_weight} scaled to io.bfq.weight={bfq_weight}"
        );
    }
    Ok(())
}

fn cgroup_apply_io_device_weight(m: &Manager, u: UnitIdx, dev_path: &str, io_weight: u64) {
    let Some(path) = cgroup_path(m, u) else {
        return;
    };
    let Ok(dev) = lookup_block_device(dev_path) else {
        return;
    };

    let r1 = set_bfq_weight(m, u, Some(dev), io_weight);
    let value = format!("{} {io_weight}", format_devnum(dev));
    let r2 = cg_set_attribute(path, "io.weight", &format!("{value}\n"));

    // EOPNOTSUPP means that the device uses BFQ or none at all.
    let r = if r2 == Err(Errno::EOPNOTSUPP) { r1 } else { r2 };
    if let Err(e) = r {
        log_unit_full_errno!(
            m,
            u,
            log_level_cgroup_write(e),
            e,
            "Failed to set 'io[.bfq].weight' attribute on '{}' to '{value}'",
            root_path(path)
        );
    }
}

fn cgroup_apply_io_device_latency(m: &Manager, u: UnitIdx, dev_path: &str, target: Usec) {
    let Ok(dev) = lookup_block_device(dev_path) else {
        return;
    };
    let target = if target != USEC_INFINITY {
        target.to_string()
    } else {
        "max".to_owned()
    };
    let _ = set_attribute_and_warn(
        m,
        u,
        "io.latency",
        &format!("{} target={target}\n", format_devnum(dev)),
    );
}

fn cgroup_apply_io_device_limit(
    m: &Manager,
    u: UnitIdx,
    dev_path: &str,
    limits: &[u64; CGroupIoLimitType::COUNT],
) {
    let Ok(dev) = lookup_block_device(dev_path) else {
        return;
    };
    let limit = |t: CGroupIoLimitType| match limits[t as usize] {
        CGROUP_LIMIT_MAX => "max".to_owned(),
        limit => limit.to_string(),
    };
    let value = format!(
        "{} rbps={} wbps={} riops={} wiops={}\n",
        format_devnum(dev),
        limit(CGroupIoLimitType::RbpsMax),
        limit(CGroupIoLimitType::WbpsMax),
        limit(CGroupIoLimitType::RiopsMax),
        limit(CGroupIoLimitType::WiopsMax)
    );
    let _ = set_attribute_and_warn(m, u, "io.max", &value);
}

fn cgroup_context_has_memory_config(c: &CGroupContext) -> bool {
    c.memory_min > 0
        || c.memory_low > 0
        || c.startup_memory_low_set
        || c.memory_high != CGROUP_LIMIT_MAX
        || c.startup_memory_high_set
        || c.memory_max != CGROUP_LIMIT_MAX
        || c.startup_memory_max_set
        || c.memory_swap_max != CGROUP_LIMIT_MAX
        || c.startup_memory_swap_max_set
        || c.memory_zswap_max != CGROUP_LIMIT_MAX
        || c.startup_memory_zswap_max_set
}

fn cgroup_apply_memory_limit(m: &Manager, u: UnitIdx, file: &str, v: u64) {
    let value = if v == CGROUP_LIMIT_MAX {
        "max\n".to_owned()
    } else {
        format!("{v}\n")
    };
    let _ = set_attribute_and_warn(m, u, file, &value);
}

fn cgroup_apply_firewall(m: &mut Manager, u: UnitIdx) {
    if bpf_firewall_compile(m, u).is_err() {
        return;
    }
    let _ = bpf_firewall_load_custom(m, u);
    let _ = bpf_firewall_install(m, u);
}

fn unit_modify_nft_set(m: &mut Manager, u: UnitIdx, add: bool) {
    static WARNED: AtomicBool = AtomicBool::new(false);

    if !m.is_system() {
        return;
    }
    let Some(cgroup_id) = m[u]
        .cgroup_runtime
        .as_ref()
        .map(|crt| crt.cgroup_id)
        .filter(|id| *id != 0)
    else {
        return;
    };
    let Some(c) = &m[u].cgroup_context else {
        return;
    };
    let sets: Vec<_> = c
        .nft_set_context
        .iter()
        .filter(|s| s.source == NftSetSource::Cgroup)
        .cloned()
        .collect();
    for NftSet {
        nfproto,
        table,
        set,
        ..
    } in sets
    {
        let nfnl = match &mut m.nfnl {
            Some(nfnl) => nfnl,
            None => match Netlink::open_nfnl() {
                Ok(nfnl) => m.nfnl.insert(nfnl),
                Err(e) => {
                    if !WARNED.swap(true, Ordering::Relaxed) {
                        log_warning_errno!(e, "Failed to open NETLINK_NETFILTER socket, ignoring");
                    }
                    return;
                }
            },
        };
        let family = nfproto_to_string(nfproto).unwrap_or("(null)");
        match nft_set_element_modify_any(nfnl, add, nfproto, &table, &set, &cgroup_id.to_ne_bytes())
        {
            Ok(()) => log_debug!(
                "{} NFT set entry: family {family}, table {table}, set {set}, cgroup {cgroup_id}",
                if add { "Added" } else { "Deleted" }
            ),
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to {} NFT set entry: family {family}, table {table}, set {set}, cgroup {cgroup_id}, ignoring",
                    if add { "add" } else { "delete" }
                );
            }
        }
    }
}

fn cgroup_apply_devices(m: &mut Manager, u: UnitIdx) -> Result {
    static WARNED: AtomicBool = AtomicBool::new(false);

    let c = m[u].cgroup();
    let path = cgroup_path(m, u).ok_or(Errno::EOWNERDEAD)?.to_owned();
    let mut policy = c.device_policy;

    let mut prog = bpf_devices_cgroup_init(policy, !c.device_allow.is_empty()).map_err(|e| {
        log_unit_warning_errno!(m, u, e, "Failed to initialize device control bpf program")
    })?;

    let allow_list_static = policy == CGroupDevicePolicy::Closed
        || (policy == CGroupDevicePolicy::Auto && !c.device_allow.is_empty());
    let mut any = allow_list_static && bpf_devices_allow_list_static(prog.as_mut()) == Ok(true);

    for a in &c.device_allow {
        if a.permissions.is_empty() {
            continue;
        }
        let r = if path_startswith(&a.path, "/dev/").is_some() {
            bpf_devices_allow_list_device(prog.as_mut(), &a.path, a.permissions)
        } else if let Some(name) = a.path.strip_prefix("block-") {
            bpf_devices_allow_list_major(prog.as_mut(), name, DeviceType::Block, a.permissions)
        } else if let Some(name) = a.path.strip_prefix("char-") {
            bpf_devices_allow_list_major(prog.as_mut(), name, DeviceType::Char, a.permissions)
        } else {
            log_unit_debug!(
                m,
                u,
                "Ignoring device '{}' while writing cgroup attribute.",
                a.path
            );
            continue;
        };
        any |= r == Ok(true);
    }

    if prog.is_some() && !any {
        log_unit_warning!(m, u, "No devices matched by device filter.");
        // The verifier would reject what follows a list without entries, as it cannot be reached.
        policy = CGroupDevicePolicy::Strict;
    }

    let Some(crt) = &mut m[u].cgroup_runtime else {
        return Err(Errno::EOWNERDEAD);
    };
    bpf_devices_apply_policy(prog, policy, any, &path, &mut crt.bpf_device_control_installed).inspect_err(|e| {
        let level = if WARNED.swap(true, Ordering::Relaxed) { LOG_DEBUG } else { LOG_WARNING };
        log_full_errno_field!(
            level,
            e, "Unit {} configures device ACL, but the local system doesn't seem to support the BPF-based device controller.\n\
             Proceeding WITHOUT applying ACL (all devices will be accessible)!\n\
             (This warning is only shown for the first loaded unit using device ACL.)",
            m[u].id
        );
    })
}

fn set_io_weight(m: &Manager, u: UnitIdx, weight: u64) {
    let _ = set_bfq_weight(m, u, None, weight);
    let _ = set_attribute_and_warn(m, u, "io.weight", &format!("default {weight}\n"));
}

/// Best effort: a read-only hierarchy and missing attributes are normal in a container.
fn cgroup_context_apply(m: &mut Manager, u: UnitIdx, apply_mask: CGroupMask, state: ManagerState) {
    if apply_mask.is_empty() {
        return;
    }
    // In a container our root cgroup has attributes, but they belong to the container manager.
    let is_local_root = m[u].has_name(SPECIAL_ROOT_SLICE);
    let is_host_root = unit_has_host_root_cgroup(m, u);
    if cgroup_path(m, u).is_none() {
        return;
    }

    if apply_mask.contains(CGroupMask::CPU) && !is_local_root {
        let c = m[u].cgroup();
        let weight = cgroup_context_cpu_weight(c, state);
        let (quota, period) = (c.cpu_quota_per_sec_usec, c.cpu_quota_period_usec);
        cgroup_apply_cpu_idle(m, u, weight);
        cgroup_apply_cpu_weight(m, u, weight);
        cgroup_apply_cpu_quota(m, u, quota, period);
    }

    if apply_mask.contains(CGroupMask::CPUSET) && !is_local_root {
        let c = m[u].cgroup();
        cgroup_apply_cpuset(m, u, "cpuset.cpus", cgroup_context_allowed_cpus(c, state));
        cgroup_apply_cpuset(m, u, "cpuset.mems", cgroup_context_allowed_mems(c, state));
        if let Some(partition) = c.cpuset_partition {
            cgroup_apply_cpuset_partition(m, u, "cpuset.cpus.partition", partition.as_str());
        }
    }

    if apply_mask.contains(CGroupMask::IO) && !is_local_root {
        let c = m[u].cgroup();
        set_io_weight(m, u, cgroup_context_io_weight(c, state));
        for w in &c.io_device_weights {
            cgroup_apply_io_device_weight(m, u, &w.path, w.weight);
        }
        for l in &c.io_device_limits {
            cgroup_apply_io_device_limit(m, u, &l.path, &l.limits);
        }
        for l in &c.io_device_latencies {
            cgroup_apply_io_device_latency(m, u, &l.path, l.target_usec);
        }
    }

    if apply_mask.contains(CGroupMask::MEMORY) && !is_local_root {
        let c = m[u].cgroup();
        let startup = is_startup(state);
        let choose = |set: bool, startup_value: u64, value: u64| {
            if startup && set { startup_value } else { value }
        };
        cgroup_apply_memory_limit(m, u, "memory.min", c.memory_min);
        cgroup_apply_memory_limit(
            m,
            u,
            "memory.low",
            choose(c.startup_memory_low_set, c.startup_memory_low, c.memory_low),
        );
        cgroup_apply_memory_limit(
            m,
            u,
            "memory.high",
            choose(
                c.startup_memory_high_set,
                c.startup_memory_high,
                c.memory_high,
            ),
        );
        cgroup_apply_memory_limit(
            m,
            u,
            "memory.max",
            choose(c.startup_memory_max_set, c.startup_memory_max, c.memory_max),
        );
        cgroup_apply_memory_limit(
            m,
            u,
            "memory.swap.max",
            choose(
                c.startup_memory_swap_max_set,
                c.startup_memory_swap_max,
                c.memory_swap_max,
            ),
        );
        cgroup_apply_memory_limit(
            m,
            u,
            "memory.zswap.max",
            choose(
                c.startup_memory_zswap_max_set,
                c.startup_memory_zswap_max,
                c.memory_zswap_max,
            ),
        );
        let _ = set_attribute_and_warn(m, u, "memory.oom.group", one_zero(c.memory_oom_group));
        let _ = set_attribute_and_warn(
            m,
            u,
            "memory.zswap.writeback",
            one_zero(c.memory_zswap_writeback),
        );
    }

    if apply_mask.contains(CGroupMask::PIDS) {
        let tasks_max = m[u].cgroup().tasks_max;
        if is_host_root {
            // The kernel has sysctls instead, which are not ours alone: leave them as they are until
            // somebody sets a limit through us, and reset them when that is unset again. A reload
            // makes us forget that we ever changed them.
            let r = if tasks_max.is_set() {
                m.sysctl_pid_max_changed = true;
                procfs_tasks_set_limit(cgroup_tasks_max_resolve(&tasks_max))
            } else if m.sysctl_pid_max_changed {
                procfs_tasks_set_limit(TASKS_MAX)
            } else {
                Ok(())
            };
            if let Err(e) = r {
                log_unit_full_errno!(
                    m,
                    u,
                    log_level_cgroup_write(e),
                    e,
                    "Failed to write to tasks limit sysctls"
                );
            }
        }
        if !is_local_root {
            let value = if tasks_max.is_set() {
                format!("{}\n", cgroup_tasks_max_resolve(&tasks_max))
            } else {
                "max\n".to_owned()
            };
            let _ = set_attribute_and_warn(m, u, "pids.max", &value);
        }
    }

    if apply_mask.contains(CGroupMask::BPF_DEVICES) {
        let _ = cgroup_apply_devices(m, u);
    }
    if apply_mask.contains(CGroupMask::BPF_FIREWALL) {
        cgroup_apply_firewall(m, u);
    }
    if apply_mask.contains(CGroupMask::BPF_FOREIGN) {
        let _ = bpf_foreign_install(m, u);
    }
    if apply_mask.contains(CGroupMask::BPF_SOCKET_BIND) {
        let _ = bpf_socket_bind_install(m, u);
    }
    if apply_mask.contains(CGroupMask::BPF_RESTRICT_NETWORK_INTERFACES) {
        let _ = bpf_restrict_ifaces_install(m, u);
    }
    if apply_mask.contains(CGroupMask::BPF_BIND_NETWORK_INTERFACE) {
        let _ = bpf_bind_network_interface_install(m, u);
    }

    unit_modify_nft_set(m, u, true);
}

fn slices_above(m: &Manager, u: UnitIdx) -> impl Iterator<Item = UnitIdx> + '_ {
    std::iter::successors(m[u].slice_idx(), |slice| m[*slice].slice_idx())
}

fn unit_get_needs_bpf_firewall(m: &Manager, u: UnitIdx) -> bool {
    let has_access_list =
        |c: &CGroupContext| !c.ip_address_allow.is_empty() || !c.ip_address_deny.is_empty();
    let Some(c) = &m[u].cgroup_context else {
        return false;
    };
    c.ip_accounting
        || has_access_list(c)
        || !c.ip_filters_ingress.is_empty()
        || !c.ip_filters_egress.is_empty()
        // The lists of all slices apply too.
        || slices_above(m, u).any(|slice| m[slice].cgroup_context.as_deref().is_some_and(has_access_list))
}

fn unit_get_cgroup_mask(c: &CGroupContext) -> CGroupMask {
    let mut mask = CGroupMask::empty();
    mask.set(
        CGroupMask::CPU,
        cgroup_context_has_cpu_weight(c) || c.cpu_quota_per_sec_usec != USEC_INFINITY,
    );
    mask.set(
        CGroupMask::CPUSET,
        cgroup_context_has_allowed_cpus(c) || cgroup_context_has_allowed_mems(c),
    );
    mask.set(
        CGroupMask::IO,
        c.io_accounting || cgroup_context_has_io_config(c),
    );
    mask.set(
        CGroupMask::MEMORY,
        c.memory_accounting || cgroup_context_has_memory_config(c),
    );
    mask.set(CGroupMask::BPF_DEVICES, cgroup_context_has_device_policy(c));
    mask.set(CGroupMask::PIDS, c.tasks_accounting || c.tasks_max.is_set());
    mask
}

fn unit_get_bpf_mask(m: &Manager, u: UnitIdx, c: &CGroupContext) -> CGroupMask {
    let mut mask = CGroupMask::empty();
    mask.set(CGroupMask::BPF_FIREWALL, unit_get_needs_bpf_firewall(m, u));
    mask.set(CGroupMask::BPF_FOREIGN, !c.bpf_foreign_programs.is_empty());
    mask.set(
        CGroupMask::BPF_SOCKET_BIND,
        !c.socket_bind_allow.is_empty() || !c.socket_bind_deny.is_empty(),
    );
    mask.set(
        CGroupMask::BPF_RESTRICT_NETWORK_INTERFACES,
        !c.restrict_network_interfaces.is_empty(),
    );
    mask.set(
        CGroupMask::BPF_BIND_NETWORK_INTERFACE,
        c.bind_network_interface.is_some(),
    );
    mask
}

/// The controllers the unit needs for itself, none if it is not loaded properly.
pub fn unit_get_own_mask(m: &Manager, u: UnitIdx) -> CGroupMask {
    let unit = &m[u];
    match &unit.cgroup_context {
        Some(c) if unit.load_state == UnitLoadState::Loaded => {
            unit_get_cgroup_mask(c) | unit_get_bpf_mask(m, u, c) | unit_get_delegate_mask(m, u)
        }
        _ => CGroupMask::empty(),
    }
}

pub fn unit_get_delegate_mask(m: &Manager, u: UnitIdx) -> CGroupMask {
    if unit_cgroup_delegate(m, u) {
        m[u].cgroup().delegate_controllers
    } else {
        CGroupMask::empty()
    }
}

/// Of the unit and everything below it.
fn subtree_mask(m: &Manager, u: UnitIdx) -> CGroupMask {
    unit_get_own_mask(m, u) | members_mask(m, u)
}

fn members_mask(m: &Manager, u: UnitIdx) -> CGroupMask {
    if let Some(mask) = m[u]
        .cgroup_runtime
        .as_ref()
        .and_then(|crt| crt.cgroup_members_mask)
    {
        return mask;
    }
    if m[u].unit_type() != UnitType::Slice {
        return CGroupMask::empty();
    }
    let members = m.unit_dependencies(u, UnitDependencyAtom::SLICE_OF);
    members
        .into_iter()
        .fold(CGroupMask::empty(), |mask, member| {
            mask | subtree_mask(m, member)
        })
}

/// What all units below need. Cached, see [`unit_invalidate_cgroup_members_masks`].
pub fn unit_get_members_mask(m: &mut Manager, u: UnitIdx) -> CGroupMask {
    let mask = members_mask(m, u);
    if let Some(crt) = &mut m[u].cgroup_runtime {
        crt.cgroup_members_mask = Some(mask);
    }
    mask
}

/// What all units in the same slice need, including this one.
pub fn unit_get_siblings_mask(m: &mut Manager, u: UnitIdx) -> CGroupMask {
    match m[u].slice_idx() {
        Some(slice) => unit_get_members_mask(m, slice),
        None => subtree_mask(m, u),
    }
}

/// DisableControllers= of the unit and of every slice it is in.
fn unit_get_ancestor_disable_mask(m: &Manager, u: UnitIdx) -> CGroupMask {
    std::iter::once(u)
        .chain(slices_above(m, u))
        .filter_map(|u| m[u].cgroup_context.as_ref())
        .fold(CGroupMask::empty(), |mask, c| mask | c.disable_controllers)
}

/// The controllers that should exist in the cgroup of the unit: a controller is on for all siblings
/// or for none.
fn target_mask(m: &Manager, u: UnitIdx) -> CGroupMask {
    let own_mask = unit_get_own_mask(m, u);
    if (own_mask - m.cgroup_supported).contains(CGroupMask::BPF_FIREWALL) {
        emit_bpf_firewall_warning(m, u);
    }
    let siblings_mask = m[u]
        .slice_idx()
        .map_or_else(|| subtree_mask(m, u), |slice| members_mask(m, slice));
    let mask = own_mask | members_mask(m, u) | siblings_mask;
    (mask & m.cgroup_supported) - unit_get_ancestor_disable_mask(m, u)
}

pub fn unit_get_target_mask(m: &mut Manager, u: UnitIdx) -> CGroupMask {
    // These fill the caches.
    unit_get_members_mask(m, u);
    unit_get_siblings_mask(m, u);
    target_mask(m, u)
}

/// The controllers to turn on for the children of the cgroup.
pub fn unit_get_enable_mask(m: &mut Manager, u: UnitIdx) -> CGroupMask {
    let mask = unit_get_members_mask(m, u);
    (mask & m.cgroup_supported) - unit_get_ancestor_disable_mask(m, u)
}

pub fn unit_invalidate_cgroup_members_masks(m: &mut Manager, u: UnitIdx) {
    let mut next = Some(u);
    while let Some(u) = next {
        let Some(crt) = &mut m[u].cgroup_runtime else {
            return;
        };
        crt.cgroup_members_mask = None;
        next = m[u].slice_idx();
    }
}

fn unit_default_cgroup_path(m: &Manager, u: UnitIdx) -> Result<String> {
    let unit = &m[u];
    if unit.has_name(SPECIAL_ROOT_SLICE) {
        return Ok(m.cgroup_root.clone());
    }
    let slice_path = match unit.slice_idx() {
        Some(slice) if !m[slice].has_name(SPECIAL_ROOT_SLICE) => cg_slice_to_path(&m[slice].id)?,
        _ => String::new(),
    };
    let escaped = cg_escape(&unit.id)?;
    Ok(path_join(&[
        root_path(&m.cgroup_root),
        &slice_path,
        &escaped,
    ]))
}

/// False if the path is the same already, `EEXIST` if it belongs to another unit.
fn unit_set_cgroup_path(m: &mut Manager, u: UnitIdx, path: &str) -> Result<bool> {
    if cgroup_path(m, u) == Some(path) {
        return Ok(false);
    }
    unit_release_cgroup(m, u, true);
    unit_setup_cgroup_runtime(m, u);
    match m.cgroup_unit.get(path) {
        Some(other) if *other != u => return Err(Errno::EEXIST),
        Some(_) => {}
        None => {
            m.cgroup_unit.insert(path.to_owned(), u);
        }
    }
    unit_setup_cgroup_runtime(m, u).cgroup_path = Some(path.to_owned());
    Ok(true)
}

/// The path the cgroup has, or would get.
pub fn unit_get_cgroup_path_with_fallback(m: &Manager, u: UnitIdx) -> Result<String> {
    cgroup_path(m, u).map_or_else(
        || unit_default_cgroup_path(m, u),
        |path| Ok(path.to_owned()),
    )
}

/// `None` if the cgroup is gone, in which case there is nothing to watch.
fn add_cgroup_watch(
    m: &Manager,
    u: UnitIdx,
    path: &str,
    attribute: &str,
    kind: &str,
) -> Result<Option<i32>> {
    let fd = m.cgroup_inotify_fd.as_ref().ok_or(Errno::EBADF)?;
    match inotify_add_watch(
        fd.as_fd(),
        &cg_get_path(path, Some(attribute)),
        libc::IN_MODIFY,
    ) {
        Ok(wd) => Ok(Some(wd)),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(log_unit_error_errno!(
            m,
            u,
            e,
            "Failed to add {kind} inotify watch descriptor for control group {}",
            root_path(path)
        )),
    }
}

/// For the cgroup running empty, and for freezing.
fn unit_watch_cgroup(m: &mut Manager, u: UnitIdx) -> Result {
    let Some(crt) = &m[u].cgroup_runtime else {
        return Ok(());
    };
    let Some(path) = &crt.cgroup_path else {
        return Ok(());
    };
    // The top-level slice never runs empty.
    if crt.cgroup_control_inotify_wd.is_some() || m[u].has_name(SPECIAL_ROOT_SLICE) {
        return Ok(());
    }
    let Some(wd) = add_cgroup_watch(m, u, path, "cgroup.events", "control")? else {
        return Ok(());
    };
    unit_setup_cgroup_runtime(m, u).cgroup_control_inotify_wd = Some(wd);
    m.cgroup_control_inotify_wd_unit.insert(wd, u);
    Ok(())
}

/// For the kernel killing processes because of memory.
fn unit_watch_cgroup_memory(m: &mut Manager, u: UnitIdx) -> Result {
    let Some(crt) = &m[u].cgroup_runtime else {
        return Ok(());
    };
    let Some(path) = &crt.cgroup_path else {
        return Ok(());
    };
    // The attribute exists only with the controller, so this belongs to memory accounting. Inner
    // nodes are left out to have one message for a process, not one per level.
    if !m[u]
        .cgroup_context
        .as_ref()
        .is_some_and(|c| c.memory_accounting)
        || m[u].unit_type() == UnitType::Slice
        || crt.cgroup_memory_inotify_wd.is_some()
    {
        return Ok(());
    }
    let Some(wd) = add_cgroup_watch(m, u, path, "memory.events", "memory")? else {
        return Ok(());
    };
    unit_setup_cgroup_runtime(m, u).cgroup_memory_inotify_wd = Some(wd);
    m.cgroup_memory_inotify_wd_unit.insert(wd, u);
    Ok(())
}

fn unit_update_cgroup(
    m: &mut Manager,
    u: UnitIdx,
    target_mask: CGroupMask,
    enable_mask: CGroupMask,
    state: ManagerState,
) -> Result {
    if m[u].cgroup_context.is_none() {
        return Ok(());
    }

    let set_path = cgroup_path(m, u).is_none();
    let cgroup = unit_get_cgroup_path_with_fallback(m, u)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to get cgroup path"))?;
    let created = cg_create(&cgroup).map_err(|e| {
        log_unit_error_errno!(m, u, e, "Failed to create cgroup {}", root_path(&cgroup))
    })?;

    if set_path && let Err(e) = unit_set_cgroup_path(m, u, &cgroup) {
        if e == Errno::EEXIST {
            log_unit_error_errno_field!(
                m,
                u,
                Errno::EEXIST,
                "Picked control group '{}' as default, but it's in use already.",
                root_path(&cgroup)
            );
            return Err(e);
        }
        return Err(log_unit_error_errno!(
            m,
            u,
            e,
            "Failed to set unit's control group path to '{}'",
            root_path(&cgroup)
        ));
    }

    let full_path = cg_get_path(&cgroup, None);
    let cgroup_id = path_to_handle_u64(&full_path).unwrap_or_else(|e| {
        log_unit_full_errno!(
            m,
            u,
            if errno_is_not_supported(e) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            },
            e,
            "Failed to get cgroup ID of cgroup {full_path}, ignoring"
        );
        0
    });
    unit_setup_cgroup_runtime(m, u).cgroup_id = cgroup_id;

    let _ = unit_watch_cgroup(m, u);
    let _ = unit_watch_cgroup_memory(m, u);

    // Which controllers are on in a delegated cgroup is up to the delegate, except in the beginning.
    if created || !unit_cgroup_delegate(m, u) {
        let result_mask = cg_enable(m.cgroup_supported, enable_mask, &cgroup).unwrap_or_else(|e| {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to enable/disable controllers on cgroup {}, ignoring",
                root_path(&cgroup)
            );
            CGroupMask::empty()
        });
        unit_setup_cgroup_runtime(m, u).cgroup_enabled_mask = result_mask;
    }
    unit_setup_cgroup_runtime(m, u).cgroup_realized_mask = target_mask;

    cgroup_context_apply(m, u, target_mask, state);
    cgroup_xattr_apply(m, u);

    // For other units this is done before they start. We however run already when our scope is made.
    if m[u].has_name(SPECIAL_INIT_SCOPE) {
        for t in PressureResource::ALL {
            let _ = manager_setup_pressure_event_source(m, *t);
        }
    }
    Ok(())
}

/// The path below the root of our hierarchy, for asking the system manager to do something there.
fn path_for_system_manager<'a>(m: &Manager, path: &'a str) -> Result<&'a str> {
    let flags = PathStartsWithFlags::RETURN_LEADING_SLASH | PathStartsWithFlags::REFUSE_DOT_DOT;
    path_startswith_full(path, &m.cgroup_root, flags).ok_or(Errno::EINVAL)
}

const SYSTEMD_DESTINATION: Option<&str> = Some("org.freedesktop.systemd1");
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const SYSTEMD_MANAGER_INTERFACE: Option<&str> = Some("org.freedesktop.systemd1.Manager");

fn unit_attach_pid_to_cgroup_via_bus(
    m: &Manager,
    u: UnitIdx,
    path: &str,
    pid: libc::pid_t,
) -> Result {
    if m.is_system() {
        return Err(Errno::EINVAL);
    }
    let bus = m.bus.system_bus.as_ref().ok_or(Errno::EIO)?;
    let pp = path_for_system_manager(m, path)?;
    // No unit name stands for the unit of the caller, i.e. our user@.service.
    let args = ("", pp, vec![pid as u32]);
    bus.call_method(
        SYSTEMD_DESTINATION,
        SYSTEMD_PATH,
        SYSTEMD_MANAGER_INTERFACE,
        "AttachProcessesToUnit",
        &args,
    )
    .map(drop)
    .map_err(|e| {
        log_unit_debug_errno_field!(
            m,
            u,
            e,
            "Failed to attach unit process {pid} via the bus: {}",
            e.bus_error_message()
        );
        e.errno()
    })
}

/// Returns how many processes were moved. Those that are gone already do not make it fail.
pub fn unit_attach_pids_to_cgroup(
    m: &mut Manager,
    u: UnitIdx,
    pids: &[PidRef],
    suffix_path: Option<&str>,
) -> Result<usize> {
    if m[u].cgroup_context.is_none() {
        return Err(Errno::EINVAL);
    }
    if pids.is_empty() {
        return Ok(0);
    }
    unit_realize_cgroup(m, u)?;

    let path = cgroup_path(m, u).unwrap_or_default();
    let p = match suffix_path.filter(|s| !s.is_empty()) {
        None => root_path(path).to_owned(),
        Some(suffix) => path_join(&[path, suffix]),
    };

    let mut ret = Ok(0);
    for pid in pids {
        // There is no way to move a process by pidfd, so at least keep the race short.
        if let Err(e) = pidref_verify(pid) {
            log_unit_info_errno!(
                m,
                u,
                e,
                "PID {} vanished before we could move it to target cgroup '{p}', skipping",
                pid.pid
            );
            continue;
        }
        if let Err(e) = cg_attach(&p, pid.pid) {
            // The system manager may be allowed to move processes between subtrees of which we do
            // not own the common parent.
            let again = m.is_user() && errno_is_privilege(e);
            log_unit_full_errno!(
                m,
                u,
                if again { LOG_DEBUG } else { LOG_INFO },
                e,
                "Couldn't move process {} to{} requested cgroup '{p}'",
                pid.pid,
                if again { " directly" } else { "" }
            );
            let via_bus = if again {
                unit_attach_pid_to_cgroup_via_bus(m, u, &p, pid.pid)
            } else {
                Err(e)
            };
            if let Err(z) = via_bus {
                if again {
                    log_unit_info_errno!(
                        m,
                        u,
                        z,
                        "Couldn't move process {} to requested cgroup '{p}' (directly or via the system bus)",
                        pid.pid
                    );
                }
                ret = ret.and(Err(e));
                continue;
            }
        }
        unit_remove_from_cgroup_empty_queue(m, u);
        ret = ret.map(|n| n + 1);
    }
    ret
}

pub fn unit_remove_subcgroup(m: &mut Manager, u: UnitIdx, suffix_path: &str) -> Result {
    if m[u].cgroup_context.is_none() {
        return Err(Errno::EINVAL);
    }
    if !unit_cgroup_delegate(m, u) {
        return Err(Errno::ENOMEDIUM);
    }
    let path = cgroup_path(m, u).ok_or(Errno::EOWNERDEAD)?;

    // The cgroup of the unit itself is not deleted this way.
    let delete_root = !empty_or_root(Some(suffix_path));
    let d = if delete_root {
        path_join(&[path, suffix_path])
    } else {
        root_path(path).to_owned()
    };
    log_unit_debug!(m, u, "Removing subcgroup '{d}'...");
    cg_trim(&d, delete_root).map_err(|e| {
        let verb = if delete_root { "remove" } else { "trim" };
        log_unit_debug_errno!(m, u, e, "Failed to fully {verb} cgroup '{d}'")
    })
}

// `cgroup_realized_mask` only matters for v1 controllers, `cgroup_enabled_mask` only for v2 ones. The
// BPF ones do not show up in the attributes of the kernel, so they are left out of the comparisons.

fn unit_has_mask_realized(
    m: &Manager,
    u: UnitIdx,
    target_mask: CGroupMask,
    enable_mask: CGroupMask,
) -> bool {
    m[u].cgroup_runtime.as_ref().is_some_and(|crt| {
        crt.cgroup_path.is_some()
            && !(crt.cgroup_realized_mask ^ target_mask).intersects(CGroupMask::V1)
            && !(crt.cgroup_enabled_mask ^ enable_mask).intersects(CGroupMask::V2)
            && crt.cgroup_invalidated_mask.is_empty()
    })
}

/// Whether there is nothing to turn off anymore.
fn unit_has_mask_disables_realized(
    m: &Manager,
    u: UnitIdx,
    target_mask: CGroupMask,
    enable_mask: CGroupMask,
) -> bool {
    m[u].cgroup_runtime.as_ref().is_none_or(|crt| {
        crt.cgroup_path.is_none()
            || (crt
                .cgroup_realized_mask
                .contains(target_mask & CGroupMask::V1)
                && crt
                    .cgroup_enabled_mask
                    .contains(enable_mask & CGroupMask::V2))
    })
}

/// Whether there is nothing to turn on anymore.
fn unit_has_mask_enables_realized(
    m: &Manager,
    u: UnitIdx,
    target_mask: CGroupMask,
    enable_mask: CGroupMask,
) -> bool {
    m[u].cgroup_runtime.as_ref().is_some_and(|crt| {
        crt.cgroup_path.is_some()
            && crt
                .cgroup_realized_mask
                .contains(target_mask & CGroupMask::V1)
            && crt
                .cgroup_enabled_mask
                .contains(enable_mask & CGroupMask::V2)
    })
}

pub fn unit_add_to_cgroup_realize_queue(m: &mut Manager, u: UnitIdx) {
    m.cgroup_realize_queue.append(u);
}

fn unit_realize_cgroup_now_enable(m: &mut Manager, u: UnitIdx, state: ManagerState) -> Result {
    // Without the parent nothing can be turned on here.
    if let Some(slice) = m[u].slice_idx() {
        unit_realize_cgroup_now_enable(m, slice, state)?;
    }
    let target_mask = unit_get_target_mask(m, u);
    let enable_mask = unit_get_enable_mask(m, u);
    if unit_has_mask_enables_realized(m, u, target_mask, enable_mask) {
        return Ok(());
    }
    let (realized, enabled) = m[u]
        .cgroup_runtime
        .as_ref()
        .map_or_else(Default::default, |crt| {
            (crt.cgroup_realized_mask, crt.cgroup_enabled_mask)
        });
    unit_update_cgroup(m, u, realized | target_mask, enabled | enable_mask, state)
}

fn unit_realize_cgroup_now_disable(m: &mut Manager, u: UnitIdx, state: ManagerState) -> Result {
    if m[u].unit_type() != UnitType::Slice {
        return Ok(());
    }
    for member in m.unit_dependencies(u, UnitDependencyAtom::SLICE_OF) {
        // One that was never realized does not keep any controllers busy.
        if cgroup_path(m, member).is_none() {
            continue;
        }
        let _ = unit_realize_cgroup_now_disable(m, member, state);

        let target_mask = unit_get_target_mask(m, member);
        let enable_mask = unit_get_enable_mask(m, member);
        if unit_has_mask_disables_realized(m, member, target_mask, enable_mask) {
            continue;
        }
        let Some(crt) = &m[member].cgroup_runtime else {
            continue;
        };
        let (target_mask, enable_mask) = (
            crt.cgroup_realized_mask & target_mask,
            crt.cgroup_enabled_mask & enable_mask,
        );
        unit_update_cgroup(m, member, target_mask, enable_mask, state)?;
    }
    Ok(())
}

/// Controllers can be turned on only from the root downwards, and turned off only from the leaves
/// upwards. So first everything below the unit gives up what it should not have, then all slices
/// above get what is missing, and then it is the unit's turn. Turning something off in the slices
/// above is left to them, as this may concern units that are not even related to this one.
fn unit_realize_cgroup_now(m: &mut Manager, u: UnitIdx, state: ManagerState) -> Result {
    m.cgroup_realize_queue.remove(u);

    let target_mask = unit_get_target_mask(m, u);
    let enable_mask = unit_get_enable_mask(m, u);
    if unit_has_mask_realized(m, u, target_mask, enable_mask) {
        return Ok(());
    }

    unit_realize_cgroup_now_disable(m, u, state)?;
    if let Some(slice) = m[u].slice_idx() {
        unit_realize_cgroup_now_enable(m, slice, state)?;
    }
    unit_update_cgroup(m, u, target_mask, enable_mask, state)?;
    if let Some(crt) = &mut m[u].cgroup_runtime {
        crt.cgroup_invalidated_mask = CGroupMask::empty();
    }
    Ok(())
}

/// Returns the number of units that were dealt with.
pub fn manager_dispatch_cgroup_realize_queue(m: &mut Manager) -> u32 {
    let state = manager_state(m);
    let mut n = 0;
    while let Some(u) = m.cgroup_realize_queue.head() {
        if unit_active_state(m, u).is_inactive_or_failed() {
            m.cgroup_realize_queue.remove(u);
            continue;
        }
        if let Err(e) = unit_realize_cgroup_now(m, u, state) {
            log_warning_errno!(
                e,
                "Failed to realize cgroups for queued unit {}, ignoring",
                m[u].id
            );
        }
        n += 1;
    }
    n
}

/// The family are the members of the slice and of every slice above, for which other controllers may
/// be needed when one of them changes. Has to be called with a slice.
pub fn unit_add_family_to_cgroup_realize_queue(m: &mut Manager, u: UnitIdx) {
    debug_assert_eq!(m[u].unit_type(), UnitType::Slice, "a family without slice");

    let mut next = Some(u);
    while let Some(u) = next {
        if let Some(crt) = &mut m[u].cgroup_runtime {
            crt.cgroup_members_mask = None;
        }
        for member in m.unit_dependencies(u, UnitDependencyAtom::SLICE_OF) {
            if unit_active_state(m, member).is_inactive_or_failed()
                || cgroup_path(m, member).is_none()
            {
                continue;
            }
            let target_mask = unit_get_target_mask(m, member);
            let enable_mask = unit_get_enable_mask(m, member);
            if !unit_has_mask_realized(m, member, target_mask, enable_mask) {
                unit_add_to_cgroup_realize_queue(m, member);
            }
        }
        // After its children.
        unit_add_to_cgroup_realize_queue(m, u);
        next = m[u].slice_idx();
    }
}

/// Creates the cgroup of the unit with those of all slices above, right away. The rest of the family
/// follows in the next iteration of the event loop.
pub fn unit_realize_cgroup(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].cgroup_context.is_none() {
        return Ok(());
    }
    if let Some(slice) = m[u].slice_idx() {
        unit_add_family_to_cgroup_realize_queue(m, slice);
    }
    let state = manager_state(m);
    unit_realize_cgroup_now(m, u, state)
}

fn remove_cgroup_watch(m: &Manager, u: UnitIdx, wd: i32, kind: &str) {
    let fd = m
        .cgroup_inotify_fd
        .as_ref()
        .map_or(-libc::EBADF, AsRawFd::as_raw_fd);
    // SAFETY: only takes numbers, and fails if they are not valid.
    if let Err(e) = Errno::result(unsafe { libc::inotify_rm_watch(fd, wd) }) {
        log_unit_debug_errno!(
            m,
            u,
            e,
            "Failed to remove cgroup {kind} inotify watch {wd} for {}, ignoring",
            m[u].id
        );
    }
}

/// Forgets the cgroup without touching it, as it has to stay when we re-execute ourselves.
pub fn unit_release_cgroup(m: &mut Manager, u: UnitIdx, drop_cgroup_runtime: bool) {
    let Some(crt) = &mut m[u].cgroup_runtime else {
        return;
    };
    let path = crt.cgroup_path.take();
    let control_wd = crt.cgroup_control_inotify_wd.take();
    let memory_wd = crt.cgroup_memory_inotify_wd.take();

    if let Some(path) = path {
        m.cgroup_unit.remove(&path);
    }
    if let Some(wd) = control_wd {
        remove_cgroup_watch(m, u, wd, "control");
        m.cgroup_control_inotify_wd_unit.remove(&wd);
    }
    if let Some(wd) = memory_wd {
        remove_cgroup_watch(m, u, wd, "memory");
        m.cgroup_memory_inotify_wd_unit.remove(&wd);
    }
    if drop_cgroup_runtime {
        m[u].cgroup_runtime = None;
    }
}

/// `ENXIO` if there never was a cgroup, `EOWNERDEAD` if it is gone.
pub fn unit_cgroup_is_empty(m: &Manager, u: UnitIdx) -> Result<bool> {
    let crt = m[u].cgroup_runtime.as_ref().ok_or(Errno::ENXIO)?;
    let path = crt.cgroup_path.as_deref().ok_or(Errno::EOWNERDEAD)?;
    cg_is_empty(path).map_err(|e| {
        log_unit_debug_errno!(
            m,
            u,
            e,
            "Failed to determine whether cgroup {} is empty",
            root_path(path)
        )
    })
}

/// As long as there are processes, e.g. ones that cannot be killed, the cgroup is kept so that they
/// can still be attributed to the unit, and cleaned up later. The runtime data stays in any case,
/// because the usage is shown after the unit stopped.
fn unit_maybe_release_cgroup(m: &mut Manager, u: UnitIdx) -> bool {
    let release = unit_cgroup_is_empty(m, u) == Ok(true);
    if release {
        unit_release_cgroup(m, u, false);
    }
    release
}

fn unit_prune_cgroup_via_bus(m: &Manager, u: UnitIdx) -> Result {
    if m.is_system() {
        return Err(Errno::EINVAL);
    }
    let bus = m.bus.system_bus.as_ref().ok_or(Errno::EIO)?;
    let path = cgroup_path(m, u).ok_or(Errno::EOWNERDEAD)?;
    let args = ("", path_for_system_manager(m, path)?, 0u64);
    bus.call_method(
        SYSTEMD_DESTINATION,
        SYSTEMD_PATH,
        SYSTEMD_MANAGER_INTERFACE,
        "RemoveSubgroupFromUnit",
        &args,
    )
    .map(drop)
    .map_err(|e| {
        log_unit_debug_errno_field!(
            m,
            u,
            e,
            "Failed to trim cgroup via the bus: {}",
            e.bus_error_message()
        );
        e.errno()
    })
}

/// Removes the cgroup if that is possible.
pub fn unit_prune_cgroup(m: &mut Manager, u: UnitIdx) {
    if cgroup_path(m, u).is_none() {
        return;
    }

    // Remember what has been used. IP accounting is kept in maps of our own.
    let _ = unit_get_cpu_usage(m, u);
    for metric in &CGroupMemoryAccountingMetric::ALL[..CGROUP_MEMORY_METRICS_CACHED] {
        let _ = unit_get_memory_accounting(m, u, *metric);
    }
    let _ = unit_update_io_accounting(m, u);

    let _ = bpf_restrict_fs_cleanup(m, u);
    unit_modify_nft_set(m, u, false);

    let is_root_slice = m[u].has_name(SPECIAL_ROOT_SLICE);
    let path = cgroup_path(m, u).unwrap_or_default();
    if let Err(e) = cg_trim(path, !is_root_slice) {
        if unit_prune_cgroup_via_bus(m, u).is_ok() {
            log_unit_debug!(
                m,
                u,
                "Failed to destroy cgroup {} on our own ({}), but worked when talking to PID 1.",
                root_path(path),
                strerror(e)
            );
        } else {
            // Probably there is a process left. The cgroup may still be removed later with the slice,
            // so go on: the next start must not rely on it.
            log_unit_full_errno!(
                m,
                u,
                if e == Errno::EBUSY {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                },
                e,
                "Failed to destroy cgroup {}, ignoring",
                root_path(path)
            );
        }
    }

    if is_root_slice || !unit_maybe_release_cgroup(m, u) {
        return;
    }
    if let Some(crt) = &mut m[u].cgroup_runtime {
        crt.cgroup_realized_mask = CGroupMask::empty();
        crt.cgroup_enabled_mask = CGroupMask::empty();
        crt.bpf_device_control_installed = None;
    }
}

/// The only child of ours in the cgroup, `ENODATA` if there is none or more than one.
pub fn unit_search_main_pid(m: &Manager, u: UnitIdx) -> Result<PidRef> {
    let mut f = cg_enumerate_processes(cgroup_path(m, u).ok_or(Errno::ENXIO)?)?;
    let mut found: Option<PidRef> = None;
    while let Some(pid) = cg_read_pidref(&mut f, CGroupFlags::DONT_SKIP_UNMAPPED)? {
        // The kernel may list a process twice.
        if found.as_ref().is_some_and(|f| pidref_equal(f, &pid))
            || pidref_is_my_child(&pid) != Ok(true)
        {
            continue;
        }
        if found.replace(pid).is_some() {
            return Err(Errno::ENODATA);
        }
    }
    found.ok_or(Errno::ENODATA)
}

fn reenable_oneshot(m: &mut Manager, source: SourceId, name: &str) {
    if let Err(e) = m.event.set_enabled(source, Enabled::OneShot) {
        log_debug_errno!(e, "Failed to reenable cgroup {name} event source, ignoring");
    }
}

fn on_cgroup_empty_event(m: &mut Manager, source: SourceId, _: Fired) -> Result {
    let Some(u) = m.cgroup_empty_queue.pop() else {
        return Ok(());
    };
    if !m.cgroup_empty_queue.is_empty() {
        reenable_oneshot(m, source, "empty");
    }

    // That processes were killed has to be known before the unit finds out that it is empty.
    let _ = unit_check_oom(m, u);
    let _ = unit_check_oomd_kill(m, u);

    unit_add_to_gc_queue(m, u);

    if unit_active_state(m, u).is_inactive_or_failed() {
        unit_prune_cgroup(m, u);
    } else if let Some(notify_cgroup_empty) = unit_vtable(m, u).notify_cgroup_empty {
        notify_cgroup_empty(m, u);
    }
    Ok(())
}

/// The queue is dispatched with a lower priority than SIGCHLD, which says more about what happened.
fn unit_add_to_cgroup_empty_queue(m: &mut Manager, u: UnitIdx) {
    if !m.cgroup_empty_queue.prepend(u) {
        return;
    }
    if let Some(source) = m.cgroup_empty_event_source
        && let Err(e) = m.event.set_enabled(source, Enabled::OneShot)
    {
        log_debug_errno!(e, "Failed to enable cgroup empty event source");
    }
}

fn unit_remove_from_cgroup_empty_queue(m: &mut Manager, u: UnitIdx) {
    m.cgroup_empty_queue.remove(u);
}

/// The number in an extended attribute, 0 if there is none.
fn get_xattr_u64(path: &str, name: &str) -> Result<u64> {
    let value = match cg_get_xattr(path, name) {
        Ok(value) => value,
        Err(e) if errno_is_xattr_absent(e) => return Ok(0),
        Err(e) => return Err(e),
    };
    if value.is_empty() {
        return Ok(0);
    }
    safe_atou64(std::str::from_utf8(&value).ok().ok_or(Errno::EINVAL)?)
}

/// Whether systemd-oomd killed something since the last check.
pub fn unit_check_oomd_kill(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    let Some(path) = cgroup_path(m, u) else {
        return Ok(false);
    };
    let path = path.to_owned();
    let n = get_xattr_u64(&path, "user.oomd_ooms")?;
    let last = std::mem::replace(
        &mut unit_setup_cgroup_runtime(m, u).managed_oom_kill_last,
        n,
    );
    if n <= last {
        return Ok(false);
    }

    let id = &m[u].id;
    match get_xattr_u64(&path, "user.oomd_kill").unwrap_or(0) {
        0 => log_unit_struct!(
            m,
            u,
            LOG_NOTICE,
            ["MESSAGE_ID" => SD_MESSAGE_UNIT_OOMD_KILL],
            "{id}: systemd-oomd killed some process(es) in this unit."
        ),
        n => log_unit_struct!(
            m,
            u,
            LOG_NOTICE,
            ["MESSAGE_ID" => SD_MESSAGE_UNIT_OOMD_KILL, "N_PROCESSES" => n],
            "{id}: systemd-oomd killed {n} process(es) in this unit."
        ),
    }
    unit_notify_cgroup_oom(m, u, true);
    Ok(true)
}

/// Whether the kernel killed something since the last check.
pub fn unit_check_oom(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    let Some(path) = cgroup_path(m, u) else {
        return Ok(false);
    };

    // With memory.oom.group the whole cgroup goes at once, which has a counter of its own on newer
    // kernels.
    let mut group_kills = None;
    if m[u].cgroup().memory_oom_group {
        group_kills = match cg_get_keyed_attribute_uint64(
            path,
            "memory.events.local",
            "oom_group_kill",
        ) {
            Ok(c) => Some(c),
            Err(Errno::ENOENT | Errno::ENXIO) => None,
            Err(e) => {
                return Err(log_unit_debug_errno!(
                    m,
                    u,
                    e,
                    "Failed to read oom_group_kill field of memory.events.local cgroup attribute, ignoring"
                ));
            }
        };
    }
    let kills = match group_kills {
        Some(c) => c,
        None => match cg_get_keyed_attribute_uint64(path, "memory.events", "oom_kill") {
            Ok(c) => c,
            Err(Errno::ENOENT | Errno::ENXIO) => 0,
            Err(e) => {
                return Err(log_unit_debug_errno!(
                    m,
                    u,
                    e,
                    "Failed to read oom_kill field of memory.events cgroup attribute"
                ));
            }
        },
    };

    let last = std::mem::replace(&mut unit_setup_cgroup_runtime(m, u).oom_kill_last, kills);
    if kills <= last {
        return Ok(false);
    }
    log_unit_struct!(
        m,
        u,
        LOG_NOTICE,
        ["MESSAGE_ID" => SD_MESSAGE_UNIT_OUT_OF_MEMORY],
        "{}: The kernel OOM killer killed some processes in this unit.",
        m[u].id
    );
    unit_notify_cgroup_oom(m, u, false);
    Ok(true)
}

fn on_cgroup_oom_event(m: &mut Manager, source: SourceId, _: Fired) -> Result {
    let Some(u) = m.cgroup_oom_queue.pop() else {
        return Ok(());
    };
    if !m.cgroup_oom_queue.is_empty() {
        reenable_oneshot(m, source, "oom");
    }
    let _ = unit_check_oom(m, u);
    unit_add_to_gc_queue(m, u);
    Ok(())
}

fn unit_add_to_cgroup_oom_queue(m: &mut Manager, u: UnitIdx) {
    if m.cgroup_oom_queue.contains(u) || cgroup_path(m, u).is_none() {
        return;
    }
    m.cgroup_oom_queue.prepend(u);

    let source = match m.cgroup_oom_event_source {
        Some(source) => source,
        None => {
            let source = match m.event.add_defer(Rc::new(on_cgroup_oom_event)) {
                Ok(source) => source,
                Err(e) => {
                    log_error_errno!(e, "Failed to create cgroup oom event source");
                    return;
                }
            };
            if let Err(e) = m.event.set_priority(source, EVENT_PRIORITY_CGROUP_OOM) {
                log_error_errno!(e, "Failed to set priority of cgroup oom event source");
                m.event.remove(source);
                return;
            }
            m.event.set_description(source, "cgroup-oom");
            m.cgroup_oom_event_source = Some(source);
            source
        }
    };
    if let Err(e) = m.event.set_enabled(source, Enabled::OneShot) {
        log_error_errno!(e, "Failed to enable cgroup oom event source");
    }
}

/// The kernel merges notifications, so this acts on the state as if it was seen for the first time.
fn unit_check_cgroup_events(m: &mut Manager, u: UnitIdx) -> Result {
    let Some(path) = cgroup_path(m, u) else {
        return Ok(());
    };
    let [populated, frozen] =
        cg_get_keyed_attribute(path, "cgroup.events", &["populated", "frozen"])?;

    if populated == "1" {
        unit_remove_from_cgroup_empty_queue(m, u);
    } else {
        unit_add_to_cgroup_empty_queue(m, u);
    }

    // Somebody else froze it if we did not ask for that, which is none of our business.
    if matches!(
        m[u].freezer_state,
        FreezerState::Freezing | FreezerState::FreezingByParent | FreezerState::Thawing
    ) {
        unit_freezer_complete(
            m,
            u,
            if frozen == "0" {
                FreezerState::Running
            } else {
                FreezerState::Frozen
            },
        );
    }
    Ok(())
}

fn on_cgroup_inotify_event(m: &mut Manager, _: SourceId, _: Fired) -> Result {
    loop {
        let Some(fd) = &m.cgroup_inotify_fd else {
            return Ok(());
        };
        let mut buffer = [0; INOTIFY_EVENT_MAX];
        let n = match nix::unistd::read(fd, &mut buffer) {
            Ok(n) => n,
            Err(e) if errno_is_transient(e) => return Ok(()),
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to read control group inotify events"
                ));
            }
        };
        for e in inotify_events(&buffer[..n], LOG_WARNING) {
            // Neither an overflow of the queue nor the end of a watch says anything about a unit.
            if e.wd < 0 || e.mask & libc::IN_IGNORED != 0 {
                continue;
            }
            // Events that were queued before a watch was removed find no unit anymore.
            if let Some(u) = m.cgroup_control_inotify_wd_unit.get(&e.wd).copied() {
                let _ = unit_check_cgroup_events(m, u);
            }
            if let Some(u) = m.cgroup_memory_inotify_wd_unit.get(&e.wd).copied() {
                unit_add_to_cgroup_oom_queue(m, u);
            }
        }
    }
}

fn cg_bpf_mask_supported() -> Result<CGroupMask> {
    let mut mask = CGroupMask::empty();
    if bpf_program_supported().is_ok() {
        mask |= CGroupMask::BPF_FIREWALL | CGroupMask::BPF_DEVICES | CGroupMask::BPF_FOREIGN;
    }
    mask.set(CGroupMask::BPF_SOCKET_BIND, bpf_socket_bind_supported()?);
    mask.set(
        CGroupMask::BPF_RESTRICT_NETWORK_INTERFACES,
        bpf_restrict_ifaces_supported()?,
    );
    mask.set(
        CGroupMask::BPF_BIND_NETWORK_INTERFACE,
        bpf_bind_network_interface_supported()?,
    );
    Ok(mask)
}

pub fn manager_setup_cgroup(m: &mut Manager) -> Result {
    let own_path = cg_pid_get_path(0)
        .map_err(|e| log_error_errno!(e, "Cannot determine cgroup we are running in"))?;
    // We may be in our scope already. Without a slash at the end even if it is the root, other
    // paths can be appended to it.
    let root = own_path
        .strip_suffix(SPECIAL_INIT_SCOPE)
        .filter(|r| r.ends_with('/'))
        .unwrap_or(&own_path);
    m.cgroup_root = root.trim_end_matches('/').to_owned();

    m.pin_cgroupfs_fd = None;
    let fd = open(
        "/sys/fs/cgroup",
        OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY,
        Mode::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to pin cgroup hierarchy"))?;
    m.pin_cgroupfs_fd = Some(fd);

    m.event.drop_source(&mut m.cgroup_empty_event_source);
    let source = m
        .event
        .add_defer(Rc::new(on_cgroup_empty_event))
        .map_err(|e| log_error_errno!(e, "Failed to create cgroup empty event source"))?;
    m.cgroup_empty_event_source = Some(source);
    // A cgroup running empty is the last safety net: notifications and SIGCHLD tell more, so they are
    // looked at first.
    m.event
        .set_priority(source, EVENT_PRIORITY_CGROUP_EMPTY)
        .map_err(|e| log_error_errno!(e, "Failed to set priority of cgroup empty event source"))?;
    m.event
        .set_enabled(source, Enabled::Off)
        .map_err(|e| log_error_errno!(e, "Failed to disable cgroup empty event source"))?;
    m.event.set_description(source, "cgroup-empty");

    m.event.drop_source(&mut m.cgroup_inotify_event_source);
    m.cgroup_inotify_fd = None;
    let fd = inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to create control group inotify object"))?;
    let raw_fd = m.cgroup_inotify_fd.insert(fd).as_raw_fd();
    let source = m
        .event
        .add_io(
            raw_fd,
            libc::EPOLLIN as u32,
            Rc::new(on_cgroup_inotify_event),
        )
        .map_err(|e| log_error_errno!(e, "Failed to watch control group inotify object"))?;
    m.cgroup_inotify_event_source = Some(source);
    // This only fills the queues that the other sources work on.
    m.event
        .set_priority(source, EVENT_PRIORITY_CGROUP_INOTIFY)
        .map_err(|e| log_error_errno!(e, "Failed to set priority of inotify event source"))?;
    m.event.set_description(source, "cgroup-inotify");

    // Processes in an inner node would keep us from turning on controllers below it.
    let scope_path = format!("{}/{SPECIAL_INIT_SCOPE}", m.cgroup_root);
    match cg_create_and_attach(&scope_path, 0) {
        Ok(_) => {
            if let Err(e) = cg_migrate(&m.cgroup_root, &scope_path, CGroupFlags::empty()) {
                log_warning_errno!(e, "Couldn't move remaining userspace processes, ignoring");
            }
        }
        Err(_) if m.is_test_run() => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to create {scope_path} control group"
            ));
        }
    }

    m.cgroup_supported = cg_mask_supported_subtree(&m.cgroup_root)
        .map_err(|e| log_error_errno!(e, "Failed to determine supported controllers"))?;
    m.cgroup_supported |= cg_bpf_mask_supported().map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine supported bpf-based pseudo-controllers"
        )
    })?;

    for c in CGroupController::ALL {
        log_debug!(
            "Controller '{c}' supported: {}",
            yes_no(m.cgroup_supported.contains(c.mask()))
        );
    }
    Ok(())
}

pub fn manager_shutdown_cgroup(m: &mut Manager, delete: bool) {
    // We are in there ourselves, so it cannot be deleted completely. Before the setup the path is empty,
    // which would stand for the root of the whole system.
    if delete
        && m.pin_cgroupfs_fd.is_some()
        && !m.test_run_flags.contains(ManagerTestRunFlags::MINIMAL)
    {
        let _ = cg_trim(&m.cgroup_root, false);
    }
    m.event.drop_source(&mut m.cgroup_empty_event_source);
    m.cgroup_control_inotify_wd_unit.clear();
    m.cgroup_memory_inotify_wd_unit.clear();
    m.event.drop_source(&mut m.cgroup_inotify_event_source);
    m.cgroup_inotify_fd = None;
    m.pin_cgroupfs_fd = None;
    m.cgroup_root.clear();
}

/// The unit of the cgroup, or of the closest one above that belongs to any.
pub fn manager_get_unit_by_cgroup(m: &Manager, cgroup: &str) -> Option<UnitIdx> {
    let mut path = cgroup;
    loop {
        if let Some(u) = m.cgroup_unit.get(path) {
            return Some(*u);
        }
        path = &path[..path.rfind('/').filter(|slash| *slash > 0)?];
    }
}

pub fn manager_get_unit_by_pidref_cgroup(m: &Manager, pid: &PidRef) -> Option<UnitIdx> {
    manager_get_unit_by_cgroup(m, &cg_pidref_get_path(pid).ok()?)
}

pub fn manager_get_unit_by_pidref_watching(m: &Manager, pid: &PidRef) -> Option<UnitIdx> {
    if !pidref_is_set(pid) {
        return None;
    }
    // The map only knows numbers, which may belong to another process by now.
    let watching = m.watch_pids.get(&pid.pid)?;
    watching
        .iter()
        .copied()
        .find(|u| m[*u].pids.iter().any(|p| pidref_equal(p, pid)))
}

/// Several units can be interested in a process. The one whose cgroup it is in comes first, since
/// its children will be there as well.
pub fn manager_get_unit_by_pidref(m: &Manager, pid: &PidRef) -> Option<UnitIdx> {
    if !pidref_is_set(pid) {
        return None;
    }
    if pidref_is_self(pid) {
        return m.unit(SPECIAL_INIT_SCOPE);
    }
    if pid.pid == 1 {
        return None;
    }
    manager_get_unit_by_pidref_cgroup(m, pid)
        .or_else(|| manager_get_unit_by_pidref_watching(m, pid))
}

/// How much more memory the unit can use before it hits a limit, its own or one of a slice above.
pub fn unit_get_memory_available(m: &Manager, u: UnitIdx) -> Result<u64> {
    let mut available = u64::MAX;
    let mut current = 0;
    for u in std::iter::once(u).chain(slices_above(m, u)) {
        if available == 0 {
            break;
        }
        let c = m[u].cgroup_context.as_ref().ok_or(Errno::ENODATA)?;
        // If this is not known, what is used further down is a lower bound.
        if let Ok(Some(bytes)) = read_memory_accounting(m, u, CGroupMemoryAccountingMetric::Current)
        {
            current = bytes;
        }
        let unit_limit = if m[u].has_name(SPECIAL_ROOT_SLICE) {
            physical_memory()
        } else if c.memory_max == u64::MAX && c.memory_high == u64::MAX {
            continue;
        } else {
            u64::MAX
        };
        let unit_limit = unit_limit.min(c.memory_max).min(c.memory_high);
        available = available.min(unit_limit.saturating_sub(current));
    }
    Ok(available)
}

/// `None` if there is nothing to read anymore, so that only what was read before can help.
fn read_memory_accounting(
    m: &Manager,
    u: UnitIdx,
    metric: CGroupMemoryAccountingMetric,
) -> Result<Option<u64>> {
    if !m[u]
        .cgroup_context
        .as_ref()
        .is_some_and(|c| c.memory_accounting)
    {
        return Err(Errno::ENODATA);
    }
    if unit_has_host_root_cgroup(m, u) {
        if metric == CGroupMemoryAccountingMetric::Current {
            return procfs_memory_get_used().map(Some);
        }
        return Err(Errno::ENODATA);
    }
    let crt = m[u].cgroup_runtime.as_ref().ok_or(Errno::ENODATA)?;
    let Some(path) = &crt.cgroup_path else {
        return Ok(None);
    };
    if !crt.cgroup_realized_mask.contains(CGroupMask::MEMORY) {
        return Err(Errno::ENODATA);
    }
    let attribute = match metric {
        CGroupMemoryAccountingMetric::Current => "memory.current",
        CGroupMemoryAccountingMetric::Peak => "memory.peak",
        CGroupMemoryAccountingMetric::SwapCurrent => "memory.swap.current",
        CGroupMemoryAccountingMetric::SwapPeak => "memory.swap.peak",
        CGroupMemoryAccountingMetric::ZswapCurrent => "memory.zswap.current",
    };
    match cg_get_attribute_as_uint64(path, attribute) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(Errno::ENODATA) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The peaks are remembered when the cgroup is gone.
pub fn unit_get_memory_accounting(
    m: &mut Manager,
    u: UnitIdx,
    metric: CGroupMemoryAccountingMetric,
) -> Result<u64> {
    let bytes = read_memory_accounting(m, u, metric)?;
    let last = m[u]
        .cgroup_runtime
        .as_mut()
        .and_then(|crt| crt.memory_accounting_last.get_mut(metric as usize));
    match (bytes, last) {
        (Some(bytes), Some(last)) => {
            *last = bytes;
            Ok(bytes)
        }
        (Some(bytes), None) => Ok(bytes),
        (None, Some(last)) if *last != u64::MAX => Ok(*last),
        (None, _) => Err(Errno::ENODATA),
    }
}

pub fn unit_get_tasks_current(m: &Manager, u: UnitIdx) -> Result<u64> {
    if !m[u]
        .cgroup_context
        .as_ref()
        .is_some_and(|c| c.tasks_accounting)
    {
        return Err(Errno::ENODATA);
    }
    let crt = m[u].cgroup_runtime.as_ref().ok_or(Errno::ENODATA)?;
    let path = crt.cgroup_path.as_deref().ok_or(Errno::ENODATA)?;
    if unit_has_host_root_cgroup(m, u) {
        return procfs_tasks_get_current();
    }
    if !crt.cgroup_realized_mask.contains(CGroupMask::PIDS) {
        return Err(Errno::ENODATA);
    }
    cg_get_attribute_as_uint64(path, "pids.current")
}

fn unit_get_cpu_usage_raw(m: &Manager, u: UnitIdx) -> Result<Nsec> {
    let path = cgroup_path(m, u).ok_or(Errno::ENODATA)?;
    if unit_has_host_root_cgroup(m, u) {
        return procfs_cpu_get_usage();
    }
    Ok(cg_get_keyed_attribute_uint64(path, "cpu.stat", "usage_usec")?.wrapping_mul(NSEC_PER_USEC))
}

/// Since the unit was started. Remembered when the cgroup is gone.
pub fn unit_get_cpu_usage(m: &mut Manager, u: UnitIdx) -> Result<Nsec> {
    let raw = unit_get_cpu_usage_raw(m, u);
    let crt = m[u].cgroup_runtime.as_mut().ok_or(Errno::ENODATA)?;
    match raw {
        Err(Errno::ENODATA) if crt.cpu_usage_last != NSEC_INFINITY => {}
        _ => crt.cpu_usage_last = raw?.saturating_sub(crt.cpu_usage_base),
    }
    Ok(crt.cpu_usage_last)
}

pub fn unit_get_ip_accounting(
    m: &Manager,
    u: UnitIdx,
    metric: CGroupIpAccountingMetric,
) -> Result<u64> {
    type M = CGroupIpAccountingMetric;
    if !m[u]
        .cgroup_context
        .as_ref()
        .is_some_and(|c| c.ip_accounting)
    {
        return Err(Errno::ENODATA);
    }
    let crt = m[u].cgroup_runtime.as_ref().ok_or(Errno::ENODATA)?;
    let fd = match metric {
        M::IngressBytes | M::IngressPackets => &crt.ip_accounting_ingress_map_fd,
        M::EgressBytes | M::EgressPackets => &crt.ip_accounting_egress_map_fd,
    };
    let fd = fd.as_ref().ok_or(Errno::ENODATA)?.as_fd();
    let value = match metric {
        M::IngressBytes | M::EgressBytes => bpf_firewall_read_accounting_bytes(fd)?,
        M::IngressPackets | M::EgressPackets => bpf_firewall_read_accounting_packets(fd)?,
    };
    // The maps are new after a reload, and what they contained before was serialized.
    Ok(value.wrapping_add(crt.ip_accounting_extra[metric as usize]))
}

fn unit_get_effective_limit_one(m: &Manager, u: UnitIdx, t: CGroupLimitType) -> u64 {
    if m[u].has_name(SPECIAL_ROOT_SLICE) {
        return match t {
            CGroupLimitType::MemoryMax | CGroupLimitType::MemoryHigh => physical_memory(),
            CGroupLimitType::TasksMax => system_tasks_max(),
        };
    }
    let c = m[u].cgroup();
    match t {
        CGroupLimitType::MemoryMax => c.memory_max,
        CGroupLimitType::MemoryHigh => c.memory_high,
        CGroupLimitType::TasksMax => cgroup_tasks_max_resolve(&c.tasks_max),
    }
}

/// The lowest limit of the unit and the slices above.
pub fn unit_get_effective_limit(m: &Manager, u: UnitIdx, t: CGroupLimitType) -> Result<u64> {
    if m[u].cgroup_context.is_none() {
        return Err(Errno::EINVAL);
    }
    let own = unit_get_effective_limit_one(m, u, t);
    Ok(slices_above(m, u)
        .map(|slice| unit_get_effective_limit_one(m, slice, t))
        .fold(own, u64::min))
}

/// The sum for all devices.
fn unit_get_io_accounting_raw(
    m: &Manager,
    u: UnitIdx,
) -> Result<[u64; CGroupIoAccountingMetric::COUNT]> {
    const FIELD_NAMES: [&str; CGroupIoAccountingMetric::COUNT] =
        ["rbytes=", "wbytes=", "rios=", "wios="];

    let crt = m[u].cgroup_runtime.as_ref().ok_or(Errno::ENODATA)?;
    let path = crt.cgroup_path.as_deref().ok_or(Errno::ENODATA)?;
    if unit_has_host_root_cgroup(m, u) || !crt.cgroup_realized_mask.contains(CGroupMask::IO) {
        return Err(Errno::ENODATA);
    }

    let mut acc = [0u64; CGroupIoAccountingMetric::COUNT];
    let contents = read_full_file_string(&cg_get_path(path, Some("io.stat")))?;
    for line in contents.lines() {
        // The first word is the number of the device.
        for word in line.split_ascii_whitespace().skip(1) {
            let field = FIELD_NAMES
                .iter()
                .enumerate()
                .find_map(|(i, name)| Some((i, word.strip_prefix(name)?)));
            if let Some((i, value)) = field {
                acc[i] = acc[i].wrapping_add(safe_atou64(value)?);
            }
        }
    }
    Ok(acc)
}

fn unit_update_io_accounting(m: &mut Manager, u: UnitIdx) -> Result {
    if !m[u]
        .cgroup_context
        .as_ref()
        .is_some_and(|c| c.io_accounting)
    {
        return Err(Errno::ENODATA);
    }
    let raw = unit_get_io_accounting_raw(m, u)?;
    if let Some(crt) = &mut m[u].cgroup_runtime {
        for (last, (raw, base)) in crt
            .io_accounting_last
            .iter_mut()
            .zip(raw.iter().zip(&crt.io_accounting_base))
        {
            *last = raw.saturating_sub(*base);
        }
    }
    Ok(())
}

/// Since the unit was started. Remembered when the cgroup is gone.
pub fn unit_get_io_accounting(
    m: &mut Manager,
    u: UnitIdx,
    metric: CGroupIoAccountingMetric,
) -> Result<u64> {
    if !m[u]
        .cgroup_context
        .as_ref()
        .is_some_and(|c| c.io_accounting)
    {
        return Err(Errno::ENODATA);
    }
    let r = unit_update_io_accounting(m, u);
    let last = m[u]
        .cgroup_runtime
        .as_ref()
        .ok_or(Errno::ENODATA)?
        .io_accounting_last[metric as usize];
    match r {
        Err(Errno::ENODATA) if last != u64::MAX => {}
        r => r?,
    }
    Ok(last)
}

fn unit_reset_cpu_accounting(m: &mut Manager, u: UnitIdx) -> Result {
    let raw = unit_get_cpu_usage_raw(m, u);
    if let Some(crt) = &mut m[u].cgroup_runtime {
        crt.cpu_usage_base = raw.unwrap_or(0);
        crt.cpu_usage_last = NSEC_INFINITY;
    }
    ignore_nodata(&raw)
}

fn unit_reset_io_accounting(m: &mut Manager, u: UnitIdx) -> Result {
    let raw = unit_get_io_accounting_raw(m, u);
    if let Some(crt) = &mut m[u].cgroup_runtime {
        crt.io_accounting_base = raw.unwrap_or_default();
        crt.io_accounting_last = [u64::MAX; CGroupIoAccountingMetric::COUNT];
    }
    ignore_nodata(&raw)
}

fn ignore_nodata<T>(r: &Result<T>) -> Result {
    match r {
        Ok(_) | Err(Errno::ENODATA) => Ok(()),
        Err(e) => Err(*e),
    }
}

fn cgroup_runtime_reset_ip_accounting(crt: &mut CGroupRuntime) -> Result {
    let mut r = Ok(());
    for fd in [
        &crt.ip_accounting_ingress_map_fd,
        &crt.ip_accounting_egress_map_fd,
    ]
    .into_iter()
    .flatten()
    {
        ret_gather(&mut r, bpf_firewall_reset_accounting(fd.as_fd()));
    }
    crt.ip_accounting_extra = [0; CGroupIpAccountingMetric::COUNT];
    r
}

/// From now on usage is counted from 0.
pub fn unit_reset_accounting(m: &mut Manager, u: UnitIdx) -> Result {
    let Some(crt) = &mut m[u].cgroup_runtime else {
        return Ok(());
    };
    crt.memory_accounting_last = [u64::MAX; CGROUP_MEMORY_METRICS_CACHED];
    let ip = cgroup_runtime_reset_ip_accounting(crt);

    let mut r = unit_reset_cpu_accounting(m, u);
    ret_gather(&mut r, unit_reset_io_accounting(m, u));
    ret_gather(&mut r, ip);
    r
}

/// Returns true if there was something to invalidate.
pub fn unit_invalidate_cgroup(m: &mut Manager, u: UnitIdx, mask: CGroupMask) -> bool {
    if m[u].cgroup_context.is_none() {
        return false;
    }
    let Some(crt) = &mut m[u].cgroup_runtime else {
        return false;
    };
    // Everything is invalidated from the start, so the whole mask has to mean "now, in any case".
    if mask != CGroupMask::all() && crt.cgroup_invalidated_mask.contains(mask) {
        return false;
    }
    crt.cgroup_invalidated_mask |= mask;
    unit_add_to_cgroup_realize_queue(m, u);
    true
}

pub fn unit_invalidate_cgroup_bpf_firewall(m: &mut Manager, u: UnitIdx) {
    if !unit_invalidate_cgroup(m, u, CGroupMask::BPF_FIREWALL) {
        return;
    }
    // The programs of the units below contain the access lists of the slice.
    if m[u].unit_type() == UnitType::Slice {
        for member in m.unit_dependencies(u, UnitDependencyAtom::SLICE_OF) {
            unit_invalidate_cgroup_bpf_firewall(m, member);
        }
    }
}

/// There were no watches during a reload, and the kernel does not update modification times.
pub fn unit_cgroup_catchup(m: &mut Manager, u: UnitIdx) {
    if m[u].cgroup_context.is_none() {
        return;
    }
    let _ = unit_check_cgroup_events(m, u);
    unit_add_to_cgroup_oom_queue(m, u);
}

pub fn unit_cgroup_delegate(m: &Manager, u: UnitIdx) -> bool {
    unit_vtable(m, u).can_delegate && m[u].cgroup_context.as_ref().is_some_and(|c| c.delegate)
}

/// For delegated units right before a new start. The controllers that the last payload turned on make
/// the cgroup an inner node, into which no process can be spawned.
pub fn unit_cgroup_disable_all_controllers(m: &mut Manager, u: UnitIdx) {
    let Some(path) = cgroup_path(m, u) else {
        return;
    };
    if !unit_cgroup_delegate(m, u) {
        return;
    }
    match cg_enable(m.cgroup_supported, CGroupMask::empty(), path) {
        Ok(mask) => unit_setup_cgroup_runtime(m, u).cgroup_enabled_mask = mask,
        Err(e) => {
            log_unit_debug_errno!(
                m,
                u,
                e,
                "Failed to disable controllers on cgroup {}, ignoring",
                root_path(path)
            );
        }
    }
}

pub fn manager_invalidate_startup_units(m: &mut Manager) {
    for u in m.startup_units.iter().copied().collect::<Vec<_>>() {
        unit_invalidate_cgroup(m, u, CGroupMask::CPU | CGroupMask::IO | CGroupMask::CPUSET);
    }
}

/// `None` if the kernel says something we do not understand.
fn unit_cgroup_freezer_kernel_state(m: &Manager, u: UnitIdx) -> Result<Option<FreezerState>> {
    let path = cgroup_path(m, u).ok_or(Errno::EOWNERDEAD)?;
    let [val] = cg_get_keyed_attribute(path, "cgroup.events", &["frozen"])?;
    Ok(match val.as_str() {
        "0" => Some(FreezerState::Running),
        "1" => Some(FreezerState::Frozen),
        _ => {
            log_unit_debug!(m, u, "Unexpected cgroup frozen state: {val}");
            None
        }
    })
}

/// Returns true if `unit_freezer_complete()` will be called later.
pub fn unit_cgroup_freezer_action(
    m: &mut Manager,
    u: UnitIdx,
    action: FreezerAction,
) -> Result<bool> {
    let (mut next, objective) = unit_next_freezer_state(m, u, action);

    if let Some(path) = cgroup_path(m, u) {
        let current = unit_cgroup_freezer_kernel_state(m, u)?;
        let action_in_progress = current != Some(objective);
        // A thaw is only superfluous if there is no freeze on its way.
        let is_done = !action_in_progress
            && (objective == FreezerState::Frozen
                || matches!(
                    m[u].freezer_state,
                    FreezerState::Running | FreezerState::Thawing
                ));
        if !is_done {
            if next == next.finish() {
                // Then the cgroup should have been in this state, but somebody else must have changed it.
                log_unit_warning!(
                    m,
                    u,
                    "Unit wants to transition to {next} freezer state but cgroup is unexpectedly {}, fixing up.",
                    current.map_or("(invalid)", FreezerState::as_str)
                );
                next = match next {
                    FreezerState::Frozen => FreezerState::Freezing,
                    FreezerState::FrozenByParent => FreezerState::FreezingByParent,
                    _ => FreezerState::Thawing,
                };
            }
            let value = one_zero(objective == FreezerState::Frozen);
            write_string_file(
                &cg_get_path(path, Some("cgroup.freeze")),
                value,
                WriteStringFileFlags::DISABLE_BUFFER,
            )?;
            if action_in_progress {
                unit_set_freezer_state(m, u, next);
                return Ok(true);
            }
        }
    }

    unit_set_freezer_state(m, u, next.finish());
    Ok(false)
}

pub fn unit_get_cpuset(m: &Manager, u: UnitIdx, name: &str) -> Result<CpuSet> {
    let crt = m[u].cgroup_runtime.as_ref().ok_or(Errno::ENODATA)?;
    let path = crt.cgroup_path.as_deref().ok_or(Errno::ENODATA)?;
    if !crt.cgroup_realized_mask.contains(CGroupMask::CPUSET) {
        return Err(Errno::ENODATA);
    }
    let v = cg_get_attribute(path, name).map_err(|e| {
        if e == Errno::ENOENT {
            Errno::ENODATA
        } else {
            e
        }
    })?;
    parse_cpu_set(&v)
}

const IP_ACCOUNTING_METRIC_FIELDS: [&str; CGroupIpAccountingMetric::COUNT] = [
    "ip-accounting-ingress-bytes",
    "ip-accounting-ingress-packets",
    "ip-accounting-egress-bytes",
    "ip-accounting-egress-packets",
];

const IO_ACCOUNTING_METRIC_FIELDS_BASE: [&str; CGroupIoAccountingMetric::COUNT] = [
    "io-accounting-read-bytes-base",
    "io-accounting-write-bytes-base",
    "io-accounting-read-operations-base",
    "io-accounting-write-operations-base",
];

const IO_ACCOUNTING_METRIC_FIELDS_LAST: [&str; CGroupIoAccountingMetric::COUNT] = [
    "io-accounting-read-bytes-last",
    "io-accounting-write-bytes-last",
    "io-accounting-read-operations-last",
    "io-accounting-write-operations-last",
];

const MEMORY_ACCOUNTING_METRIC_FIELDS_LAST: [&str; CGROUP_MEMORY_METRICS_CACHED] =
    ["memory-accounting-peak", "memory-accounting-swap-peak"];

fn serialize_cgroup_mask(f: &mut String, key: &str, mask: CGroupMask) {
    let _ = serialize_item(f, key, cg_mask_to_string(mask).as_deref());
}

pub fn cgroup_runtime_serialize(
    m: &mut Manager,
    u: UnitIdx,
    f: &mut String,
    fds: &mut FdSet,
) -> Result {
    let Some(crt) = &m[u].cgroup_runtime else {
        return Ok(());
    };

    let _ = serialize_item(f, "cgroup", crt.cgroup_path.as_deref());
    if crt.cgroup_id != 0 {
        let _ = serialize_item_format(f, "cgroup-id", crt.cgroup_id);
    }
    serialize_cgroup_mask(f, "cgroup-realized-mask", crt.cgroup_realized_mask);
    serialize_cgroup_mask(f, "cgroup-enabled-mask", crt.cgroup_enabled_mask);
    serialize_cgroup_mask(f, "cgroup-invalidated-mask", crt.cgroup_invalidated_mask);

    let _ = serialize_item_format(f, "cpu-usage-base", crt.cpu_usage_base);
    if crt.cpu_usage_last != NSEC_INFINITY {
        let _ = serialize_item_format(f, "cpu-usage-last", crt.cpu_usage_last);
    }
    if crt.managed_oom_kill_last > 0 {
        let _ = serialize_item_format(f, "managed-oom-kill-last", crt.managed_oom_kill_last);
    }
    if crt.oom_kill_last > 0 {
        let _ = serialize_item_format(f, "oom-kill-last", crt.oom_kill_last);
    }

    for (metric, key) in CGroupMemoryAccountingMetric::ALL
        .iter()
        .zip(MEMORY_ACCOUNTING_METRIC_FIELDS_LAST)
    {
        if let Ok(v) = unit_get_memory_accounting(m, u, *metric) {
            let _ = serialize_item_format(f, key, v);
        }
    }
    for (metric, key) in CGroupIpAccountingMetric::ALL
        .iter()
        .zip(IP_ACCOUNTING_METRIC_FIELDS)
    {
        if let Ok(v) = unit_get_ip_accounting(m, u, *metric) {
            let _ = serialize_item_format(f, key, v);
        }
    }
    let crt = unit_setup_cgroup_runtime(m, u);
    for i in 0..CGroupIoAccountingMetric::COUNT {
        let _ = serialize_item_format(
            f,
            IO_ACCOUNTING_METRIC_FIELDS_BASE[i],
            crt.io_accounting_base[i],
        );
        if crt.io_accounting_last[i] != u64::MAX {
            let _ = serialize_item_format(
                f,
                IO_ACCOUNTING_METRIC_FIELDS_LAST[i],
                crt.io_accounting_last[i],
            );
        }
    }

    let _ = bpf_socket_bind_serialize(m, u, f, fds);

    let crt = unit_setup_cgroup_runtime(m, u);
    for (key, program) in [
        (
            "ip-bpf-ingress-installed",
            &mut crt.ip_bpf_ingress_installed,
        ),
        ("ip-bpf-egress-installed", &mut crt.ip_bpf_egress_installed),
        (
            "bpf-device-control-installed",
            &mut crt.bpf_device_control_installed,
        ),
    ] {
        let _ = bpf_program_serialize_attachment(f, fds, key, program.as_mut());
    }
    for (key, programs) in [
        (
            "ip-bpf-custom-ingress-installed",
            &mut crt.ip_bpf_custom_ingress_installed,
        ),
        (
            "ip-bpf-custom-egress-installed",
            &mut crt.ip_bpf_custom_egress_installed,
        ),
    ] {
        let _ = bpf_program_serialize_attachment_set(f, fds, key, programs);
    }

    let _ = bpf_restrict_ifaces_serialize(m, u, f, fds);
    let _ = bpf_bind_network_interface_serialize(m, u, f, fds);
    Ok(())
}

/// Returns false if the key is not about the cgroup.
pub fn cgroup_runtime_deserialize_one(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    fds: &mut FdSet,
) -> Result<bool> {
    if m[u].cgroup_context.is_none() {
        return Ok(false);
    }

    let mut parsed = Ok(());
    // Leaves the field alone if there is something wrong with the value.
    macro_rules! immediate {
        ($field:ident, $parse:expr) => {{
            let crt = unit_setup_cgroup_runtime(m, u);
            parsed = $parse(value).map(|v| crt.$field = v);
        }};
    }
    let position = |fields: &[&str]| fields.iter().position(|field| *field == key);

    match key {
        "cpu-usage-base" => immediate!(cpu_usage_base, safe_atou64),
        "cpu-usage-last" => immediate!(cpu_usage_last, safe_atou64),
        "managed-oom-kill-last" => immediate!(managed_oom_kill_last, safe_atou64),
        "oom-kill-last" => immediate!(oom_kill_last, safe_atou64),
        "cgroup" => {
            if let Err(e) = unit_set_cgroup_path(m, u, value) {
                log_unit_debug_errno!(m, u, e, "Failed to set cgroup path {value}, ignoring");
            }
        }
        "cgroup-id" => immediate!(cgroup_id, safe_atou64),
        "cgroup-realized" => immediate!(deserialized_cgroup_realized, parse_tristate),
        "cgroup-realized-mask" => immediate!(cgroup_realized_mask, cg_mask_from_string),
        "cgroup-enabled-mask" => immediate!(cgroup_enabled_mask, cg_mask_from_string),
        "cgroup-invalidated-mask" => immediate!(cgroup_invalidated_mask, cg_mask_from_string),

        "bpf-device-control-installed" | "ip-bpf-ingress-installed" | "ip-bpf-egress-installed" => {
            let crt = unit_setup_cgroup_runtime(m, u);
            let program = match key {
                "bpf-device-control-installed" => &mut crt.bpf_device_control_installed,
                "ip-bpf-ingress-installed" => &mut crt.ip_bpf_ingress_installed,
                _ => &mut crt.ip_bpf_egress_installed,
            };
            if let Ok(p) = bpf_program_deserialize_attachment(value, fds) {
                *program = Some(p);
            }
        }
        "ip-bpf-custom-ingress-installed" | "ip-bpf-custom-egress-installed" => {
            let crt = unit_setup_cgroup_runtime(m, u);
            let programs = match key {
                "ip-bpf-custom-ingress-installed" => &mut crt.ip_bpf_custom_ingress_installed,
                _ => &mut crt.ip_bpf_custom_egress_installed,
            };
            programs.extend(bpf_program_deserialize_attachment(value, fds));
        }

        // The old links stay until the new ones are there, so that there is no moment without
        // restrictions.
        // Upstream writes the names without -fd, but only reads the ones with it.
        "ipv4-socket-bind-bpf-link-fd"
        | "ipv6-socket-bind-bpf-link-fd"
        | "ipv4-socket-bind-bpf-link"
        | "ipv6-socket-bind-bpf-link" => {
            if let Ok(fd) = deserialize_fd(fds, value) {
                bpf_socket_bind_add_initial_link_fd(m, u, fd);
            }
        }
        "restrict-ifaces-bpf-fd" => {
            if let Ok(fd) = deserialize_fd(fds, value) {
                bpf_restrict_ifaces_add_initial_link_fd(m, u, fd);
            }
        }
        "bind-iface-bpf-fd" => {
            if let Ok(fd) = deserialize_fd(fds, value) {
                unit_setup_cgroup_runtime(m, u).initial_bind_network_interface_link_fd = Some(fd);
            }
        }

        _ => {
            type Values = fn(&mut CGroupRuntime) -> &mut [u64];
            let (kind, values, i): (_, Values, _) =
                if let Some(i) = position(&MEMORY_ACCOUNTING_METRIC_FIELDS_LAST) {
                    (
                        "memory accounting last",
                        |c| &mut c.memory_accounting_last,
                        i,
                    )
                } else if let Some(i) = position(&IP_ACCOUNTING_METRIC_FIELDS) {
                    ("IP accounting", |c| &mut c.ip_accounting_extra, i)
                } else if let Some(i) = position(&IO_ACCOUNTING_METRIC_FIELDS_BASE) {
                    ("IO accounting base", |c| &mut c.io_accounting_base, i)
                } else if let Some(i) = position(&IO_ACCOUNTING_METRIC_FIELDS_LAST) {
                    ("IO accounting last", |c| &mut c.io_accounting_last, i)
                } else {
                    return Ok(false);
                };
            if let Ok(v) = safe_atou64(value) {
                values(unit_setup_cgroup_runtime(m, u))[i] = v;
            } else {
                log_unit_debug!(m, u, "Failed to parse {kind} value {value}, ignoring.");
            }
        }
    }

    if let Err(e) = parsed {
        log_unit_debug_errno_field!(m, u, e, "Failed to parse \"{key}={value}\", ignoring");
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::test_manager;
    use crate::unit::{UnitDependencyMask, unit_add_dependency, unit_new_for_name};
    use sd_basic::unit_def::{SliceState, UnitDependency};

    #[test]
    fn cpu_adjust_period() {
        const MS: Usec = USEC_PER_MSEC;
        const S: Usec = USEC_PER_SEC;
        for (period, quota, expected) in [
            (MS, 400 * MS, 2500),
            (10 * MS, 100 * MS, 10 * MS),
            (MS, 10_000 * MS, MS),
            (100 * MS, 300 * MS, 100 * MS),
            (5 * S, 400 * MS, S),
            (2 * S, 2500 * MS, S),
            (10, 50_000_000 * MS, MS),
            (10 * MS, 500_000 * MS, 10 * MS),
            (10 * MS, 10 * MS, 100 * MS),
            (10 * MS, 10, S),
            (0, 2 * S, MS),
            (0, 400 * MS, 2500),
        ] {
            assert_eq!(
                cgroup_cpu_adjust_period(period, quota, MS, S),
                expected,
                "{period} {quota}"
            );
        }
    }

    #[test]
    fn device_permissions() {
        for bits in 0..8 {
            let p = CGroupDevicePermissions::from_bits_retain(bits);
            assert_eq!(
                cgroup_device_permissions_from_string(cgroup_device_permissions_to_string(p)),
                Some(p)
            );
        }
        for (a, b) in [
            ("", ""),
            ("rw", "rw"),
            ("wr", "rw"),
            ("wwrr", "rw"),
            ("mmmmmmmmmmmmmm", "m"),
            ("mmmmrrrrmmmwwmwmwmwmwmrmrmr", "rwm"),
        ] {
            assert_eq!(
                cgroup_device_permissions_from_string(a).map(cgroup_device_permissions_to_string),
                Some(b)
            );
        }
        assert_eq!(cgroup_device_permissions_from_string("rwq"), None);
        assert_eq!(cgroup_device_permissions_from_string("RW"), None);
    }

    #[test]
    fn socket_bind_items_look_like_the_setting() {
        let item = |address_family, ip_protocol, nr_ports, port_min| {
            cgroup_socket_bind_item_to_string(&CGroupSocketBindItem {
                address_family,
                ip_protocol,
                nr_ports,
                port_min,
            })
        };
        assert_eq!(item(libc::AF_UNSPEC, 0, 0, 0), "any");
        assert_eq!(item(libc::AF_INET, 0, 1, 80), "ipv4:80");
        assert_eq!(
            item(libc::AF_INET6, libc::IPPROTO_TCP, 11, 80),
            "ipv6:tcp:80-90"
        );
        assert_eq!(item(libc::AF_UNSPEC, libc::IPPROTO_UDP, 0, 0), "udp:any");
    }

    #[test]
    fn the_kernel_says_when_a_partition_is_invalid() {
        assert_eq!(
            cgroup_cpuset_partition_invalid("root invalid (Cpu list in cpuset.cpus not exclusive)"),
            Ok(true)
        );
        assert_eq!(cgroup_cpuset_partition_invalid("isolated"), Ok(false));
        assert_eq!(cgroup_cpuset_partition_invalid("root something"), Ok(false));
        assert_eq!(cgroup_cpuset_partition_invalid(""), Ok(false));
    }

    #[test]
    fn devices_are_updated_in_place_and_added_in_front() {
        let mut c = CGroupContext::default();
        cgroup_context_add_device_allow(&mut c, "/dev/a", CGroupDevicePermissions::READ);
        cgroup_context_add_or_update_device_allow(
            &mut c,
            "/dev/b",
            CGroupDevicePermissions::empty(),
        );
        cgroup_context_add_or_update_device_allow(
            &mut c,
            "/dev//a",
            CGroupDevicePermissions::WRITE,
        );
        let list: Vec<_> = c
            .device_allow
            .iter()
            .map(|a| {
                (
                    a.path.as_str(),
                    cgroup_device_permissions_to_string(a.permissions),
                )
            })
            .collect();
        assert_eq!(list, [("/dev/b", "rwm"), ("/dev/a", "w")]);
    }

    #[test]
    fn the_startup_weight_applies_while_starting_and_stopping() {
        let mut c = CGroupContext::default();
        assert_eq!(
            cgroup_context_cpu_weight(&c, ManagerState::Starting),
            CGROUP_WEIGHT_DEFAULT
        );
        c.startup_cpu_weight = 20;
        assert_eq!(
            cgroup_context_cpu_weight(&c, ManagerState::Running),
            CGROUP_WEIGHT_DEFAULT
        );
        assert_eq!(cgroup_context_cpu_weight(&c, ManagerState::Stopping), 20);
        c.cpu_weight = 30;
        assert_eq!(cgroup_context_cpu_weight(&c, ManagerState::Degraded), 30);
    }

    const SUPPORTED: CGroupMask = CGroupMask::V2;

    /// A loaded unit in the slice, by default without any accounting.
    fn add_unit(m: &mut Manager, name: &str, slice: Option<UnitIdx>) -> UnitIdx {
        let u = unit_new_for_name(m, name).unwrap();
        m[u].load_state = UnitLoadState::Loaded;
        *m[u].cgroup_mut() = CGroupContext::default();
        if let Some(slice) = slice {
            unit_add_dependency(
                m,
                u,
                UnitDependency::InSlice,
                slice,
                true,
                UnitDependencyMask::SLICE_PROPERTY,
            )
            .unwrap();
        }
        u
    }

    /// `test-cgroup-mask.c`, with the settings of its unit files.
    #[test]
    fn cgroup_mask() {
        const CPU: CGroupMask = CGroupMask::CPU;
        const IO: CGroupMask = CGroupMask::IO;
        const MEMORY: CGroupMask = CGroupMask::MEMORY;
        const NONE: CGroupMask = CGroupMask::empty();
        let all = CPU | IO | MEMORY;

        let mut manager = test_manager();
        let m = &mut *manager;
        m.cgroup_supported = SUPPORTED;
        let root = add_unit(m, SPECIAL_ROOT_SLICE, None);
        let parent = add_unit(m, "parent.slice", Some(root));
        let son = add_unit(m, "son.service", Some(parent));
        let daughter = add_unit(m, "daughter.service", Some(parent));
        let parent_deep = add_unit(m, "parent-deep.slice", Some(parent));
        let grandchild = add_unit(m, "grandchild.service", Some(parent_deep));
        let nomem_parent = add_unit(m, "nomem.slice", Some(root));
        let nomem_leaf = add_unit(m, "nomemleaf.service", Some(nomem_parent));
        m[parent].cgroup_mut().io_weight = 200;
        m[son].cgroup_mut().cpu_weight = 100;
        m[parent_deep].cgroup_mut().memory_accounting = true;
        m[nomem_parent].cgroup_mut().disable_controllers = MEMORY;
        m[nomem_leaf].cgroup_mut().io_weight = 200;
        m[nomem_leaf].cgroup_mut().memory_accounting = true;

        // Own, members, siblings, target and enable mask
        for (u, own, members, siblings, target, enable) in [
            (son, CPU, NONE, CPU | MEMORY, CPU | MEMORY, NONE),
            (daughter, NONE, NONE, CPU | MEMORY, CPU | MEMORY, NONE),
            (grandchild, NONE, NONE, NONE, NONE, NONE),
            (parent_deep, MEMORY, NONE, CPU | MEMORY, CPU | MEMORY, NONE),
            (parent, IO, CPU | MEMORY, all, all, CPU | MEMORY),
            (nomem_parent, NONE, IO | MEMORY, all, CPU | IO, IO),
            (nomem_leaf, IO | MEMORY, NONE, IO | MEMORY, IO, NONE),
            (root, NONE, all, all, all, all),
        ] {
            let id = m[u].id.clone();
            assert_eq!(unit_get_own_mask(m, u), own, "own mask of {id}");
            assert_eq!(unit_get_members_mask(m, u), members, "members mask of {id}");
            assert_eq!(
                unit_get_siblings_mask(m, u),
                siblings,
                "siblings mask of {id}"
            );
            assert_eq!(unit_get_target_mask(m, u), target, "target mask of {id}");
            assert_eq!(unit_get_enable_mask(m, u), enable, "enable mask of {id}");
        }

        // What is not loaded properly does not ask for anything.
        m[son].load_state = UnitLoadState::BadSetting;
        assert_eq!(unit_get_own_mask(m, son), NONE);
    }

    #[test]
    fn members_masks_are_cached_until_they_are_invalidated() {
        let mut manager = test_manager();
        let m = &mut *manager;
        m.cgroup_supported = SUPPORTED;
        let root = add_unit(m, SPECIAL_ROOT_SLICE, None);
        let slice = add_unit(m, "a.slice", Some(root));
        let service = add_unit(m, "a.service", Some(slice));
        for u in [root, slice, service] {
            unit_setup_cgroup_runtime(m, u);
        }
        assert_eq!(unit_get_members_mask(m, root), CGroupMask::empty());
        assert_eq!(unit_get_members_mask(m, slice), CGroupMask::empty());
        m[service].cgroup_mut().cpu_weight = 100;
        assert_eq!(unit_get_members_mask(m, slice), CGroupMask::empty());
        unit_invalidate_cgroup_members_masks(m, service);
        assert_eq!(unit_get_members_mask(m, slice), CGroupMask::CPU);
        assert_eq!(unit_get_members_mask(m, root), CGroupMask::CPU);
    }

    #[test]
    fn the_family_is_queued_with_slices_after_their_members() {
        let mut manager = test_manager();
        let m = &mut *manager;
        m.cgroup_supported = SUPPORTED;
        let root = add_unit(m, SPECIAL_ROOT_SLICE, None);
        let a = add_unit(m, "a.slice", Some(root));
        let a_b = add_unit(m, "a-b.slice", Some(a));
        let a_c = add_unit(m, "a-c.slice", Some(a));
        let never_realized = add_unit(m, "a-d.slice", Some(a));
        let inactive = add_unit(m, "a-e.slice", Some(a));
        for u in [root, a, a_b, a_c, never_realized] {
            m[u].slice_mut().state = SliceState::Active;
        }
        for u in [root, a, a_b, a_c, inactive] {
            let path = unit_default_cgroup_path(m, u).unwrap();
            assert_eq!(unit_set_cgroup_path(m, u, &path), Ok(true));
            assert_eq!(unit_set_cgroup_path(m, u, &path), Ok(false));
        }
        // Nothing is left to do for this one.
        unit_setup_cgroup_runtime(m, a_c).cgroup_invalidated_mask = CGroupMask::empty();

        unit_add_family_to_cgroup_realize_queue(m, a);
        assert_eq!(
            m.cgroup_realize_queue.iter().collect::<Vec<_>>(),
            [a_b, a, root]
        );

        assert_eq!(
            manager_get_unit_by_cgroup(m, "/a.slice/a-b.slice/x.service/sub"),
            Some(a_b)
        );
        assert_eq!(manager_get_unit_by_cgroup(m, "/a.slice/a-d.slice"), Some(a));
        assert_eq!(manager_get_unit_by_cgroup(m, "/b.slice"), None);
        assert_eq!(
            unit_set_cgroup_path(m, inactive, "/a.slice/a-b.slice"),
            Err(Errno::EEXIST)
        );
    }

    #[test]
    fn invalidating_everything_always_queues_the_unit() {
        let mut manager = test_manager();
        let m = &mut *manager;
        let u = add_unit(m, "a.service", None);
        assert!(
            !unit_invalidate_cgroup(m, u, CGroupMask::CPU),
            "there is no runtime data yet"
        );
        unit_setup_cgroup_runtime(m, u);
        assert!(
            !unit_invalidate_cgroup(m, u, CGroupMask::CPU),
            "it is invalid from the start"
        );
        assert!(m.cgroup_realize_queue.is_empty());
        assert!(unit_invalidate_cgroup(m, u, CGroupMask::all()));
        assert!(m.cgroup_realize_queue.contains(u));
    }

    #[test]
    fn runtime_data_survives_serialization() {
        let mut manager = test_manager();
        let m = &mut *manager;
        let u = add_unit(m, "a.service", None);
        m[u].cgroup_mut().memory_accounting = true;
        let crt = unit_setup_cgroup_runtime(m, u);
        crt.cgroup_id = 4711;
        crt.cgroup_realized_mask = CGroupMask::CPU | CGroupMask::MEMORY;
        crt.cgroup_invalidated_mask = CGroupMask::BPF_FIREWALL;
        crt.cpu_usage_base = 5;
        crt.cpu_usage_last = 6;
        crt.managed_oom_kill_last = 1;
        crt.oom_kill_last = 2;
        crt.memory_accounting_last = [7, u64::MAX];
        crt.io_accounting_base = [1, 2, 3, 4];
        crt.io_accounting_last = [5, u64::MAX, 7, 8];

        let (mut f, mut fds) = (String::new(), FdSet::new());
        cgroup_runtime_serialize(m, u, &mut f, &mut fds).unwrap();
        assert_eq!(
            f,
            "cgroup-id=4711\n\
             cgroup-realized-mask=cpu memory\n\
             cgroup-invalidated-mask=bpf-firewall\n\
             cpu-usage-base=5\n\
             cpu-usage-last=6\n\
             managed-oom-kill-last=1\n\
             oom-kill-last=2\n\
             memory-accounting-peak=7\n\
             io-accounting-read-bytes-base=1\n\
             io-accounting-read-bytes-last=5\n\
             io-accounting-write-bytes-base=2\n\
             io-accounting-read-operations-base=3\n\
             io-accounting-read-operations-last=7\n\
             io-accounting-write-operations-base=4\n\
             io-accounting-write-operations-last=8\n"
        );

        let other = add_unit(m, "b.service", None);
        m[other].cgroup_mut().memory_accounting = true;
        for line in f.lines() {
            let (key, value) = line.split_once('=').unwrap();
            assert_eq!(
                cgroup_runtime_deserialize_one(m, other, key, value, &mut fds),
                Ok(true),
                "{line}"
            );
        }
        let mut again = String::new();
        cgroup_runtime_serialize(m, other, &mut again, &mut fds).unwrap();
        assert_eq!(f, again);

        assert_eq!(
            cgroup_runtime_deserialize_one(m, other, "state", "running", &mut fds),
            Ok(false)
        );
        assert_eq!(
            cgroup_runtime_deserialize_one(m, other, "cgroup-id", "x", &mut fds),
            Ok(true)
        );
        assert_eq!(
            cgroup_runtime_deserialize_one(m, other, "ip-accounting-egress-bytes", "9", &mut fds),
            Ok(true)
        );
        let crt = unit_setup_cgroup_runtime(m, other);
        assert_eq!(
            (crt.cgroup_id, crt.ip_accounting_extra),
            (4711, [0, 0, 9, 0])
        );
        assert_eq!(unit_get_cpu_usage(m, other), Ok(6));
        assert_eq!(
            unit_get_memory_accounting(m, other, CGroupMemoryAccountingMetric::Peak),
            Ok(7)
        );
        assert_eq!(
            unit_get_memory_accounting(m, other, CGroupMemoryAccountingMetric::SwapPeak),
            Err(Errno::ENODATA)
        );
    }
}
