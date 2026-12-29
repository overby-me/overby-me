//! `src/nspawn/nspawn-settings.c`: .nspawn files.

use std::fs::File;

use indexmap::IndexSet;
use nix::fcntl::OFlag;
use sd_basic::capability_util::{CapabilityQuintet, capability_from_name};
use sd_basic::conf_parser::{
    ConfigParseFlags, ConfigParseStringFlags, ParseContext, config_item_perf_lookup, config_parse,
    config_parse_enum, config_parse_id128, config_parse_ifname, config_parse_path,
    config_parse_personality, config_parse_rlimit, config_parse_signal, config_parse_string,
    config_parse_strv, config_parse_tristate, config_parse_unsigned,
};
use sd_basic::cpu_set_util::{CpuSet, config_parse_cpu_set};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::id128::Id128;
use sd_basic::log::LOG_WARNING;
use sd_basic::namespace_util::userns_shift_range_valid;
use sd_basic::parse_helpers::parse_address_families;
use sd_basic::parse_util::{
    UserShell, parse_boolean, parse_oom_score_adjust, parse_user_shell, safe_atou,
};
use sd_basic::process_util::PERSONALITY_INVALID;
use sd_basic::rlimit_util::RLIMIT_MAX;
use sd_basic::seccomp_bpf::SeccompFilter;
use sd_basic::socket_util::ifname_valid;
use sd_basic::time::Usec;
use sd_basic::user_util::{
    GID_INVALID, UID_INVALID, ValidUserFlags, parse_uid, valid_user_group_name,
};
use sd_basic::volatile_util::VolatileMode;
use sd_basic::{Errno, Result, conf_log, conf_log_errno, conf_log_errno_field, string_table};
use sd_shared::dns_domain::dns_name_is_valid;

use crate::nspawn_expose_ports::{ExposePort, expose_port_parse};
use crate::nspawn_mount::{
    CustomMount, bind_mount_parse, inaccessible_mount_parse, overlay_mount_parse, pivot_root_parse,
    tmpfs_mount_parse,
};
use crate::nspawn_network::{
    InterfacePair, interface_pair_parse, ipvlan_pair_parse, macvlan_pair_parse, veth_extra_parse,
};

