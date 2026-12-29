//! `src/analyze/analyze-security.c`: how exposed services are, going by their sandboxing settings.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use nix::fcntl::OFlag;

use sd_basic::ansi_color::{
    ansi_highlight, ansi_highlight_green, ansi_highlight_red, ansi_highlight_yellow, ansi_normal,
};
use sd_basic::capability_util::CAP_MASK_ALL;
use sd_basic::constants::conf_paths;
use sd_basic::copy::{CopyFlags, copy_file};
use sd_basic::env_util::getenv_bool;
use sd_basic::errno::errno_of;
use sd_basic::fileio::search_and_fopen;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::in_addr_util::in_addr_is_localhost;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, log_get_max_level};
use sd_basic::mkdir::mkdir_parents;
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{empty_or_root, is_path, path_extract_filename};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::seccomp_util::{seccomp_arch_to_string, syscall_filter_set_find};
use sd_basic::syscall_filter_sets::SyscallFilterSet;
use sd_basic::syscall_list::{
    SCMP_ARCH_NATIVE, seccomp_syscall_resolve_name, seccomp_syscall_resolve_num_arch,
};
use sd_basic::unit_def::{UnitType, unit_dbus_path_from_name};
use sd_basic::unit_name::{
    UnitNameFlags, UnitNameMangle, unit_name_is_valid, unit_name_mangle, unit_name_replace_instance,
};
use sd_basic::user_util::NOBODY_USER_NAME;
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno, log_warning_errno};
use sd_bus::{Bus, Message};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_map_all_properties};
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_unit_util::bus_parse_unit_info;
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_machine_shared::portable_util::find_portable_profile;
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::log_error_synthetic;
use sd_shared::pager::pager_open;
use sd_shared::pretty_print::{file_url_from_path, terminal_urlify_path};
use sd_varlink::json::{ParseFlags, Value, parse_file, unsigned};
use systemd_core::cgroup::{CGroupContext, cgroup_device_permissions_to_string};
use systemd_core::execute::ExecContext;
use systemd_core::manager::{Manager, ManagerTestRunFlags, manager_load_startable_unit_or_warn};
use systemd_core::namespace::{PrivateTmp, PrivateUsers, ProtectControlGroups, ProtectHostname};
use systemd_core::unit::UnitIdx;
use systemd_core::unit_serialize::unit_dump;

use crate::analyze::{Args, SYSTEMD1, acquire_bus};
use crate::analyze_verify_util::{
    verify_prepare_filename, verify_set_unit_path, with_test_manager,
};

bitflags::bitflags! {
    #[derive(Clone, Copy)]
    struct AnalyzeSecurityFlags: u32 {
        const SHORT = 1 << 0;
        const ONLY_LOADED = 1 << 1;
        const ONLY_LONG_RUNNING = 1 << 2;
    }
}

/// The numbers of linux/capability.h
macro_rules! capabilities {
    ($($name:ident = $number:expr;)*) => { $(const $name: u32 = $number;)* };
}

capabilities! {
    CAP_CHOWN = 0;
    CAP_DAC_OVERRIDE = 1;
    CAP_DAC_READ_SEARCH = 2;
    CAP_FOWNER = 3;
    CAP_FSETID = 4;
    CAP_KILL = 5;
    CAP_SETGID = 6;
    CAP_SETUID = 7;
    CAP_SETPCAP = 8;
    CAP_LINUX_IMMUTABLE = 9;
    CAP_NET_BIND_SERVICE = 10;
    CAP_NET_BROADCAST = 11;
    CAP_NET_ADMIN = 12;
    CAP_NET_RAW = 13;
    CAP_IPC_LOCK = 14;
    CAP_IPC_OWNER = 15;
    CAP_SYS_MODULE = 16;
    CAP_SYS_RAWIO = 17;
    CAP_SYS_CHROOT = 18;
    CAP_SYS_PTRACE = 19;
    CAP_SYS_PACCT = 20;
    CAP_SYS_ADMIN = 21;
    CAP_SYS_BOOT = 22;
    CAP_SYS_NICE = 23;
    CAP_SYS_RESOURCE = 24;
    CAP_SYS_TIME = 25;
    CAP_SYS_TTY_CONFIG = 26;
    CAP_MKNOD = 27;
    CAP_LEASE = 28;
    CAP_AUDIT_WRITE = 29;
    CAP_AUDIT_CONTROL = 30;
    CAP_SETFCAP = 31;
    CAP_MAC_OVERRIDE = 32;
    CAP_MAC_ADMIN = 33;
    CAP_SYSLOG = 34;
    CAP_WAKE_ALARM = 35;
    CAP_BLOCK_SUSPEND = 36;
    CAP_AUDIT_READ = 37;
    CAP_BPF = 39;
}

fn mask(capabilities: &[u32]) -> u64 {
    capabilities.iter().fold(0, |m, c| m | 1 << c)
}

/// The settings that matter, from the bus or from a unit loaded here.
struct SecurityInfo {
    id: Option<String>,
    unit_type: Option<String>,
    load_state: Option<String>,
    fragment_path: Option<String>,
    default_dependencies: bool,

    ambient_capabilities: u64,
    capability_bounding_set: u64,

    user: Option<String>,
    supplementary_groups: Vec<String>,
    dynamic_user: bool,

    ip_address_deny_all: bool,
    ip_address_allow_localhost: bool,
    ip_address_allow_other: bool,

    ip_filters_custom_ingress: bool,
    ip_filters_custom_egress: bool,

    keyring_mode: Option<String>,
    protect_proc: Option<String>,
    proc_subset: Option<String>,
    lock_personality: bool,
    memory_deny_write_execute: bool,
    no_new_privileges: bool,
    notify_access: Option<String>,
    protect_hostname: bool,

    private_devices: bool,
    private_mounts: bool,
    private_network: bool,
    private_tmp: bool,
    private_users: bool,

    protect_control_groups: bool,
    protect_kernel_modules: bool,
    protect_kernel_tunables: bool,
    protect_kernel_logs: bool,
    protect_clock: bool,

    protect_home: Option<String>,
    protect_system: Option<String>,

    remove_ipc: bool,

    /// Whether these can be used.
    restrict_address_family_inet: bool,
    restrict_address_family_unix: bool,
    restrict_address_family_netlink: bool,
    restrict_address_family_packet: bool,
    restrict_address_family_other: bool,

    restrict_namespaces: u64,
    restrict_realtime: bool,
    restrict_suid_sgid: bool,

    root_directory: Option<String>,
    root_image: Option<String>,

    delegate: bool,
    device_policy: Option<String>,
    device_allow: Vec<String>,

    system_call_architectures: BTreeSet<String>,

    system_call_filter_allow_list: bool,
    system_call_filter: BTreeSet<String>,

    umask: u32,

    runtime_scope: RuntimeScope,
}

impl SecurityInfo {
    fn new(runtime_scope: RuntimeScope) -> Self {
        Self {
            id: None,
            unit_type: None,
            load_state: None,
            fragment_path: None,
            default_dependencies: true,
            ambient_capabilities: 0,
            capability_bounding_set: CAP_MASK_ALL,
            user: None,
            supplementary_groups: Vec::new(),
            dynamic_user: false,
            ip_address_deny_all: false,
            ip_address_allow_localhost: false,
            ip_address_allow_other: false,
            ip_filters_custom_ingress: false,
            ip_filters_custom_egress: false,
            keyring_mode: None,
            protect_proc: None,
            proc_subset: None,
            lock_personality: false,
            memory_deny_write_execute: false,
            no_new_privileges: false,
            notify_access: None,
            protect_hostname: false,
            private_devices: false,
            private_mounts: false,
            private_network: false,
            private_tmp: false,
            private_users: false,
            protect_control_groups: false,
            protect_kernel_modules: false,
            protect_kernel_tunables: false,
            protect_kernel_logs: false,
            protect_clock: false,
            protect_home: None,
            protect_system: None,
            remove_ipc: false,
            restrict_address_family_inet: false,
            restrict_address_family_unix: false,
            restrict_address_family_netlink: false,
            restrict_address_family_packet: false,
            restrict_address_family_other: false,
            restrict_namespaces: u64::MAX,
            restrict_realtime: false,
            restrict_suid_sgid: false,
            root_directory: None,
            root_image: None,
            delegate: false,
            device_policy: None,
            device_allow: Vec::new(),
            system_call_architectures: BTreeSet::new(),
            system_call_filter_allow_list: false,
            system_call_filter: BTreeSet::new(),
            umask: 0o002,
            runtime_scope,
        }
    }

    /// For the common --user case the manager runs as a regular user and cannot switch UID, so
    /// user-scope services never end up privileged. We deliberately do not handle root-owned user
    /// managers (user@0.service) here: in that narrow case the service really is privileged and
    /// will be mis-classified.
    fn runs_privileged(&self) -> bool {
        if self.runtime_scope == RuntimeScope::User {
            return false;
        }
        match self.user.as_deref() {
            Some("0" | "root") => true,
            _ if self.dynamic_user => false,
            user => user.is_none_or(str::is_empty),
        }
    }

    fn set_address_families(&mut self, allow_list: bool, names: impl IntoIterator<Item = i32>) {
        for allowed in [
            &mut self.restrict_address_family_inet,
            &mut self.restrict_address_family_unix,
            &mut self.restrict_address_family_netlink,
            &mut self.restrict_address_family_packet,
            &mut self.restrict_address_family_other,
        ] {
            *allowed = allow_list;
        }
        for family in names {
            *match family {
                libc::AF_INET | libc::AF_INET6 => &mut self.restrict_address_family_inet,
                libc::AF_UNIX => &mut self.restrict_address_family_unix,
                libc::AF_NETLINK => &mut self.restrict_address_family_netlink,
                libc::AF_PACKET => &mut self.restrict_address_family_packet,
                _ => &mut self.restrict_address_family_other,
            } = !allow_list;
        }
    }
}