/// How many users a container gets unless told otherwise.
pub const DEFAULT_UID_RANGE: libc::uid_t = 0x10000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartMode {
    /// The parameters are the command line of process 1.
    Pid1,
    /// They are that of process 2, below a stub init process.
    Pid2,
    /// Search for an init system, and pass the parameters as arguments.
    Boot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserNamespaceMode {
    No,
    Fixed,
    Pick,
    Managed,
}

string_table! {
    /// "yes" is `Auto` as well, which is not documented to avoid confusion.
    pub enum UserNamespaceOwnership {
        /// Do not change it.
        Off = "off",
        /// Recursively, to the target range.
        Chown = "chown",
        /// Map 0x00000000…0x0000FFFF to the target range.
        Map = "map",
        /// Map 0x7FFE0000…0x7FFEFFFF to the target range.
        Foreign = "foreign",
        Auto = "auto",
    }
}

string_table! {
    pub enum ResolvConfMode {
        Off = "off",
        CopyHost = "copy-host",
        CopyStatic = "copy-static",
        CopyUplink = "copy-uplink",
        CopyStub = "copy-stub",
        ReplaceHost = "replace-host",
        ReplaceStatic = "replace-static",
        ReplaceUplink = "replace-uplink",
        ReplaceStub = "replace-stub",
        BindHost = "bind-host",
        BindStatic = "bind-static",
        BindUplink = "bind-uplink",
        BindStub = "bind-stub",
        Delete = "delete",
        Auto = "auto",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkJournal {
    No,
    Auto,
    Host,
    Guest,
}

string_table! {
    pub enum TimezoneMode {
        Off = "off",
        Copy = "copy",
        Bind = "bind",
        Symlink = "symlink",
        Delete = "delete",
        Auto = "auto",
    }
}

string_table! {
    pub enum ConsoleMode {
        Autopipe = "autopipe",
        Interactive = "interactive",
        ReadOnly = "read-only",
        Passive = "passive",
        Pipe = "pipe",
    }
}

pub fn resolv_conf_mode_from_string(s: &str) -> Option<ResolvConfMode> {
    ResolvConfMode::from_string_with_boolean(s, ResolvConfMode::Auto)
}

pub fn timezone_mode_from_string(s: &str) -> Option<TimezoneMode> {
    TimezoneMode::from_string_with_boolean(s, TimezoneMode::Auto)
}

pub fn user_namespace_ownership_from_string(s: &str) -> Option<UserNamespaceOwnership> {
    UserNamespaceOwnership::from_string_with_boolean(s, UserNamespaceOwnership::Auto)
}

const RLIMIT_SHIFT: usize = 35;

bitflags::bitflags! {
    /// What was set on the command line and is not to be overridden by settings files.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct SettingsMask: u64 {
        const START_MODE = 1 << 0;
        const ENVIRONMENT = 1 << 1;
        const USER = 1 << 2;
        const CAPABILITY = 1 << 3;
        const KILL_SIGNAL = 1 << 4;
        const PERSONALITY = 1 << 5;
        const MACHINE_ID = 1 << 6;
        const NETWORK = 1 << 7;
        const EXPOSE_PORTS = 1 << 8;
        const READ_ONLY = 1 << 9;
        const VOLATILE_MODE = 1 << 10;
        const CUSTOM_MOUNTS = 1 << 11;
        const WORKING_DIRECTORY = 1 << 12;
        const USERNS = 1 << 13;
        const NOTIFY_READY = 1 << 14;
        const PIVOT_ROOT = 1 << 15;
        const SYSCALL_FILTER = 1 << 16;
        const HOSTNAME = 1 << 17;
        const NO_NEW_PRIVILEGES = 1 << 18;
        const OOM_SCORE_ADJUST = 1 << 19;
        const CPU_AFFINITY = 1 << 20;
        const RESOLV_CONF = 1 << 21;
        const LINK_JOURNAL = 1 << 22;
        const TIMEZONE = 1 << 23;
        const EPHEMERAL = 1 << 24;
        const SLICE = 1 << 25;
        const DIRECTORY = 1 << 26;
        const USE_CGNS = 1 << 27;
        const CLONE_NS_FLAGS = 1 << 28;
        const CONSOLE_MODE = 1 << 29;
        const CREDENTIALS = 1 << 30;
        const BIND_USER = 1 << 31;
        const BIND_USER_SHELL = 1 << 32;
        const SUPPRESS_SYNC = 1 << 33;
        const RESTRICT_ADDRESS_FAMILIES = 1 << 34;
        /// One bit per resource limit, see [`SettingsMask::rlimit`].
        const RLIMITS = ((1 << RLIMIT_MAX) - 1) << RLIMIT_SHIFT;
    }
}

impl SettingsMask {
    pub fn rlimit(resource: usize) -> Self {
        Self::from_bits_retain(1 << (RLIMIT_SHIFT + resource))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceNode {
    pub path: String,
    pub major: u32,
    pub minor: u32,
    /// Including the type.
    pub mode: libc::mode_t,
    pub uid: libc::uid_t,
    pub gid: libc::gid_t,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OciHook {
    pub path: String,
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub timeout: Usec,
}

#[derive(Default)]
pub struct Settings {
    // [Exec]
    pub start_mode: Option<StartMode>,
    pub ephemeral: Option<bool>,
    pub parameters: Vec<String>,
    pub environment: Vec<String>,
    pub user: Option<String>,
    pub capability: u64,
    pub drop_capability: u64,
    pub ambient_capability: u64,
    /// 0 if not set.
    pub kill_signal: i32,
    pub personality: u64,
    pub machine_id: Id128,
    pub working_directory: Option<String>,
    pub pivot_root_new: Option<String>,
    pub pivot_root_old: Option<String>,
    pub userns_mode: Option<UserNamespaceMode>,
    pub uid_shift: libc::uid_t,
    pub uid_range: libc::uid_t,
    pub delegate_container_ranges: u32,
    pub notify_ready: Option<bool>,
    pub syscall_allow_list: Vec<String>,
    pub syscall_deny_list: Vec<String>,
    pub rlimit: [Option<libc::rlimit>; RLIMIT_MAX],
    pub hostname: Option<String>,
    pub no_new_privileges: Option<bool>,
    pub oom_score_adjust: Option<i32>,
    pub cpu_set: CpuSet,
    pub resolv_conf: Option<ResolvConfMode>,
    pub link_journal: Option<LinkJournal>,
    pub link_journal_try: bool,
    pub timezone: Option<TimezoneMode>,
    pub suppress_sync: Option<bool>,
    /// `None` if the setting was not used.
    pub restrict_address_families: Option<IndexSet<i32>>,
    pub restrict_address_families_is_allowlist: bool,

    // [Files]
    pub read_only: Option<bool>,
    pub volatile_mode: Option<VolatileMode>,
    pub custom_mounts: Vec<CustomMount>,
    pub userns_ownership: Option<UserNamespaceOwnership>,
    pub bind_user: Vec<String>,
    pub bind_user_shell: Option<String>,
    pub bind_user_shell_copy: bool,
    pub bind_user_shell_set: bool,

    // [Network]
    pub private_network: Option<bool>,
    pub network_veth: Option<bool>,
    pub network_bridge: Option<String>,
    pub network_zone: Option<String>,
    pub network_interfaces: Vec<InterfacePair>,
    pub network_macvlan: Vec<InterfacePair>,
    pub network_ipvlan: Vec<InterfacePair>,
    pub network_veth_extra: Vec<InterfacePair>,
    pub expose_ports: Vec<ExposePort>,

    // Specific to OCI
    pub bundle: Option<String>,
    pub root: Option<String>,
    pub oci_hooks_prestart: Vec<OciHook>,
    pub oci_hooks_poststart: Vec<OciHook>,
    pub oci_hooks_poststop: Vec<OciHook>,
    pub slice: Option<String>,
    pub properties: Option<sd_bus::Message>,
    pub full_capabilities: CapabilityQuintet,
    pub uid: libc::uid_t,
    pub gid: libc::gid_t,
    pub supplementary_gids: Vec<libc::gid_t>,
    pub console_width: u32,
    pub console_height: u32,
    pub console_mode: Option<ConsoleMode>,
    pub extra_nodes: Vec<DeviceNode>,
    pub clone_ns_flags: Option<i32>,
    pub network_namespace_path: Option<String>,
    pub use_cgns: Option<bool>,
    pub sysctl: Vec<String>,
    pub seccomp: Option<SeccompFilter>,
}

impl Settings {
    pub fn new() -> Self {
        Self {
            personality: PERSONALITY_INVALID,
            uid_shift: UID_INVALID,
            uid_range: UID_INVALID,
            uid: UID_INVALID,
            gid: GID_INVALID,
            console_width: u32::MAX,
            console_height: u32::MAX,
            ..Self::default()
        }
    }
}

sd_basic::config_items! {
    fn nspawn_gperf_lookup(s: &mut Settings) {
        "Exec.Boot": config_parse_boot;
        "Exec.Ephemeral": config_parse_tristate => s.ephemeral;
        "Exec.ProcessTwo": config_parse_pid2;
        "Exec.Parameters": config_parse_strv => s.parameters;
        "Exec.Environment": config_parse_strv => s.environment;
        "Exec.User": config_parse_string, ConfigParseStringFlags::SAFE.bits() => s.user;
        "Exec.Capability": config_parse_capability => s.capability;
        "Exec.AmbientCapability": config_parse_capability => s.ambient_capability;
        "Exec.DropCapability": config_parse_capability => s.drop_capability;
        "Exec.KillSignal": config_parse_signal => s.kill_signal;
        "Exec.Personality": config_parse_personality => s.personality;
        "Exec.MachineID": config_parse_id128 => s.machine_id;
        "Exec.WorkingDirectory": config_parse_path => s.working_directory;
        "Exec.PivotRoot": config_parse_pivot_root;
        "Exec.PrivateUsers": config_parse_private_users;
        "Exec.PrivateUsersDelegate": config_parse_unsigned => s.delegate_container_ranges;
        "Exec.NotifyReady": config_parse_tristate => s.notify_ready;
        "Exec.SystemCallFilter": config_parse_syscall_filter;
        "Exec.LimitCPU": config_parse_rlimit, libc::RLIMIT_CPU as i32 => s.rlimit;
        "Exec.LimitFSIZE": config_parse_rlimit, libc::RLIMIT_FSIZE as i32 => s.rlimit;
        "Exec.LimitDATA": config_parse_rlimit, libc::RLIMIT_DATA as i32 => s.rlimit;
        "Exec.LimitSTACK": config_parse_rlimit, libc::RLIMIT_STACK as i32 => s.rlimit;
        "Exec.LimitCORE": config_parse_rlimit, libc::RLIMIT_CORE as i32 => s.rlimit;
        "Exec.LimitRSS": config_parse_rlimit, libc::RLIMIT_RSS as i32 => s.rlimit;
        "Exec.LimitNOFILE": config_parse_rlimit, libc::RLIMIT_NOFILE as i32 => s.rlimit;
        "Exec.LimitAS": config_parse_rlimit, libc::RLIMIT_AS as i32 => s.rlimit;
        "Exec.LimitNPROC": config_parse_rlimit, libc::RLIMIT_NPROC as i32 => s.rlimit;
        "Exec.LimitMEMLOCK": config_parse_rlimit, libc::RLIMIT_MEMLOCK as i32 => s.rlimit;
        "Exec.LimitLOCKS": config_parse_rlimit, libc::RLIMIT_LOCKS as i32 => s.rlimit;
        "Exec.LimitSIGPENDING": config_parse_rlimit, libc::RLIMIT_SIGPENDING as i32 => s.rlimit;
        "Exec.LimitMSGQUEUE": config_parse_rlimit, libc::RLIMIT_MSGQUEUE as i32 => s.rlimit;
        "Exec.LimitNICE": config_parse_rlimit, libc::RLIMIT_NICE as i32 => s.rlimit;
        "Exec.LimitRTPRIO": config_parse_rlimit, libc::RLIMIT_RTPRIO as i32 => s.rlimit;
        "Exec.LimitRTTIME": config_parse_rlimit, libc::RLIMIT_RTTIME as i32 => s.rlimit;
        "Exec.Hostname": config_parse_hostname => s.hostname;
        "Exec.NoNewPrivileges": config_parse_tristate => s.no_new_privileges;
        "Exec.OOMScoreAdjust": config_parse_oom_score_adjust => s.oom_score_adjust;
        "Exec.CPUAffinity": |c, s| Ok(config_parse_cpu_set(c, c.lvalue, c.rvalue, &mut s.cpu_set));
        "Exec.ResolvConf": |c, s| config_parse_enum(c, &mut s.resolv_conf, |v| resolv_conf_mode_from_string(v).map(Some));
        "Exec.LinkJournal": config_parse_link_journal;
        "Exec.Timezone": |c, s| config_parse_enum(c, &mut s.timezone, |v| timezone_mode_from_string(v).map(Some));
        "Exec.SuppressSync": config_parse_tristate => s.suppress_sync;
        "Exec.RestrictAddressFamilies": config_parse_restrict_address_families;
        "Files.ReadOnly": config_parse_tristate => s.read_only;
        "Files.Volatile": |c, s| config_parse_enum(c, &mut s.volatile_mode, |v| VolatileMode::parse(v).map(Some));
        "Files.Bind": config_parse_bind, 0;
        "Files.BindReadOnly": config_parse_bind, 1;
        "Files.TemporaryFileSystem": config_parse_tmpfs;
        "Files.Inaccessible": config_parse_inaccessible;
        "Files.Overlay": config_parse_overlay, 0;
        "Files.OverlayReadOnly": config_parse_overlay, 1;
        "Files.PrivateUsersChown": config_parse_userns_chown => s.userns_ownership;
        "Files.PrivateUsersOwnership": |c, s| config_parse_enum(
            c, &mut s.userns_ownership, |v| user_namespace_ownership_from_string(v).map(Some));
        "Files.BindUser": config_parse_bind_user => s.bind_user;
        "Files.BindUserShell": config_parse_bind_user_shell;
        "Network.Private": config_parse_tristate => s.private_network;
        "Network.NamespacePath": config_parse_path => s.network_namespace_path;
        "Network.Interface": |c, s| interface_pair_parse(&mut s.network_interfaces, c.rvalue).map(|()| true);
        "Network.MACVLAN": |c, s| macvlan_pair_parse(&mut s.network_macvlan, c.rvalue).map(|()| true);
        "Network.IPVLAN": |c, s| ipvlan_pair_parse(&mut s.network_ipvlan, c.rvalue).map(|()| true);
        "Network.VirtualEthernet": config_parse_tristate => s.network_veth;
        "Network.VirtualEthernetExtra": config_parse_veth_extra;
        "Network.Bridge": config_parse_ifname => s.network_bridge;
        "Network.Zone": config_parse_network_zone;
        "Network.Port": config_parse_expose_port;
    }
}

pub fn settings_load(f: File, path: &str) -> Result<Settings> {
    let mut s = Settings::new();

    config_parse(
        None,
        path,
        Some(f),
        Some(&["Exec", "Network", "Files"]),
        &config_item_perf_lookup(nspawn_gperf_lookup),
        ConfigParseFlags::WARN,
        &mut s,
    )?;

    // Either both of them are set or neither.
    if let (Some(mode), None) = (s.userns_mode, s.userns_ownership) {
        s.userns_ownership = Some(match mode {
            UserNamespaceMode::Pick | UserNamespaceMode::Managed => UserNamespaceOwnership::Auto,
            _ => UserNamespaceOwnership::Off,
        });
    }
    if s.userns_ownership.is_some() && s.userns_mode.is_none() {
        s.userns_mode = Some(UserNamespaceMode::No);
    }

    Ok(s)
}

/// Opens a settings file the way fopen(path, "re") does.
pub fn settings_open(path: &str) -> Result<File> {
    nix::fcntl::open(
        path,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .map(File::from)
}

/// Whether there shall be a private network namespace.
pub fn settings_private_network(s: &Settings) -> bool {
    s.private_network == Some(true)
        || settings_network_veth(s)
        || !s.network_interfaces.is_empty()
        || !s.network_macvlan.is_empty()
        || !s.network_ipvlan.is_empty()
        || !s.network_veth_extra.is_empty()
}

pub fn settings_network_veth(s: &Settings) -> bool {
    s.network_veth == Some(true) || s.network_bridge.is_some() || s.network_zone.is_some()
}

/// Whether there is any setting about the network, even one that turns private networking off.
pub fn settings_network_configured(s: &Settings) -> bool {
    s.private_network.is_some()
        || s.network_veth.is_some()
        || settings_private_network(s)
        || s.network_namespace_path.is_some()
}

/// The message with unit properties that settings can add to.
pub fn settings_allocate_properties(s: &mut Settings) -> &mut sd_bus::Message {
    s.properties
        .get_or_insert_with(|| sd_bus::Message::new(sd_bus::MessageType::MethodCall))
}

fn config_parse_expose_port(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    match expose_port_parse(&mut s.expose_ports, c.rvalue) {
        Ok(()) => return Ok(true),
        Err(Errno::EEXIST) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::EEXIST,
                "Duplicate port specification, ignoring: {}",
                c.rvalue
            );
        }
        Err(e) => {
            conf_log_errno!(c, LOG_WARNING, e, "Failed to parse host port {}", c.rvalue);
        }
    }
    Ok(false)
}

fn config_parse_capability(c: &ParseContext<'_>, result: &mut u64) -> Result<bool> {
    let mut u = 0;
    let mut p = Some(c.rvalue);
    loop {
        let word = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => word,
            Ok(None) => break,
            Err(e) => {
                let rest = p.unwrap_or_default();
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to extract capability string, ignoring: {rest}"
                );
                return Ok(false);
            }
        };
        if word == "all" {
            u = u64::MAX;
        } else {
            match capability_from_name(&word) {
                Ok(cap) => u |= 1 << cap,
                Err(e) => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        e,
                        "Failed to parse capability, ignoring: {word}"
                    );
                }
            }
        }
    }
    *result |= u;
    Ok(true)
}

/// Warns that `what` is not valid.
fn invalid(c: &ParseContext<'_>, r: Result, what: &str, suffix: &str) -> Result<bool> {
    Ok(match r {
        Ok(()) => true,
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Invalid {what} specification {}{suffix}",
                c.rvalue
            );
            false
        }
    })
}

fn config_parse_pivot_root(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    let r = pivot_root_parse(c.rvalue).map(|(new, old)| {
        s.pivot_root_new = Some(new);
        s.pivot_root_old = old;
    });
    invalid(c, r, "pivot root mount", "")
}

fn config_parse_bind(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    invalid(
        c,
        bind_mount_parse(&mut s.custom_mounts, c.rvalue, c.ltype != 0),
        "bind mount",
        "",
    )
}

fn config_parse_tmpfs(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    invalid(
        c,
        tmpfs_mount_parse(&mut s.custom_mounts, c.rvalue),
        "temporary file system",
        "",
    )
}

fn config_parse_inaccessible(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    invalid(
        c,
        inaccessible_mount_parse(&mut s.custom_mounts, c.rvalue),
        "inaccessible file system",
        "",
    )
}

fn config_parse_overlay(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    let r = overlay_mount_parse(&mut s.custom_mounts, c.rvalue, c.ltype != 0);
    invalid(c, r, "overlay file system", ", ignoring")
}