/// How bad it is, on the scale of the assessor or `NOT_APPLICABLE`, and a description that replaces
/// those of the assessor.
type Assessment = (u64, Option<String>);

const NOT_APPLICABLE: u64 = u64::MAX;

#[derive(Clone, Copy)]
enum Assess {
    /// A setting that is good if it is on, or if inverted, if it is off.
    Bool(fn(&SecurityInfo) -> bool, bool),
    /// Bad if any of the capabilities is in the bounding set.
    Capabilities(&'static [u32]),
    /// Bad if this kind of namespace may be created.
    Namespaces(i32),
    /// Bad if the group is not filtered.
    SystemCallFilter(&'static str),
    Function(fn(&SecurityInfo) -> Assessment),
}

struct Assessor {
    id: &'static str,
    json_field: &'static str,
    description_good: Option<&'static str>,
    description_bad: Option<&'static str>,
    description_na: Option<&'static str>,
    url: &'static str,
    weight: u64,
    range: u64,
    assess: Assess,
    default_dependencies_only: bool,
}

impl Assessor {
    const EMPTY: Self = Self {
        id: "",
        json_field: "",
        description_good: None,
        description_bad: None,
        description_na: None,
        url: "",
        weight: 0,
        range: 1,
        assess: Assess::Namespaces(0),
        default_dependencies_only: false,
    };

    fn assess(&self, info: &SecurityInfo) -> Assessment {
        match self.assess {
            Assess::Bool(get, invert) => ((get(info) == invert).into(), None),
            Assess::Capabilities(l) => ((info.capability_bounding_set & mask(l) != 0).into(), None),
            Assess::Namespaces(flag) => (
                // The flags are bits, which makes them positive.
                (info.restrict_namespaces & u64::from(flag.cast_unsigned()) != 0).into(),
                None,
            ),
            Assess::SystemCallFilter(name) => assess_system_call_filter(info, name),
            Assess::Function(f) => f(info),
        }
    }

    /// What a policy says about this assessor.
    fn find_in_policy<'a>(&self, policy: Option<&'a Value>, name: &str) -> Option<&'a Value> {
        let item = policy?.get(self.json_field)?;
        if !item.is_object() {
            log_debug!(
                "Item for '{}' in policy JSON object is not an object, ignoring.",
                self.id
            );
            return None;
        }
        item.get(name)
    }

    fn number(&self, policy: Option<&Value>, name: &str, default: u64) -> u64 {
        let Some(val) = self.find_in_policy(policy, name) else {
            return default;
        };
        unsigned(val).unwrap_or_else(|| {
            log_debug!(
                "JSON field '{name}' of policy for {} is not an unsigned integer, ignoring.",
                self.id
            );
            default
        })
    }

    fn description<'a>(
        &self,
        policy: Option<&'a Value>,
        name: &str,
        default: Option<&'a str>,
    ) -> Option<&'a str> {
        let Some(val) = self.find_in_policy(policy, name) else {
            return default;
        };
        val.as_str().or_else(|| {
            log_debug!(
                "JSON field '{name}' of policy for {} is not a string, ignoring.",
                self.id
            );
            default
        })
    }
}

fn with_description(badness: u64, description: &str) -> Assessment {
    (badness, Some(description.to_owned()))
}

fn assess_user(info: &SecurityInfo) -> Assessment {
    let user = info.user.as_deref();
    let is_root = matches!(user, Some("0" | "root"));
    if user == Some(NOBODY_USER_NAME) {
        let d = format!(
            "Service runs under as '{NOBODY_USER_NAME}' user, which should not be used for services"
        );
        (9, Some(d))
    } else if info.dynamic_user && !is_root {
        with_description(0, "Service runs under a transient non-root user identity")
    } else if user.is_some_and(|u| !u.is_empty()) && !is_root {
        with_description(0, "Service runs under a static non-root user identity")
    } else if info.runtime_scope == RuntimeScope::User {
        // Same caveat as for runs_privileged(): root-owned user managers (user@0.service) will be
        // reported as non-root here, which is incorrect but matches the heuristic.
        with_description(0, "Service runs under the calling user's identity")
    } else {
        (10, None)
    }
}

fn assess_protect_home(info: &SecurityInfo) -> Assessment {
    let value = info.protect_home.as_deref().unwrap_or_default();
    match (parse_boolean(value), value) {
        (Ok(true), _) => with_description(0, "Service has no access to home directories"),
        (Err(_), "read-only") => {
            with_description(5, "Service has read-only access to home directories")
        }
        (Err(_), "tmpfs") => {
            with_description(1, "Service has access to fake empty home directories")
        }
        _ => with_description(10, "Service has full access to home directories"),
    }
}

fn assess_protect_system(info: &SecurityInfo) -> Assessment {
    let value = info.protect_system.as_deref().unwrap_or_default();
    match (parse_boolean(value), value) {
        (Ok(true), _) => with_description(
            5,
            "Service has limited write access to the OS file hierarchy",
        ),
        (Err(_), "full") => with_description(
            3,
            "Service has very limited write access to the OS file hierarchy",
        ),
        (Err(_), "strict") => with_description(
            0,
            "Service has strict read-only access to the OS file hierarchy",
        ),
        _ => with_description(10, "Service has full access to the OS file hierarchy"),
    }
}

fn assess_root_directory(info: &SecurityInfo) -> Assessment {
    let own = !empty_or_root(info.root_directory.as_deref())
        || !empty_or_root(info.root_image.as_deref());
    ((!own).into(), None)
}

fn assess_umask(info: &SecurityInfo) -> Assessment {
    let allows = |bit| info.umask & bit == 0;
    if allows(0o002) {
        with_description(10, "Files created by service are world-writable by default")
    } else if allows(0o004) {
        with_description(5, "Files created by service are world-readable by default")
    } else if allows(0o020) {
        with_description(2, "Files created by service are group-writable by default")
    } else if allows(0o040) {
        with_description(1, "Files created by service are group-readable by default")
    } else {
        with_description(
            0,
            "Files created by service are accessible only by service's own user by default",
        )
    }
}

fn assess_keyring_mode(info: &SecurityInfo) -> Assessment {
    (
        (info.keyring_mode.as_deref() != Some("private")).into(),
        None,
    )
}

fn assess_protect_proc(info: &SecurityInfo) -> Assessment {
    let badness = match info.protect_proc.as_deref() {
        Some("noaccess") => 1,
        Some("invisible" | "ptraceable") => 0,
        _ => 3,
    };
    (badness, None)
}

fn assess_proc_subset(info: &SecurityInfo) -> Assessment {
    ((info.proc_subset.as_deref() != Some("pid")).into(), None)
}

fn assess_notify_access(info: &SecurityInfo) -> Assessment {
    ((info.notify_access.as_deref() == Some("all")).into(), None)
}

fn assess_remove_ipc(info: &SecurityInfo) -> Assessment {
    if info.runtime_scope == RuntimeScope::User {
        with_description(
            NOT_APPLICABLE,
            "RemoveIPC= has no effect on per-user services",
        )
    } else if info.runs_privileged() {
        (NOT_APPLICABLE, None)
    } else {
        ((!info.remove_ipc).into(), None)
    }
}

fn assess_supplementary_groups(info: &SecurityInfo) -> Assessment {
    if info.runs_privileged() {
        (NOT_APPLICABLE, None)
    } else {
        ((!info.supplementary_groups.is_empty()).into(), None)
    }
}

fn assess_system_call_architectures(info: &SecurityInfo) -> Assessment {
    let l = &info.system_call_architectures;
    if l.is_empty() {
        with_description(10, "Service may execute system calls with all ABIs")
    } else if l.len() == 1 && l.contains("native") {
        with_description(0, "Service may execute system calls only with native ABI")
    } else {
        with_description(8, "Service may execute system calls with multiple ABIs")
    }
}

/// The first system call of the group that the filter lets through.
fn syscall_names_in_filter(info: &SecurityInfo, f: &SyscallFilterSet) -> Option<&'static str> {
    for syscall in f.items() {
        if syscall.starts_with('@') {
            if let Some(offender) =
                syscall_filter_set_find(syscall).and_then(|g| syscall_names_in_filter(info, g))
            {
                return Some(offender);
            }
            continue;
        }

        // Let's see if the system call actually exists on this platform, before complaining.
        if seccomp_syscall_resolve_name(syscall).is_none_or(|n| n < 0) {
            continue;
        }

        if info.system_call_filter.contains(syscall) == info.system_call_filter_allow_list {
            log_debug!("Offending syscall filter item: {syscall}");
            return Some(syscall);
        }
    }
    None
}

#[expect(
    clippy::unreachable,
    reason = "C asserts it, and a test checks the names in the table"
)]
fn assess_system_call_filter(info: &SecurityInfo, name: &str) -> Assessment {
    let Some(f) = syscall_filter_set_find(name) else {
        unreachable!("the table names a group that does not exist: {name}");
    };

    if !info.system_call_filter_allow_list && info.system_call_filter.is_empty() {
        return with_description(10, "Service does not filter system calls");
    }

    log_debug!("Analyzing system call filter, checking against: {name}");
    let offender = syscall_names_in_filter(info, f);
    log_debug!(
        "Result: {}",
        if offender.is_some() { "bad" } else { "good" }
    );

    let (b, d) = match (info.system_call_filter_allow_list, offender) {
        (true, Some(offender)) => (
            9,
            format!(
                "System call allow list defined for service, and {name} is included (e.g. {offender} is allowed)"
            ),
        ),
        (true, None) => (
            0,
            format!("System call allow list defined for service, and {name} is not included"),
        ),
        (false, Some(offender)) => (
            10,
            format!(
                "System call deny list defined for service, and {name} is not included (e.g. {offender} is allowed)"
            ),
        ),
        (false, None) => (
            0,
            format!("System call deny list defined for service, and {name} is included"),
        ),
    };
    (b, Some(d))
}