fn config_parse_veth_extra(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    invalid(
        c,
        veth_extra_parse(&mut s.network_veth_extra, c.rvalue),
        "extra virtual Ethernet link",
        "",
    )
}

fn config_parse_network_zone(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    let j = format!("vz-{}", c.rvalue);
    if !ifname_valid(&j) {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid network zone name, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    s.network_zone = Some(j);
    Ok(true)
}

/// Boot= and ProcessTwo=, which set `mode` if true and exclude each other.
fn parse_start_mode(
    c: &ParseContext<'_>,
    s: &mut Settings,
    mode: StartMode,
    other: StartMode,
) -> Result<bool> {
    let b = match parse_boolean(c.rvalue) {
        Ok(b) => b,
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {}= parameter {}, ignoring",
                c.lvalue,
                c.rvalue
            );
            return Ok(false);
        }
    };
    if s.start_mode == Some(if b { other } else { mode }) {
        conf_log!(
            c,
            LOG_WARNING,
            "Conflicting Boot= or ProcessTwo= setting found. Ignoring."
        );
        return Ok(false);
    }
    if b {
        s.start_mode = Some(mode);
    } else if s.start_mode.is_none() {
        s.start_mode = Some(StartMode::Pid1);
    }
    Ok(true)
}

fn config_parse_boot(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    parse_start_mode(c, s, StartMode::Boot, StartMode::Pid2)
}

fn config_parse_pid2(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    parse_start_mode(c, s, StartMode::Pid2, StartMode::Boot)
}

fn config_parse_private_users(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    use UserNamespaceMode as U;
    (s.userns_mode, s.uid_shift, s.uid_range) = match (parse_boolean(c.rvalue), c.rvalue) {
        (Ok(false), _) => (Some(U::No), UID_INVALID, DEFAULT_UID_RANGE),
        // The range is that of the owner of the root directory.
        (Ok(true), _) => (Some(U::Fixed), UID_INVALID, DEFAULT_UID_RANGE),
        (_, "pick") => (Some(U::Pick), UID_INVALID, DEFAULT_UID_RANGE),
        (_, "identity") => (Some(U::Fixed), 0, DEFAULT_UID_RANGE),
        (_, "managed") => (Some(U::Managed), UID_INVALID, DEFAULT_UID_RANGE),
        (_, rvalue) => {
            let (shift, rn) = match rvalue.split_once(':') {
                Some((shift, range)) => match safe_atou(range) {
                    Ok(rn) => (shift, rn),
                    Err(e) => {
                        conf_log_errno_field!(
                            c,
                            LOG_WARNING,
                            e,
                            "UID/GID range invalid, ignoring: {range}"
                        );
                        return Ok(false);
                    }
                },
                None => (rvalue, DEFAULT_UID_RANGE),
            };
            let sh = match parse_uid(shift) {
                Ok(v) => v,
                Err(e) => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        e,
                        "UID/GID shift invalid, ignoring: {rvalue}"
                    );
                    return Ok(false);
                }
            };
            if !userns_shift_range_valid(sh, rn) {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "UID/GID shift and range combination invalid, ignoring: {rvalue}"
                );
                return Ok(false);
            }
            (Some(U::Fixed), sh, rn)
        }
    };
    Ok(true)
}