fn assess_ip_address_allow(info: &SecurityInfo) -> Assessment {
    if info.ip_filters_custom_ingress || info.ip_filters_custom_egress {
        with_description(
            0,
            "Service defines custom ingress/egress IP filters with BPF programs",
        )
    } else if !info.ip_address_deny_all {
        with_description(10, "Service does not define an IP address allow list")
    } else if info.ip_address_allow_other {
        with_description(
            5,
            "Service defines IP address allow list with non-localhost entries",
        )
    } else if info.ip_address_allow_localhost {
        with_description(
            2,
            "Service defines IP address allow list with only localhost entries",
        )
    } else {
        with_description(0, "Service blocks all IP address ranges")
    }
}

fn assess_device_allow(info: &SecurityInfo) -> Assessment {
    if !matches!(info.device_policy.as_deref(), Some("strict" | "closed")) {
        with_description(10, "Service has no device ACL")
    } else if info.device_allow.is_empty() {
        with_description(0, "Service has a minimal device ACL")
    } else {
        let d = format!(
            "Service has a device ACL with some special devices: {}",
            info.device_allow.join(" ")
        );
        (5, Some(d))
    }
}

fn assess_ambient_capabilities(info: &SecurityInfo) -> Assessment {
    ((info.ambient_capabilities != 0).into(), None)
}