fn config_parse_syscall_filter(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    let (list, items) = match c.rvalue.strip_prefix('~') {
        Some(items) => (&mut s.syscall_deny_list, items),
        None => (&mut s.syscall_allow_list, c.rvalue),
    };
    let mut p = Some(items);
    loop {
        match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => list.push(word),
            Ok(None) => return Ok(true),
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse SystemCallFilter= parameter {}, ignoring",
                    c.rvalue
                );
                return Ok(false);
            }
        }
    }
}

fn config_parse_hostname(c: &ParseContext<'_>, hostname: &mut Option<String>) -> Result<bool> {
    if c.rvalue.is_empty() {
        *hostname = None;
        return Ok(true);
    }
    if !hostname_is_valid(c.rvalue, ValidHostnameFlags::empty()) {
        conf_log!(
            c,
            LOG_WARNING,
            "Specified invalid hostname, ignoring assignment: {}",
            c.rvalue
        );
        return Ok(false);
    }
    if !dns_name_is_valid(c.rvalue) {
        conf_log!(
            c,
            LOG_WARNING,
            "Specified invalid DNS domain name, ignoring assignment: {}",
            c.rvalue
        );
        return Ok(false);
    }
    *hostname = Some(c.rvalue.to_string());
    Ok(true)
}

fn config_parse_oom_score_adjust(
    c: &ParseContext<'_>,
    oom_score_adjust: &mut Option<i32>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *oom_score_adjust = None;
        return Ok(true);
    }
    match parse_oom_score_adjust(c.rvalue) {
        Ok(oa) => {
            *oom_score_adjust = Some(oa);
            return Ok(true);
        }
        Err(Errno::ERANGE) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::ERANGE,
                "OOM score adjust value out of range, ignoring: {}",
                c.rvalue
            );
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse the OOM score adjust value, ignoring: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}

/// The mode, and whether to go on quietly if that is not possible.
pub fn parse_link_journal(s: &str) -> Result<(LinkJournal, bool)> {
    Ok(match s {
        "auto" => (LinkJournal::Auto, false),
        "guest" => (LinkJournal::Guest, false),
        "host" => (LinkJournal::Host, false),
        "try-guest" => (LinkJournal::Guest, true),
        "try-host" => (LinkJournal::Host, true),
        _ => (
            if parse_boolean(s)? {
                LinkJournal::Auto
            } else {
                LinkJournal::No
            },
            false,
        ),
    })
}

fn config_parse_link_journal(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    match parse_link_journal(c.rvalue) {
        Ok((mode, try_)) => {
            s.link_journal = Some(mode);
            s.link_journal_try = try_;
            Ok(true)
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse link journal mode, ignoring: {}",
                c.rvalue
            );
            Ok(false)
        }
    }
}

/// PrivateUsersChown=, which PrivateUsersOwnership= has replaced.
fn config_parse_userns_chown(
    c: &ParseContext<'_>,
    ownership: &mut Option<UserNamespaceOwnership>,
) -> Result<bool> {
    match parse_boolean(c.rvalue) {
        Ok(b) => {
            *ownership = Some(if b {
                UserNamespaceOwnership::Chown
            } else {
                UserNamespaceOwnership::Off
            });
            Ok(true)
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse user namespace ownership mode, ignoring: {}",
                c.rvalue
            );
            Ok(false)
        }
    }
}

fn config_parse_bind_user(c: &ParseContext<'_>, bind_user: &mut Vec<String>) -> Result<bool> {
    if c.rvalue.is_empty() {
        bind_user.clear();
        return Ok(true);
    }
    let mut p = Some(c.rvalue);
    loop {
        match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(None) => return Ok(true),
            Ok(Some(word)) if valid_user_group_name(&word, ValidUserFlags::empty()) => {
                bind_user.push(word)
            }
            Ok(Some(word)) => {
                conf_log!(c, LOG_WARNING, "User name '{word}' not valid, ignoring.");
                return Ok(false);
            }
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse BindUser= list, ignoring: {}",
                    c.rvalue
                );
                return Ok(false);
            }
        }
    }
}

fn config_parse_bind_user_shell(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    (
        s.bind_user_shell,
        s.bind_user_shell_copy,
        s.bind_user_shell_set,
    ) = if c.rvalue.is_empty() {
        (None, false, false)
    } else {
        match parse_user_shell(c.rvalue) {
            Ok(UserShell::Path(sh)) => (Some(sh), false, true),
            Ok(UserShell::Copy(copy)) => (None, copy, true),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse BindUserShell= value, ignoring: {}",
                    c.rvalue
                );
                return Ok(false);
            }
        }
    };
    Ok(true)
}