const SECURITY_ASSESSOR_TABLE: &[Assessor] = &[
    Assessor {
        id: "User=/DynamicUser=",
        json_field: "UserOrDynamicUser",
        description_bad: Some("Service runs as root user"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#User=",
        weight: 2000,
        range: 10,
        assess: Assess::Function(assess_user),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SupplementaryGroups=",
        json_field: "SupplementaryGroups",
        description_good: Some("Service has no supplementary groups"),
        description_bad: Some("Service runs with supplementary groups"),
        description_na: Some("Service runs as root, option does not matter"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SupplementaryGroups=",
        weight: 200,
        range: 1,
        assess: Assess::Function(assess_supplementary_groups),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "PrivateDevices=",
        json_field: "PrivateDevices",
        description_good: Some("Service has no access to hardware devices"),
        description_bad: Some("Service potentially has access to hardware devices"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#PrivateDevices=",
        weight: 1000,
        range: 1,
        assess: Assess::Bool(|i| i.private_devices, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "PrivateMounts=",
        json_field: "PrivateMounts",
        description_good: Some("Service cannot install system mounts"),
        description_bad: Some("Service may install system mounts"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#PrivateMounts=",
        weight: 1000,
        range: 1,
        assess: Assess::Bool(|i| i.private_mounts, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "PrivateNetwork=",
        json_field: "PrivateNetwork",
        description_good: Some("Service has no access to the host's network"),
        description_bad: Some("Service has access to the host's network"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#PrivateNetwork=",
        weight: 2500,
        range: 1,
        assess: Assess::Bool(|i| i.private_network, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "PrivateTmp=",
        json_field: "PrivateTmp",
        description_good: Some("Service has no access to other software's temporary files"),
        description_bad: Some("Service has access to other software's temporary files"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#PrivateTmp=",
        weight: 1000,
        range: 1,
        assess: Assess::Bool(|i| i.private_tmp, false),
        default_dependencies_only: true,
        ..Assessor::EMPTY
    },
    Assessor {
        id: "PrivateUsers=",
        json_field: "PrivateUsers",
        description_good: Some("Service does not have access to other users"),
        description_bad: Some("Service has access to other users"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#PrivateUsers=",
        weight: 1000,
        range: 1,
        assess: Assess::Bool(|i| i.private_users, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "ProtectControlGroups=",
        json_field: "ProtectControlGroups",
        description_good: Some("Service cannot modify the control group file system"),
        description_bad: Some("Service may modify the control group file system"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#ProtectControlGroups=",
        weight: 1000,
        range: 1,
        assess: Assess::Bool(|i| i.protect_control_groups, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "ProtectKernelModules=",
        json_field: "ProtectKernelModules",
        description_good: Some("Service cannot load or read kernel modules"),
        description_bad: Some("Service may load or read kernel modules"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#ProtectKernelModules=",
        weight: 1000,
        range: 1,
        assess: Assess::Bool(|i| i.protect_kernel_modules, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "ProtectKernelTunables=",
        json_field: "ProtectKernelTunables",
        description_good: Some("Service cannot alter kernel tunables (/proc/sys, …)"),
        description_bad: Some("Service may alter kernel tunables"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#ProtectKernelTunables=",
        weight: 1000,
        range: 1,
        assess: Assess::Bool(|i| i.protect_kernel_tunables, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "ProtectKernelLogs=",
        json_field: "ProtectKernelLogs",
        description_good: Some("Service cannot read from or write to the kernel log ring buffer"),
        description_bad: Some("Service may read from or write to the kernel log ring buffer"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#ProtectKernelLogs=",
        weight: 1000,
        range: 1,
        assess: Assess::Bool(|i| i.protect_kernel_logs, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "ProtectClock=",
        json_field: "ProtectClock",
        description_good: Some("Service cannot write to the hardware clock or system clock"),
        description_bad: Some("Service may write to the hardware clock or system clock"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#ProtectClock=",
        weight: 1000,
        range: 1,
        assess: Assess::Bool(|i| i.protect_clock, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "ProtectHome=",
        json_field: "ProtectHome",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#ProtectHome=",
        weight: 1000,
        range: 10,
        assess: Assess::Function(assess_protect_home),
        default_dependencies_only: true,
        ..Assessor::EMPTY
    },
    Assessor {
        id: "ProtectHostname=",
        json_field: "ProtectHostname",
        description_good: Some("Service cannot change system host/domainname"),
        description_bad: Some("Service may change system host/domainname"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#ProtectHostname=",
        weight: 50,
        range: 1,
        assess: Assess::Bool(|i| i.protect_hostname, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "ProtectSystem=",
        json_field: "ProtectSystem",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#ProtectSystem=",
        weight: 1000,
        range: 10,
        assess: Assess::Function(assess_protect_system),
        default_dependencies_only: true,
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RootDirectory=/RootImage=",
        json_field: "RootDirectoryOrRootImage",
        description_good: Some("Service has its own root directory/image"),
        description_bad: Some("Service runs within the host's root directory"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RootDirectory=",
        weight: 200,
        range: 1,
        assess: Assess::Function(assess_root_directory),
        default_dependencies_only: true,
        ..Assessor::EMPTY
    },
    Assessor {
        id: "LockPersonality=",
        json_field: "LockPersonality",
        description_good: Some("Service cannot change ABI personality"),
        description_bad: Some("Service may change ABI personality"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#LockPersonality=",
        weight: 100,
        range: 1,
        assess: Assess::Bool(|i| i.lock_personality, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "MemoryDenyWriteExecute=",
        json_field: "MemoryDenyWriteExecute",
        description_good: Some("Service cannot create writable executable memory mappings"),
        description_bad: Some("Service may create writable executable memory mappings"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#MemoryDenyWriteExecute=",
        weight: 100,
        range: 1,
        assess: Assess::Bool(|i| i.memory_deny_write_execute, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "NoNewPrivileges=",
        json_field: "NoNewPrivileges",
        description_good: Some("Service processes cannot acquire new privileges"),
        description_bad: Some("Service processes may acquire new privileges"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#NoNewPrivileges=",
        weight: 1000,
        range: 1,
        assess: Assess::Bool(|i| i.no_new_privileges, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_SYS_ADMIN",
        json_field: "CapabilityBoundingSet_CAP_SYS_ADMIN",
        description_good: Some("Service has no administrator privileges"),
        description_bad: Some("Service has administrator privileges"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 1500,
        range: 1,
        assess: Assess::Capabilities(&[CAP_SYS_ADMIN]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_SET(UID|GID|PCAP)",
        json_field: "CapabilityBoundingSet_CAP_SET_UID_GID_PCAP",
        description_good: Some("Service cannot change UID/GID identities/capabilities"),
        description_bad: Some("Service may change UID/GID identities/capabilities"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 1500,
        range: 1,
        assess: Assess::Capabilities(&[CAP_SETUID, CAP_SETGID, CAP_SETPCAP]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_SYS_PTRACE",
        json_field: "CapabilityBoundingSet_CAP_SYS_PTRACE",
        description_good: Some("Service has no ptrace() debugging abilities"),
        description_bad: Some("Service has ptrace() debugging abilities"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 1500,
        range: 1,
        assess: Assess::Capabilities(&[CAP_SYS_PTRACE]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_SYS_TIME",
        json_field: "CapabilityBoundingSet_CAP_SYS_TIME",
        description_good: Some("Service processes cannot change the system clock"),
        description_bad: Some("Service processes may change the system clock"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 1000,
        range: 1,
        assess: Assess::Capabilities(&[CAP_SYS_TIME]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_NET_ADMIN",
        json_field: "CapabilityBoundingSet_CAP_NET_ADMIN",
        description_good: Some("Service has no network configuration privileges"),
        description_bad: Some("Service has network configuration privileges"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 1000,
        range: 1,
        assess: Assess::Capabilities(&[CAP_NET_ADMIN]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_SYS_RAWIO",
        json_field: "CapabilityBoundingSet_CAP_SYS_RAWIO",
        description_good: Some("Service has no raw I/O access"),
        description_bad: Some("Service has raw I/O access"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 1000,
        range: 1,
        assess: Assess::Capabilities(&[CAP_SYS_RAWIO]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_SYS_MODULE",
        json_field: "CapabilityBoundingSet_CAP_SYS_MODULE",
        description_good: Some("Service cannot load kernel modules"),
        description_bad: Some("Service may load kernel modules"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 1000,
        range: 1,
        assess: Assess::Capabilities(&[CAP_SYS_MODULE]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_AUDIT_*",
        json_field: "CapabilityBoundingSet_CAP_AUDIT",
        description_good: Some("Service has no audit subsystem access"),
        description_bad: Some("Service has audit subsystem access"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 500,
        range: 1,
        assess: Assess::Capabilities(&[CAP_AUDIT_CONTROL, CAP_AUDIT_READ, CAP_AUDIT_WRITE]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_SYSLOG",
        json_field: "CapabilityBoundingSet_CAP_SYSLOG",
        description_good: Some("Service has no access to kernel logging"),
        description_bad: Some("Service has access to kernel logging"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 500,
        range: 1,
        assess: Assess::Capabilities(&[CAP_SYSLOG]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_SYS_(NICE|RESOURCE)",
        json_field: "CapabilityBoundingSet_CAP_SYS_NICE_RESOURCE",
        description_good: Some("Service has no privileges to change resource use parameters"),
        description_bad: Some("Service has privileges to change resource use parameters"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 500,
        range: 1,
        assess: Assess::Capabilities(&[CAP_SYS_NICE, CAP_SYS_RESOURCE]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_MKNOD",
        json_field: "CapabilityBoundingSet_CAP_MKNOD",
        description_good: Some("Service cannot create device nodes"),
        description_bad: Some("Service may create device nodes"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 500,
        range: 1,
        assess: Assess::Capabilities(&[CAP_MKNOD]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_(CHOWN|FSETID|SETFCAP)",
        json_field: "CapabilityBoundingSet_CAP_CHOWN_FSETID_SETFCAP",
        description_good: Some("Service cannot change file ownership/access mode/capabilities"),
        description_bad: Some(
            "Service may change file ownership/access mode/capabilities unrestricted",
        ),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 1000,
        range: 1,
        assess: Assess::Capabilities(&[CAP_CHOWN, CAP_FSETID, CAP_SETFCAP]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_(DAC_*|FOWNER|IPC_OWNER)",
        json_field: "CapabilityBoundingSet_CAP_DAC_FOWNER_IPC_OWNER",
        description_good: Some("Service cannot override UNIX file/IPC permission checks"),
        description_bad: Some("Service may override UNIX file/IPC permission checks"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 1000,
        range: 1,
        assess: Assess::Capabilities(&[
            CAP_DAC_OVERRIDE,
            CAP_DAC_READ_SEARCH,
            CAP_FOWNER,
            CAP_IPC_OWNER,
        ]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_KILL",
        json_field: "CapabilityBoundingSet_CAP_KILL",
        description_good: Some("Service cannot send UNIX signals to arbitrary processes"),
        description_bad: Some("Service may send UNIX signals to arbitrary processes"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 500,
        range: 1,
        assess: Assess::Capabilities(&[CAP_KILL]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_NET_(BIND_SERVICE|BROADCAST|RAW)",
        json_field: "CapabilityBoundingSet_CAP_NET_BIND_SERVICE_BROADCAST_RAW)",
        description_good: Some("Service has no elevated networking privileges"),
        description_bad: Some("Service has elevated networking privileges"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 500,
        range: 1,
        assess: Assess::Capabilities(&[CAP_NET_BIND_SERVICE, CAP_NET_BROADCAST, CAP_NET_RAW]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_SYS_BOOT",
        json_field: "CapabilityBoundingSet_CAP_SYS_BOOT",
        description_good: Some("Service cannot issue reboot()"),
        description_bad: Some("Service may issue reboot()"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 100,
        range: 1,
        assess: Assess::Capabilities(&[CAP_SYS_BOOT]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_MAC_*",
        json_field: "CapabilityBoundingSet_CAP_MAC",
        description_good: Some("Service cannot adjust SMACK MAC"),
        description_bad: Some("Service may adjust SMACK MAC"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 100,
        range: 1,
        assess: Assess::Capabilities(&[CAP_MAC_ADMIN, CAP_MAC_OVERRIDE]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_LINUX_IMMUTABLE",
        json_field: "CapabilityBoundingSet_CAP_LINUX_IMMUTABLE",
        description_good: Some("Service cannot mark files immutable"),
        description_bad: Some("Service may mark files immutable"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 75,
        range: 1,
        assess: Assess::Capabilities(&[CAP_LINUX_IMMUTABLE]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_IPC_LOCK",
        json_field: "CapabilityBoundingSet_CAP_IPC_LOCK",
        description_good: Some("Service cannot lock memory into RAM"),
        description_bad: Some("Service may lock memory into RAM"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 50,
        range: 1,
        assess: Assess::Capabilities(&[CAP_IPC_LOCK]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_SYS_CHROOT",
        json_field: "CapabilityBoundingSet_CAP_SYS_CHROOT",
        description_good: Some("Service cannot issue chroot()"),
        description_bad: Some("Service may issue chroot()"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 50,
        range: 1,
        assess: Assess::Capabilities(&[CAP_SYS_CHROOT]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_BLOCK_SUSPEND",
        json_field: "CapabilityBoundingSet_CAP_BLOCK_SUSPEND",
        description_good: Some("Service cannot establish wake locks"),
        description_bad: Some("Service may establish wake locks"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 25,
        range: 1,
        assess: Assess::Capabilities(&[CAP_BLOCK_SUSPEND]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_WAKE_ALARM",
        json_field: "CapabilityBoundingSet_CAP_WAKE_ALARM",
        description_good: Some("Service cannot program timers that wake up the system"),
        description_bad: Some("Service may program timers that wake up the system"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 25,
        range: 1,
        assess: Assess::Capabilities(&[CAP_WAKE_ALARM]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_LEASE",
        json_field: "CapabilityBoundingSet_CAP_LEASE",
        description_good: Some("Service cannot create file leases"),
        description_bad: Some("Service may create file leases"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 25,
        range: 1,
        assess: Assess::Capabilities(&[CAP_LEASE]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_SYS_TTY_CONFIG",
        json_field: "CapabilityBoundingSet_CAP_SYS_TTY_CONFIG",
        description_good: Some("Service cannot issue vhangup()"),
        description_bad: Some("Service may issue vhangup()"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 25,
        range: 1,
        assess: Assess::Capabilities(&[CAP_SYS_TTY_CONFIG]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_SYS_PACCT",
        json_field: "CapabilityBoundingSet_CAP_SYS_PACCT",
        description_good: Some("Service cannot use acct()"),
        description_bad: Some("Service may use acct()"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 25,
        range: 1,
        assess: Assess::Capabilities(&[CAP_SYS_PACCT]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "CapabilityBoundingSet=~CAP_BPF",
        json_field: "CapabilityBoundingSet_CAP_BPF",
        description_good: Some("Service may not load BPF programs"),
        description_bad: Some("Service may load BPF programs"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#CapabilityBoundingSet=",
        weight: 25,
        range: 1,
        assess: Assess::Capabilities(&[CAP_BPF]),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "UMask=",
        json_field: "UMask",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#UMask=",
        weight: 100,
        range: 10,
        assess: Assess::Function(assess_umask),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "KeyringMode=",
        json_field: "KeyringMode",
        description_good: Some("Service doesn't share key material with other services"),
        description_bad: Some("Service shares key material with other service"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#KeyringMode=",
        weight: 1000,
        range: 1,
        assess: Assess::Function(assess_keyring_mode),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "ProtectProc=",
        json_field: "ProtectProc",
        description_good: Some("Service has restricted access to process tree (/proc hidepid=)"),
        description_bad: Some("Service has full access to process tree (/proc hidepid=)"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#ProtectProc=",
        weight: 1000,
        range: 3,
        assess: Assess::Function(assess_protect_proc),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "ProcSubset=",
        json_field: "ProcSubset",
        description_good: Some("Service has no access to non-process /proc files (/proc subset=)"),
        description_bad: Some("Service has full access to non-process /proc files (/proc subset=)"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#ProcSubset=",
        weight: 10,
        range: 1,
        assess: Assess::Function(assess_proc_subset),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "NotifyAccess=",
        json_field: "NotifyAccess",
        description_good: Some("Service child processes cannot alter service state"),
        description_bad: Some("Service child processes may alter service state"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#NotifyAccess=",
        weight: 1000,
        range: 1,
        assess: Assess::Function(assess_notify_access),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RemoveIPC=",
        json_field: "RemoveIPC",
        description_good: Some("Service user cannot leave SysV IPC objects around"),
        description_bad: Some("Service user may leave SysV IPC objects around"),
        description_na: Some("Service runs as root, option does not apply"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RemoveIPC=",
        weight: 100,
        range: 1,
        assess: Assess::Function(assess_remove_ipc),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "Delegate=",
        json_field: "Delegate",
        description_good: Some("Service does not maintain its own delegated control group subtree"),
        description_bad: Some("Service maintains its own delegated control group subtree"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#Delegate=",
        weight: 100,
        range: 1,
        assess: Assess::Bool(|i| i.delegate, true),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictRealtime=",
        json_field: "RestrictRealtime",
        description_good: Some("Service realtime scheduling access is restricted"),
        description_bad: Some("Service may acquire realtime scheduling"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictRealtime=",
        weight: 500,
        range: 1,
        assess: Assess::Bool(|i| i.restrict_realtime, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictSUIDSGID=",
        json_field: "RestrictSUIDSGID",
        description_good: Some("SUID/SGID file creation by service is restricted"),
        description_bad: Some("Service may create SUID/SGID files"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictSUIDSGID=",
        weight: 1000,
        range: 1,
        assess: Assess::Bool(|i| i.restrict_suid_sgid, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictNamespaces=~user",
        json_field: "RestrictNamespaces_user",
        description_good: Some("Service cannot create user namespaces"),
        description_bad: Some("Service may create user namespaces"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictNamespaces=",
        weight: 1500,
        range: 1,
        assess: Assess::Namespaces(libc::CLONE_NEWUSER),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictNamespaces=~mnt",
        json_field: "RestrictNamespaces_mnt",
        description_good: Some("Service cannot create file system namespaces"),
        description_bad: Some("Service may create file system namespaces"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictNamespaces=",
        weight: 500,
        range: 1,
        assess: Assess::Namespaces(libc::CLONE_NEWNS),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictNamespaces=~ipc",
        json_field: "RestrictNamespaces_ipc",
        description_good: Some("Service cannot create IPC namespaces"),
        description_bad: Some("Service may create IPC namespaces"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictNamespaces=",
        weight: 500,
        range: 1,
        assess: Assess::Namespaces(libc::CLONE_NEWIPC),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictNamespaces=~pid",
        json_field: "RestrictNamespaces_pid",
        description_good: Some("Service cannot create process namespaces"),
        description_bad: Some("Service may create process namespaces"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictNamespaces=",
        weight: 500,
        range: 1,
        assess: Assess::Namespaces(libc::CLONE_NEWPID),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictNamespaces=~cgroup",
        json_field: "RestrictNamespaces_cgroup",
        description_good: Some("Service cannot create cgroup namespaces"),
        description_bad: Some("Service may create cgroup namespaces"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictNamespaces=",
        weight: 500,
        range: 1,
        assess: Assess::Namespaces(libc::CLONE_NEWCGROUP),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictNamespaces=~net",
        json_field: "RestrictNamespaces_net",
        description_good: Some("Service cannot create network namespaces"),
        description_bad: Some("Service may create network namespaces"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictNamespaces=",
        weight: 500,
        range: 1,
        assess: Assess::Namespaces(libc::CLONE_NEWNET),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictNamespaces=~uts",
        json_field: "RestrictNamespaces_uts",
        description_good: Some("Service cannot create hostname namespaces"),
        description_bad: Some("Service may create hostname namespaces"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictNamespaces=",
        weight: 100,
        range: 1,
        assess: Assess::Namespaces(libc::CLONE_NEWUTS),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictAddressFamilies=~AF_(INET|INET6)",
        json_field: "RestrictAddressFamilies_AF_INET_INET6",
        description_good: Some("Service cannot allocate Internet sockets"),
        description_bad: Some("Service may allocate Internet sockets"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictAddressFamilies=",
        weight: 1500,
        range: 1,
        assess: Assess::Bool(|i| i.restrict_address_family_inet, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictAddressFamilies=~AF_UNIX",
        json_field: "RestrictAddressFamilies_AF_UNIX",
        description_good: Some("Service cannot allocate local sockets"),
        description_bad: Some("Service may allocate local sockets"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictAddressFamilies=",
        weight: 25,
        range: 1,
        assess: Assess::Bool(|i| i.restrict_address_family_unix, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictAddressFamilies=~AF_NETLINK",
        json_field: "RestrictAddressFamilies_AF_NETLINK",
        description_good: Some("Service cannot allocate netlink sockets"),
        description_bad: Some("Service may allocate netlink sockets"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictAddressFamilies=",
        weight: 200,
        range: 1,
        assess: Assess::Bool(|i| i.restrict_address_family_netlink, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictAddressFamilies=~AF_PACKET",
        json_field: "RestrictAddressFamilies_AF_PACKET",
        description_good: Some("Service cannot allocate packet sockets"),
        description_bad: Some("Service may allocate packet sockets"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictAddressFamilies=",
        weight: 1000,
        range: 1,
        assess: Assess::Bool(|i| i.restrict_address_family_packet, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "RestrictAddressFamilies=~…",
        json_field: "RestrictAddressFamilies_OTHER",
        description_good: Some("Service cannot allocate exotic sockets"),
        description_bad: Some("Service may allocate exotic sockets"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#RestrictAddressFamilies=",
        weight: 1250,
        range: 1,
        assess: Assess::Bool(|i| i.restrict_address_family_other, false),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SystemCallArchitectures=",
        json_field: "SystemCallArchitectures",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SystemCallArchitectures=",
        weight: 1000,
        range: 10,
        assess: Assess::Function(assess_system_call_architectures),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SystemCallFilter=~@swap",
        json_field: "SystemCallFilter_swap",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SystemCallFilter=",
        weight: 1000,
        range: 10,
        assess: Assess::SystemCallFilter("@swap"),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SystemCallFilter=~@obsolete",
        json_field: "SystemCallFilter_obsolete",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SystemCallFilter=",
        weight: 250,
        range: 10,
        assess: Assess::SystemCallFilter("@obsolete"),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SystemCallFilter=~@clock",
        json_field: "SystemCallFilter_clock",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SystemCallFilter=",
        weight: 1000,
        range: 10,
        assess: Assess::SystemCallFilter("@clock"),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SystemCallFilter=~@cpu-emulation",
        json_field: "SystemCallFilter_cpu_emulation",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SystemCallFilter=",
        weight: 250,
        range: 10,
        assess: Assess::SystemCallFilter("@cpu-emulation"),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SystemCallFilter=~@debug",
        json_field: "SystemCallFilter_debug",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SystemCallFilter=",
        weight: 1000,
        range: 10,
        assess: Assess::SystemCallFilter("@debug"),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SystemCallFilter=~@mount",
        json_field: "SystemCallFilter_mount",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SystemCallFilter=",
        weight: 1000,
        range: 10,
        assess: Assess::SystemCallFilter("@mount"),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SystemCallFilter=~@module",
        json_field: "SystemCallFilter_module",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SystemCallFilter=",
        weight: 1000,
        range: 10,
        assess: Assess::SystemCallFilter("@module"),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SystemCallFilter=~@raw-io",
        json_field: "SystemCallFilter_raw_io",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SystemCallFilter=",
        weight: 1000,
        range: 10,
        assess: Assess::SystemCallFilter("@raw-io"),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SystemCallFilter=~@reboot",
        json_field: "SystemCallFilter_reboot",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SystemCallFilter=",
        weight: 1000,
        range: 10,
        assess: Assess::SystemCallFilter("@reboot"),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SystemCallFilter=~@privileged",
        json_field: "SystemCallFilter_privileged",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SystemCallFilter=",
        weight: 700,
        range: 10,
        assess: Assess::SystemCallFilter("@privileged"),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "SystemCallFilter=~@resources",
        json_field: "SystemCallFilter_resources",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#SystemCallFilter=",
        weight: 700,
        range: 10,
        assess: Assess::SystemCallFilter("@resources"),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "IPAddressDeny=",
        json_field: "IPAddressDeny",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.resource-control.html#IPAddressAllow=ADDRESS%5B/PREFIXLENGTH%5D…",
        weight: 1000,
        range: 10,
        assess: Assess::Function(assess_ip_address_allow),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "DeviceAllow=",
        json_field: "DeviceAllow",
        url: "https://www.freedesktop.org/software/systemd/man/systemd.resource-control.html#DeviceAllow=",
        weight: 1000,
        range: 10,
        assess: Assess::Function(assess_device_allow),
        ..Assessor::EMPTY
    },
    Assessor {
        id: "AmbientCapabilities=",
        json_field: "AmbientCapabilities",
        description_good: Some("Service process does not receive ambient capabilities"),
        description_bad: Some("Service process receives ambient capabilities"),
        url: "https://www.freedesktop.org/software/systemd/man/systemd.exec.html#AmbientCapabilities=",
        weight: 500,
        range: 1,
        assess: Assess::Function(assess_ambient_capabilities),
        ..Assessor::EMPTY
    },
];

struct Badness {
    exposure: u64,
    name: &'static str,
    color: Option<fn() -> &'static str>,
    smiley: Glyph,
}

const BADNESS_TABLE: &[Badness] = &[
    Badness {
        exposure: 100,
        name: "DANGEROUS",
        color: Some(ansi_highlight_red),
        smiley: Glyph::DepressedSmiley,
    },
    Badness {
        exposure: 90,
        name: "UNSAFE",
        color: Some(ansi_highlight_red),
        smiley: Glyph::UnhappySmiley,
    },
    Badness {
        exposure: 75,
        name: "EXPOSED",
        color: Some(ansi_highlight_yellow),
        smiley: Glyph::SlightlyUnhappySmiley,
    },
    Badness {
        exposure: 50,
        name: "MEDIUM",
        color: None,
        smiley: Glyph::NeutralSmiley,
    },
    Badness {
        exposure: 10,
        name: "OK",
        color: Some(ansi_highlight_green),
        smiley: Glyph::SlightlyHappySmiley,
    },
    Badness {
        exposure: 1,
        name: "SAFE",
        color: Some(ansi_highlight_green),
        smiley: Glyph::HappySmiley,
    },
    Badness {
        exposure: 0,
        name: "PERFECT",
        color: Some(ansi_highlight_green),
        smiley: Glyph::EcstaticSmiley,
    },
];

/// Tenths, with a digit after the dot.
fn format_exposure(x: u64) -> String {
    format!("{}.{}", x / 10, x % 10)
}

/// The line of one assessor, without the exposure, which depends on all of them.
fn details_cells(
    a: &Assessor,
    policy: Option<&Value>,
    badness: u64,
    description: Option<&str>,
    weight: u64,
    range: u64,
) -> Vec<Cell> {
    // The range of the policy only counts for the exposure.
    let (checkmark, default, color) = if badness == NOT_APPLICABLE {
        (
            None,
            a.description(policy, "description_na", a.description_na),
            "",
        )
    } else if badness == a.range {
        (
            Some(false),
            a.description(policy, "description_bad", a.description_bad),
            ansi_highlight_red(),
        )
    } else if badness == 0 {
        (
            Some(true),
            a.description(policy, "description_good", a.description_good),
            ansi_highlight_green(),
        )
    } else {
        (Some(false), None, ansi_highlight_red())
    };

    let number = |n: u64| Cell::uint(n).align_percent(100);
    vec![
        match checkmark {
            None => Cell::empty(),
            Some(b) => Cell::new(CellData::BooleanCheckmark(b))
                .minimum_width(1)
                .maximum_width(1)
                .ellipsize_percent(0)
                .color(color),
        },
        Cell::string(a.id).url(a.url),
        Cell::string(a.json_field),
        Cell::opt_string(description.or(default)),
        number(weight),
        number(badness),
        number(range),
    ]
}

fn details_table_new() -> Table {
    let mut t = Table::new(&[
        " ",
        "name",
        "json_field",
        "description",
        "weight",
        "badness",
        "range",
        "exposure",
    ]);
    t.set_json_field_name(0, "set");
    t.set_sort(&[3, 1]);
    t.set_reverse(3, true);
    if getenv_bool("SYSTEMD_ANALYZE_DEBUG") != Ok(true) {
        t.set_display(&[0, 1, 2, 3, 7]);
    }
    t
}

struct AssessedLine {
    cells: Vec<Cell>,
    badness: u64,
    weight: u64,
    range: u64,
}

/// `EINVAL` if the exposure is above the threshold.
#[expect(
    clippy::panic_in_result_fn,
    clippy::unreachable,
    reason = "the same assertions as in C, a policy of the user can trigger them there, too"
)]
fn assess(
    info: &SecurityInfo,
    overview_table: Option<&mut Table>,
    flags: AnalyzeSecurityFlags,
    policy: Option<&Value>,
    args: &Args,
) -> Result {
    let (mut badness_sum, mut weight_sum) = (0u64, 0u64);
    let details = !flags.contains(AnalyzeSecurityFlags::SHORT);
    let mut lines = Vec::new();

    for a in SECURITY_ASSESSOR_TABLE {
        let weight = a.number(policy, "weight", a.weight);
        let range = a.number(policy, "range", a.range);

        let (badness, d) = if a.default_dependencies_only && !info.default_dependencies {
            with_description(
                NOT_APPLICABLE,
                "Service runs in special boot phase, option is not appropriate",
            )
        } else if weight == 0 {
            with_description(NOT_APPLICABLE, "Option excluded by policy, skipping")
        } else {
            a.assess(info)
        };

        assert!(range > 0, "the range of {} is zero", a.id);

        if badness != NOT_APPLICABLE {
            assert!(badness <= range, "the badness of {} is out of range", a.id);
            badness_sum = badness_sum.wrapping_add(badness.wrapping_mul(weight).div_ceil(range));
            weight_sum = weight_sum.wrapping_add(weight);
        }

        if details {
            lines.push(AssessedLine {
                cells: details_cells(a, policy, badness, d.as_deref(), weight, range),
                badness,
                weight,
                range,
            });
        }
    }

    assert!(weight_sum > 0, "the weights of all assessors are zero");

    if details {
        let mut table = details_table_new();
        for l in lines {
            table.add_many(l.cells);
            let exposure = if matches!(l.badness, 0 | NOT_APPLICABLE) {
                Cell::empty()
            } else {
                let x = l.badness.wrapping_mul(l.weight).wrapping_mul(100);
                Cell::string(format_exposure(x.div_ceil(l.range).div_ceil(weight_sum)))
            };
            table.add(exposure.align_percent(100));
        }

        if !args.json_format_flags.enabled() {
            table.hide_column_from_display(&[2]);
        }
        table.print_with_pager(args.json_format_flags, args.pager_flags, true)?;
    }

    let exposure = badness_sum.wrapping_mul(100).div_ceil(weight_sum);
    let Some(b) = BADNESS_TABLE.iter().find(|b| exposure >= b.exposure) else {
        unreachable!("the last line takes everything");
    };
    let color = b.color.map(|color| color());

    if details && !args.json_format_flags.enabled() {
        // If we shall output the details table, also print the brief summary underneath.
        let id = info.id.as_deref().unwrap_or("(null)");
        let name = match &info.fragment_path {
            Some(path) => terminal_urlify_path(path, info.id.as_deref())?,
            None => id.to_owned(),
        };
        println!(
            "\n{} {}Overall exposure level for {name}{}: {}{} {}{} {}",
            glyph(Glyph::ArrowRight),
            ansi_highlight(),
            ansi_normal(),
            color.unwrap_or_default(),
            format_exposure(exposure),
            b.name,
            ansi_normal(),
            glyph(b.smiley)
        );
    }

    let _ = sd_basic::stdio::stdout().flush();

    if let Some(table) = overview_table {
        let mut unit = Cell::opt_string(info.id.as_deref());
        if let Some(path) = &info.fragment_path {
            let url = file_url_from_path(path)
                .map_err(|e| log_error_errno!(e, "Failed to generate URL from path"))?;
            unit = unit.url(url);
        }
        let mut name = Cell::string(b.name);
        if let Some(color) = color {
            name = name.color(color);
        }
        table.add_many([
            unit,
            Cell::string(format_exposure(exposure)).align_percent(100),
            name,
            Cell::string(glyph(b.smiley)),
        ]);
    }

    if exposure > args.threshold.into() {
        return Err(Errno::EINVAL);
    }
    Ok(())
}

fn property_read_restrict_address_families(
    info: &mut SecurityInfo,
    _member: &str,
    m: &Message,
) -> Result {
    let (allow_list, names) = m.read::<(bool, Vec<&str>)>()?;
    let families = names.into_iter().map(|name| match name {
        "AF_INET" => libc::AF_INET,
        "AF_INET6" => libc::AF_INET6,
        "AF_UNIX" => libc::AF_UNIX,
        "AF_NETLINK" => libc::AF_NETLINK,
        "AF_PACKET" => libc::AF_PACKET,
        _ => libc::AF_UNSPEC, // One of the other ones.
    });
    info.set_address_families(allow_list, families);
    Ok(())
}

fn property_read_syscall_archs(info: &mut SecurityInfo, _member: &str, m: &Message) -> Result {
    info.system_call_architectures
        .extend(m.read::<Vec<String>>()?);
    Ok(())
}

fn property_read_system_call_filter(info: &mut SecurityInfo, _member: &str, m: &Message) -> Result {
    let (allow_list, names) = m.read::<(bool, Vec<&str>)>()?;
    info.system_call_filter_allow_list = allow_list;
    for name in names {
        // Ignore errno or action after colon.
        let name = name.split_once(':').map_or(name, |(name, _)| name);
        info.system_call_filter.insert(name.to_owned());
    }
    Ok(())
}

fn property_read_ip_address_allow(info: &mut SecurityInfo, member: &str, m: &Message) -> Result {
    let (mut deny_ipv4, mut deny_ipv6) = (false, false);

    for (family, data, prefixlen) in m.read::<Vec<(i32, &[u8], u32)>>()? {
        let ipv4 = <[u8; 4]>::try_from(data)
            .ok()
            .filter(|_| family == libc::AF_INET);
        let ipv6 = <[u8; 16]>::try_from(data)
            .ok()
            .filter(|_| family == libc::AF_INET6);
        if member == "IPAddressAllow" {
            let address = match (ipv4, ipv6) {
                (Some(a), _) if prefixlen == 8 => Some(IpAddr::V4(Ipv4Addr::from(a))),
                (_, Some(a)) if prefixlen == 128 => Some(IpAddr::V6(Ipv6Addr::from(a))),
                _ => None,
            };
            if address.is_some_and(in_addr_is_localhost) {
                info.ip_address_allow_localhost = true;
            } else {
                info.ip_address_allow_other = true;
            }
        } else if prefixlen == 0 {
            deny_ipv4 |= ipv4.is_some();
            deny_ipv6 |= ipv6.is_some();
        }
    }

    // IPAddressAllow= resets this, but IPAddressDeny= comes after it.
    info.ip_address_deny_all = deny_ipv4 && deny_ipv6;
    Ok(())
}

fn property_read_ip_filters(info: &mut SecurityInfo, member: &str, m: &Message) -> Result {
    let custom = !m.read::<Vec<&str>>()?.is_empty();
    match member {
        "IPIngressFilterPath" => info.ip_filters_custom_ingress = custom,
        _ => info.ip_filters_custom_egress = custom,
    }
    Ok(())
}

fn property_read_device_allow(info: &mut SecurityInfo, _member: &str, m: &Message) -> Result {
    for (name, policy) in m.read::<Vec<(&str, &str)>>()? {
        info.device_allow.push(format!("{name}:{policy}"));
    }
    Ok(())
}

static SECURITY_MAP: &[BusPropertiesMap<SecurityInfo>] = &[
    bus_property!("AmbientCapabilities", "t", ambient_capabilities),
    bus_property!("CapabilityBoundingSet", "t", capability_bounding_set),
    bus_property!("DefaultDependencies", "b", default_dependencies),
    bus_property!("Delegate", "b", delegate),
    bus_property!("DeviceAllow", "a(ss)", => property_read_device_allow),
    bus_property!("DevicePolicy", "s", device_policy),
    bus_property!("DynamicUser", "b", dynamic_user),
    bus_property!("FragmentPath", "s", fragment_path),
    bus_property!("IPAddressAllow", "a(iayu)", => property_read_ip_address_allow),
    bus_property!("IPAddressDeny", "a(iayu)", => property_read_ip_address_allow),
    bus_property!("IPIngressFilterPath", "as", => property_read_ip_filters),
    bus_property!("IPEgressFilterPath", "as", => property_read_ip_filters),
    bus_property!("Id", "s", id),
    bus_property!("KeyringMode", "s", keyring_mode),
    bus_property!("ProtectProc", "s", protect_proc),
    bus_property!("ProcSubset", "s", proc_subset),
    bus_property!("LoadState", "s", load_state),
    bus_property!("LockPersonality", "b", lock_personality),
    bus_property!("MemoryDenyWriteExecute", "b", memory_deny_write_execute),
    bus_property!("NoNewPrivileges", "b", no_new_privileges),
    bus_property!("NotifyAccess", "s", notify_access),
    bus_property!("PrivateDevices", "b", private_devices),
    bus_property!("PrivateMounts", "b", private_mounts),
    bus_property!("PrivateNetwork", "b", private_network),
    bus_property!("PrivateTmp", "b", private_tmp),
    bus_property!("PrivateUsers", "b", private_users),
    bus_property!("ProtectControlGroups", "b", protect_control_groups),
    bus_property!("ProtectHome", "s", protect_home),
    bus_property!("ProtectHostname", "b", protect_hostname),
    bus_property!("ProtectKernelModules", "b", protect_kernel_modules),
    bus_property!("ProtectKernelTunables", "b", protect_kernel_tunables),
    bus_property!("ProtectKernelLogs", "b", protect_kernel_logs),
    bus_property!("ProtectClock", "b", protect_clock),
    bus_property!("ProtectSystem", "s", protect_system),
    bus_property!("RemoveIPC", "b", remove_ipc),
    bus_property!("RestrictAddressFamilies", "(bas)", => property_read_restrict_address_families),
    bus_property!("RestrictNamespaces", "t", restrict_namespaces),
    bus_property!("RestrictRealtime", "b", restrict_realtime),
    bus_property!("RestrictSUIDSGID", "b", restrict_suid_sgid),
    bus_property!("RootDirectory", "s", root_directory),
    bus_property!("RootImage", "s", root_image),
    bus_property!("SupplementaryGroups", "as", supplementary_groups),
    bus_property!("SystemCallArchitectures", "as", => property_read_syscall_archs),
    bus_property!("SystemCallFilter", "(bas)", => property_read_system_call_filter),
    bus_property!("Type", "s", unit_type),
    bus_property!("UMask", "u", umask),
    bus_property!("User", "s", user),
];

/// `None` for a unit that the flags leave out.
fn acquire_security_info(
    bus: &Bus,
    name: &str,
    scope: RuntimeScope,
    flags: AnalyzeSecurityFlags,
) -> Result<Option<SecurityInfo>> {
    let mut info = SecurityInfo::new(scope);
    let path = unit_dbus_path_from_name(name);
    bus_map_all_properties(bus, SYSTEMD1, &path, SECURITY_MAP, &mut info)
        .map_err(|e| log_error_synthetic!(e.errno(), "Failed to get unit properties: {e}"))?;

    match info.load_state.as_deref() {
        Some("loaded") => {}
        _ if flags.contains(AnalyzeSecurityFlags::ONLY_LOADED) => return Ok(None),
        state => {
            match state {
                Some("not-found") => log_error!("Unit {name} not found, cannot analyze."),
                Some("masked") => log_error!("Unit {name} is masked, cannot analyze."),
                _ => log_error!("Unit {name} not loaded properly, cannot analyze."),
            }
            return Err(Errno::EINVAL);
        }
    }

    if flags.contains(AnalyzeSecurityFlags::ONLY_LONG_RUNNING)
        && info.unit_type.as_deref() == Some("oneshot")
    {
        return Ok(None);
    }

    if info.private_devices
        || info.private_tmp
        || info.protect_control_groups
        || info.protect_kernel_tunables
        || info.protect_kernel_modules
        || info.protect_home.as_deref() != Some("no")
        || info.protect_system.as_deref() != Some("no")
        || info.root_image.is_some()
    {
        info.private_mounts = true;
    }

    for (protected, capabilities) in [
        (info.protect_kernel_modules, &[CAP_SYS_MODULE][..]),
        (info.protect_kernel_logs, &[CAP_SYSLOG]),
        (info.protect_clock, &[CAP_SYS_TIME, CAP_WAKE_ALARM]),
        (info.private_devices, &[CAP_MKNOD, CAP_SYS_RAWIO]),
    ] {
        if protected {
            info.capability_bounding_set &= !mask(capabilities);
        }
    }

    Ok(Some(info))
}

fn analyze_security_one(
    bus: &Bus,
    name: &str,
    overview_table: Option<&mut Table>,
    flags: AnalyzeSecurityFlags,
    policy: Option<&Value>,
    args: &Args,
) -> Result {
    match acquire_security_info(bus, name, args.runtime_scope, flags)? {
        Some(info) => assess(&info, overview_table, flags, policy, args),
        None => Ok(()),
    }
}

fn read_exec_context(info: &mut SecurityInfo, c: &ExecContext) {
    let name = |s: &str| Some(s.to_owned());

    info.ambient_capabilities = c.capability_ambient_set;
    info.capability_bounding_set = c.capability_bounding_set;
    info.user.clone_from(&c.user);
    info.supplementary_groups
        .clone_from(&c.supplementary_groups);
    info.dynamic_user = c.dynamic_user;
    info.keyring_mode = name(c.keyring_mode.as_str());
    info.protect_proc = name(c.protect_proc.as_str());
    info.proc_subset = name(c.proc_subset.as_str());
    info.lock_personality = c.lock_personality;
    info.memory_deny_write_execute = c.memory_deny_write_execute;
    info.no_new_privileges = c.no_new_privileges;
    info.protect_hostname = c.protect_hostname != ProtectHostname::No;
    info.private_devices = c.private_devices;
    // Upstream converts -1, which stands for "not set", to true.
    info.private_mounts = c.private_mounts.unwrap_or(true);
    info.private_network = c.private_network;
    info.private_tmp = c.private_tmp != PrivateTmp::No;
    info.private_users = c.private_users != PrivateUsers::No;
    info.protect_control_groups = c.protect_control_groups != ProtectControlGroups::No;
    info.protect_kernel_modules = c.protect_kernel_modules;
    info.protect_kernel_tunables = c.protect_kernel_tunables;
    info.protect_kernel_logs = c.protect_kernel_logs;
    info.protect_clock = c.protect_clock;
    info.protect_home = name(c.protect_home.as_str());
    info.protect_system = name(c.protect_system.as_str());
    info.remove_ipc = c.remove_ipc;
    info.set_address_families(
        c.address_families_allow_list,
        c.address_families.iter().copied().filter(|af| *af != 0),
    );
    info.restrict_namespaces = c.restrict_namespaces;
    info.restrict_realtime = c.restrict_realtime;
    info.restrict_suid_sgid = c.restrict_suid_sgid;
    info.root_directory.clone_from(&c.root_directory);
    info.root_image.clone_from(&c.root_image);
    info.umask = c.umask;

    info.system_call_architectures = c
        .syscall_archs
        .iter()
        .filter_map(|a| seccomp_arch_to_string(*a))
        .map(Into::into)
        .collect();
    info.system_call_filter_allow_list = c.syscall_allow_list;
    info.system_call_filter = c
        .syscall_filter
        .iter()
        // In an allow list these are system calls that fail with an error of their own.
        .filter(|(_, num)| !c.syscall_allow_list || **num < 0)
        .filter_map(|(id, _)| seccomp_syscall_resolve_num_arch(SCMP_ARCH_NATIVE, *id))
        .map(Into::into)
        .collect();
}

fn read_cgroup_context(info: &mut SecurityInfo, g: &CGroupContext) {
    info.delegate = g.delegate;
    info.device_policy = Some(g.device_policy.as_str().to_owned());

    let denies_all = |ipv4| {
        g.ip_address_deny
            .iter()
            .any(|i| i.address.is_ipv4() == ipv4 && i.prefixlen == 0)
    };
    info.ip_address_deny_all = denies_all(true) && denies_all(false);

    for i in &g.ip_address_allow {
        if in_addr_is_localhost(i.address) {
            info.ip_address_allow_localhost = true;
        } else {
            info.ip_address_allow_other = true;
        }
    }

    info.ip_filters_custom_ingress = !g.ip_filters_ingress.is_empty();
    info.ip_filters_custom_egress = !g.ip_filters_egress.is_empty();

    info.device_allow = g
        .device_allow
        .iter()
        .map(|a| {
            format!(
                "{}:{}",
                a.path,
                cgroup_device_permissions_to_string(a.permissions)
            )
        })
        .collect();
}

/// The same from the unit itself instead of the bus.
fn get_security_info(m: &Manager, u: UnitIdx, scope: RuntimeScope) -> SecurityInfo {
    let mut info = SecurityInfo::new(scope);
    let unit = &m[u];
    info.id = Some(unit.id.clone());
    info.unit_type = Some(unit.unit_type().as_str().to_owned());
    info.load_state = Some(unit.load_state.as_str().to_owned());
    info.fragment_path.clone_from(&unit.fragment_path);
    info.default_dependencies = unit.default_dependencies;
    if unit.unit_type() == UnitType::Service {
        info.notify_access = Some(unit.service().notify_access.as_str().to_owned());
    }
    if let Some(c) = &unit.exec_context {
        read_exec_context(&mut info, c);
    }
    if let Some(g) = &unit.cgroup_context {
        read_cgroup_context(&mut info, g);
    }
    info
}

fn offline_security_check(
    m: &mut Manager,
    u: UnitIdx,
    policy: Option<&Value>,
    args: &Args,
) -> Result {
    if log_get_max_level() >= LOG_DEBUG {
        let mut f = String::new();
        unit_dump(m, u, &mut f, "\t");
        print!("{f}");
    }

    let info = get_security_info(m, u, args.runtime_scope);
    assess(&info, None, AnalyzeSecurityFlags::empty(), policy, args)
}

/// When a portable image is analyzed, the profile is what provides a good chunk of the
/// security-related settings, but they are obviously not shipped with the image. This allows them
/// to be taken into consideration.
fn add_profile(m: &Manager, prepared: &str, profile: &mut String, scope: RuntimeScope) -> Result {
    let unit_name = path_extract_filename(prepared)?;
    let dropin = format!(
        "{}/{unit_name}.d/profile.conf",
        m.lookup_paths.temporary_dir.as_deref().unwrap_or_default()
    );
    let _ = mkdir_parents(&dropin, 0o755);

    if !is_path(profile) {
        *profile = find_portable_profile(scope, profile, &unit_name)
            .map_err(|e| log_error_errno!(e, "Failed to find portable profile {profile}"))?;
    }

    copy_file(profile, &dropin, OFlag::empty(), 0o644, CopyFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to copy"))?;
    Ok(())
}

fn offline_security_checks_with(
    m: &mut Manager,
    filenames: &[String],
    policy: Option<&Value>,
    args: &Args,
) -> Result {
    let mut profile = args.profile.clone();
    if profile.is_some() {
        // Ensure the temporary directory is in the search path, so that we can add drop-ins.
        let dir = m.lookup_paths.temporary_dir.clone();
        m.lookup_paths.search_path.extend(dir);
    }

    log_debug!("Loading remaining units from the command line...");

    let mut r = Ok(());
    let mut units = Vec::new();
    for filename in filenames {
        log_debug!("Handling {filename}...");

        let prepared = match verify_prepare_filename(filename, &args.instance) {
            Ok(prepared) => prepared,
            Err(e) => {
                log_warning_errno!(e, "Failed to prepare filename {filename}");
                r = r.and(Err(e));
                continue;
            }
        };

        if let Some(profile) = &mut profile {
            add_profile(m, &prepared, profile, args.runtime_scope)?;
            // As upstream, which has one variable for both results.
            r = Ok(());
        }

        match manager_load_startable_unit_or_warn(m, None, Some(&prepared), LOG_ERR) {
            Ok(u) => units.push(u),
            Err(e) => r = r.and(Err(e)),
        }
    }

    for u in units {
        let k = offline_security_check(m, u, policy, args);
        r = r.and(k);
    }
    r
}

fn offline_security_checks(filenames: &[String], policy: Option<&Value>, args: &Args) -> Result {
    if filenames.is_empty() {
        return Ok(());
    }

    let mut flags = ManagerTestRunFlags::MINIMAL
        | ManagerTestRunFlags::ENV_GENERATORS
        | ManagerTestRunFlags::IGNORE_DEPENDENCIES
        | ManagerTestRunFlags::DONT_OPEN_EXECUTOR;
    flags.set(ManagerTestRunFlags::GENERATORS, args.generators);

    verify_set_unit_path(filenames)
        .map_err(|e| log_error_errno!(e, "Failed to set unit load path"))?;

    with_test_manager(args.runtime_scope, flags, args.root.as_deref(), |m| {
        offline_security_checks_with(m, filenames, policy, args)
    })
}

/// All services that are loaded.
fn list_services(bus: &Bus) -> Result<Vec<String>> {
    let reply = bus_call_method(bus, &BUS_SYSTEMD_MGR, "ListUnits", &())
        .map_err(|e| log_error_synthetic!(e.errno(), "Failed to list units: {e}"))?;
    reply
        .enter_container(b'a', Some("(ssssssouso)"))
        .map_err(bus_log_parse_error)?;

    let mut list = Vec::new();
    while let Some(info) = bus_parse_unit_info(&reply).map_err(bus_log_parse_error)? {
        if info.id.ends_with(".service") {
            list.push(info.id);
        }
    }
    list.sort();
    Ok(list)
}

/// The name of the service that an argument means.
fn mangle_service_name(name: &str, instance: &str) -> Result<String> {
    let mangled = unit_name_mangle(name, UnitNameMangle::empty())
        .map_err(|e| log_error_errno!(e, "Failed to mangle unit name '{name}'"))?;

    if !mangled.ends_with(".service") {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Unit {name} is not a service unit, refusing."
        ));
    }

    if unit_name_is_valid(&mangled, UnitNameFlags::TEMPLATE) {
        return unit_name_replace_instance(&mangled, instance)
            .map_err(|_e| log_error_synthetic!(Errno::ENOMEM, "Out of memory."));
    }
    Ok(mangled)
}

fn analyze_security(bus: &Bus, units: &[String], policy: Option<&Value>, args: &Args) -> Result {
    let mut flags = AnalyzeSecurityFlags::empty();
    let mut overview_table =
        (units.len() != 1).then(|| Table::new(&["unit", "exposure", "predicate", "happy"]));
    let mut ret = Ok(());

    if units.is_empty() {
        flags = AnalyzeSecurityFlags::all();
        for name in list_services(bus)? {
            let r = analyze_security_one(bus, &name, overview_table.as_mut(), flags, policy, args);
            ret = ret.and(r);
        }
    } else {
        for (i, unit) in units.iter().enumerate() {
            if i > 0 {
                println!();
                let _ = sd_basic::stdio::stdout().flush();
            }
            let name = mangle_service_name(unit, &args.instance)?;
            let r = analyze_security_one(bus, &name, overview_table.as_mut(), flags, policy, args);
            ret = ret.and(r);
        }
    }

    if let Some(mut table) = overview_table {
        if !flags.contains(AnalyzeSecurityFlags::SHORT) {
            println!();
            let _ = sd_basic::stdio::stdout().flush();
        }
        table.print_with_pager(args.json_format_flags, args.pager_flags, true)?;
    }
    ret
}

fn load_policy(args: &Args) -> Result<Option<Value>> {
    if let Some(path) = &args.security_policy {
        let failed =
            |e, line, column| log_error_errno!(e, "Failed to parse '{path}' at {line}:{column}");
        let mut f = File::open(path).map_err(|e| failed(errno_of(&e), 0, 0))?;
        return parse_file(&mut f, Some(path), ParseFlags::MUST_BE_OBJECT)
            .map(Some)
            .map_err(|e| failed(e.errno, e.line, e.column));
    }

    let dirs = conf_paths("systemd");
    let (mut f, pp) = match search_and_fopen("systemd-analyze-security.policy", None, &dirs) {
        Ok(found) => found,
        Err(Errno::ENOENT) => return Ok(None),
        Err(e) => return Err(e),
    };
    parse_file(&mut f, Some(&pp), ParseFlags::MUST_BE_OBJECT)
        .map(Some)
        .map_err(|e| {
            log_error_errno!(
                e.errno,
                "[{pp}:{}:{}] Failed to parse JSON policy",
                e.line,
                e.column
            )
        })
}

pub fn verb_security(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let bus = if args.offline {
        None
    } else {
        Some(acquire_bus(args)?)
    };

    pager_open(args.pager_flags);

    let policy = load_policy(args)?;
    let units = argv.get(1..).unwrap_or_default();
    match &bus {
        Some(bus) => analyze_security(bus, units, policy.as_ref(), args)?,
        None => offline_security_checks(units, policy.as_ref(), args)?,
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_sound() {
        for a in SECURITY_ASSESSOR_TABLE {
            assert!(a.range > 0 && a.weight > 0, "{}", a.id);
            // Both have to be there for assessors that never describe the result themselves.
            if matches!(
                a.assess,
                Assess::Bool(..) | Assess::Capabilities(_) | Assess::Namespaces(_)
            ) {
                assert!(a.description_good.is_some(), "{}", a.id);
                assert!(a.description_bad.is_some(), "{}", a.id);
            }
            if let Assess::SystemCallFilter(name) = a.assess {
                assert!(a.id.ends_with(name), "{}", a.id);
                assert!(syscall_filter_set_find(name).is_some(), "{name}");
            }
        }
    }

    #[test]
    fn privileges_depend_on_the_scope() {
        let mut info = SecurityInfo::new(RuntimeScope::System);
        assert!(info.runs_privileged());
        info.dynamic_user = true;
        assert!(!info.runs_privileged());
        info.user = Some("root".into());
        assert!(info.runs_privileged());
        assert_eq!(assess_user(&info), (10, None));
        info.runtime_scope = RuntimeScope::User;
        assert!(!info.runs_privileged());
        assert_eq!(assess_user(&info).0, 0);
    }

    #[test]
    fn policy_overrides_what_makes_sense() {
        let policy = serde_like(
            r#"{ "PrivateTmp" : { "weight" : 7, "range" : "x", "description_bad" : "Bad" }, "PrivateUsers" : 3 }"#,
        );
        let find = |field| {
            SECURITY_ASSESSOR_TABLE
                .iter()
                .find(|a| a.json_field == field)
                .unwrap()
        };
        let a = find("PrivateTmp");
        assert_eq!(a.number(Some(&policy), "weight", a.weight), 7);
        assert_eq!(a.number(Some(&policy), "range", a.range), a.range);
        assert_eq!(
            a.description(Some(&policy), "description_bad", a.description_bad),
            Some("Bad")
        );
        let a = find("PrivateUsers");
        assert_eq!(a.number(Some(&policy), "weight", a.weight), a.weight);
    }

    fn serde_like(text: &str) -> Value {
        sd_varlink::json::parse(text, ParseFlags::empty()).unwrap()
    }
}