fn config_parse_restrict_address_families(c: &ParseContext<'_>, s: &mut Settings) -> Result<bool> {
    let families = s.restrict_address_families.get_or_insert_default();
    let r = parse_address_families(
        c.rvalue,
        families,
        &mut s.restrict_address_families_is_allowlist,
    );
    if let Err(e) = r {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            e,
            "Failed to parse address family, ignoring: {}",
            c.rvalue
        );
    }
    Ok(r.is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, Write};

    fn load(text: impl AsRef<[u8]>) -> Settings {
        let fd =
            nix::sys::memfd::memfd_create("settings", nix::sys::memfd::MFdFlags::empty()).unwrap();
        // Otherwise there are warnings about its permissions.
        nix::sys::stat::fchmod(&fd, nix::sys::stat::Mode::S_IRUSR).unwrap();
        let mut f = File::from(fd);
        f.write_all(text.as_ref()).unwrap();
        f.rewind().unwrap();
        settings_load(f, "test.nspawn").unwrap_or_default()
    }

    /// test-nspawn-tables.c
    #[test]
    fn tables_are_complete() {
        for m in ResolvConfMode::ALL {
            assert_eq!(resolv_conf_mode_from_string(m.as_str()), Some(*m));
        }
        for m in TimezoneMode::ALL {
            assert_eq!(timezone_mode_from_string(m.as_str()), Some(*m));
        }
        assert_eq!(
            resolv_conf_mode_from_string("yes"),
            Some(ResolvConfMode::Auto)
        );
        assert_eq!(timezone_mode_from_string("no"), Some(TimezoneMode::Off));
        assert_eq!(
            user_namespace_ownership_from_string("no"),
            Some(UserNamespaceOwnership::Off)
        );
        assert_eq!(
            ConsoleMode::from_string("read-only"),
            Some(ConsoleMode::ReadOnly)
        );
    }

    #[test]
    fn users_of_the_container() {
        let s = load("[Exec]\nPrivateUsers=pick\n");
        assert_eq!(s.userns_mode, Some(UserNamespaceMode::Pick));
        assert_eq!(s.userns_ownership, Some(UserNamespaceOwnership::Auto));
        assert_eq!((s.uid_shift, s.uid_range), (UID_INVALID, 0x10000));

        let s = load("[Exec]\nPrivateUsers=131072:65536\n[Files]\nPrivateUsersChown=yes\n");
        assert_eq!(s.userns_mode, Some(UserNamespaceMode::Fixed));
        assert_eq!(s.userns_ownership, Some(UserNamespaceOwnership::Chown));
        assert_eq!((s.uid_shift, s.uid_range), (131072, 65536));

        let s = load("[Files]\nPrivateUsersOwnership=map\n");
        assert_eq!(s.userns_mode, Some(UserNamespaceMode::No));

        let s = load("[Exec]\nPrivateUsers=1:4294967295\n");
        assert_eq!((s.userns_mode, s.userns_ownership), (None, None));
    }

    #[test]
    fn boot_and_process_two_exclude_each_other() {
        assert_eq!(
            load("[Exec]\nBoot=yes\nProcessTwo=yes\n").start_mode,
            Some(StartMode::Boot)
        );
        assert_eq!(
            load("[Exec]\nProcessTwo=yes\nBoot=no\n").start_mode,
            Some(StartMode::Pid2)
        );
        assert_eq!(
            load("[Exec]\nProcessTwo=yes\nProcessTwo=no\n").start_mode,
            Some(StartMode::Pid2)
        );
        assert_eq!(load("[Exec]\nBoot=no\n").start_mode, Some(StartMode::Pid1));
    }

    #[test]
    fn lists_and_limits() {
        let s = load(
            "[Exec]\nSystemCallFilter=@known ~foo\nSystemCallFilter=~quotactl swapon\nLimitNOFILE=1024:4096\n\
             Capability=CAP_CHOWN cap_kill bogus\nLinkJournal=try-guest\nOOMScoreAdjust=3000\nHostname=fish\n\
             [Network]\nVirtualEthernetExtra=a:b\nZone=x\nInterface=foo\n",
        );
        assert_eq!(s.syscall_allow_list, ["@known", "~foo"]);
        assert_eq!(s.syscall_deny_list, ["quotactl", "swapon"]);
        let limit = s.rlimit[libc::RLIMIT_NOFILE as usize].unwrap();
        assert_eq!((limit.rlim_cur, limit.rlim_max), (1024, 4096));
        assert_eq!(s.capability, 1 | 1 << 5);
        assert_eq!(
            (s.link_journal, s.link_journal_try),
            (Some(LinkJournal::Guest), true)
        );
        assert_eq!(s.oom_score_adjust, None);
        assert_eq!(s.hostname.as_deref(), Some("fish"));
        assert_eq!(s.network_zone.as_deref(), Some("vz-x"));
        assert!(
            settings_private_network(&s)
                && settings_network_veth(&s)
                && settings_network_configured(&s)
        );
        assert!(!settings_network_configured(&Settings::new()));
        assert!(settings_network_configured(&load(
            "[Network]\nPrivate=no\n"
        )));
        assert!(!settings_private_network(&load("[Network]\nPrivate=no\n")));
    }

    #[test]
    #[ignore = "needs $FUZZ_CORPUS"]
    fn fuzz_nspawn_settings() {
        sd_basic::log::fuzz_setup_logging();
        fuzz_harness::Target::new("fuzz-nspawn-settings").run(|data| {
            load(data);
        });
    }

    /// fuzz-nspawn-settings.c with upstream's files.
    #[test]
    fn fuzzer_input() {
        let files: [&[u8]; 3] = [
            include_bytes!("tests/fuzz-nspawn-settings/basic-config"),
            include_bytes!("tests/fuzz-nspawn-settings/leak-bind-mount"),
            include_bytes!("tests/fuzz-nspawn-settings/oss-fuzz-13691"),
        ];
        for f in files {
            load(f);
        }
    }
}
