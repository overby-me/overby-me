//! `src/shared/bus-unit-util.c`: setting properties of units with the syntax of unit files, and what
//! else clients of the service manager have in common.

use sd_basic::capability_util::capability_set_from_string;
use sd_basic::cgroup_util::{
    CGROUP_LIMIT_MAX, CGROUP_LIMIT_MIN, CGroupIOLimitType, cg_cpu_weight_parse, cg_weight_parse,
};
use sd_basic::condition::{
    ConditionType, assert_type_from_string, assert_type_to_string, condition_type_from_string,
    condition_type_to_string,
};
use sd_basic::constants::DAEMON_RELOAD_TIMEOUT_SEC;
use sd_basic::coredump_util::coredump_filter_mask_from_string;
use sd_basic::cpu_set_util::{CpuSet, cpu_set_to_dbus, parse_cpu_set};
use sd_basic::escape::{UnescapeFlags, cunescape, cunescape_bytes};
use sd_basic::exec_util::{ExecCommandFlags, exec_command_flags_to_strv};
use sd_basic::exit_status::exit_status_from_string;
use sd_basic::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use sd_basic::hexdecoct::{unbase64mem, unhexmem};
use sd_basic::hostname_util::is_localhost;
use sd_basic::in_addr_util::in_addr_prefix_from_string_auto;
use sd_basic::install::{
    InstallChange, InstallChangeType, install_changes_add, install_changes_dump,
};
use sd_basic::ioprio_util::{ioprio_class_from_string, ioprio_parse_priority};
use sd_basic::ip_protocol_list::parse_ip_protocol;
use sd_basic::log::log_level_from_string;
use sd_basic::mountpoint_util::mount_propagation_flag_from_string;
use sd_basic::nsflags::{NAMESPACE_FLAGS_ALL, namespace_flags_from_string};
use sd_basic::numa_util::{Mpol, numa_mask_add_all};
use sd_basic::open_file::open_file_parse;
use sd_basic::parse_helpers::parse_socket_bind_item;
use sd_basic::parse_util::*;
use sd_basic::path_util::{path_is_absolute, path_simplify};
use sd_basic::percent_util::{
    parse_permyriad, parse_permyriad_unbounded, uint32_scale_from_permyriad,
};
use sd_basic::pidref::{PidRef, pidref_is_set};
use sd_basic::process_util::sched_policy_from_string;
use sd_basic::rlimit_util::{rlimit_from_string, rlimit_parse, rlimits_list};
use sd_basic::seccomp_util::seccomp_parse_errno_or_action;
use sd_basic::securebits_util::secure_bits_from_string;
use sd_basic::signal_util::signal_from_string;
use sd_basic::socket_util::ip_tos_from_string;
use sd_basic::string_util::{WHITESPACE, ascii_strcasecmp, split_pair, yes_no};
use sd_basic::strv::{strv_split_colon_pairs, strv_split_full};
use sd_basic::syslog_util::log_facility_unshifted_from_string;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, parse_nsec, parse_sec};
use sd_basic::unit_def::{UnitDependency, UnitType, unit_dbus_path_from_name};
use sd_basic::{
    Errno, Result, log_debug_errno_field, log_error_errno, log_error_errno_field, log_info,
    log_notice, log_notice_errno_field, log_warning,
};
use sd_bus::names::*;
use sd_bus::{Bus, Encode, Message, Variant};
use sd_netlink::firewall_util::nfproto_from_string;
use sd_shared::log_error_synthetic;
use std::cmp::Ordering;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::bus_locator::{
    BUS_SYSTEMD_MGR, BusLocator, bus_call_method, bus_get_property_value,
    bus_message_new_method_call,
};
use crate::bus_util::{bus_connect_system_systemd, bus_log_create_error, bus_log_parse_error};

/// An element of the reply to ListUnits() and its relatives.
#[derive(Clone, Debug, Default)]
pub struct UnitInfo {
    /// Not part of the message.
    pub machine: Option<String>,
    pub id: String,
    pub description: String,
    pub load_state: String,
    pub active_state: String,
    pub sub_state: String,
    pub following: String,
    pub unit_path: String,
    pub job_id: u32,
    pub job_type: String,
    pub job_path: String,
}

/// Reads the next element of the array, `None` at the end.
pub fn bus_parse_unit_info(m: &Message) -> Result<Option<UnitInfo>> {
    type Fields<'a> = (
        String,
        String,
        String,
        String,
        String,
        String,
        sd_bus::ObjectPath<'a>,
        u32,
        String,
        sd_bus::ObjectPath<'a>,
    );
    Ok(m.read_next::<Fields>()?.map(
        |(
            id,
            description,
            load_state,
            active_state,
            sub_state,
            following,
            unit_path,
            job_id,
            job_type,
            job_path,
        )| {
            UnitInfo {
                machine: None,
                id,
                description,
                load_state,
                active_state,
                sub_state,
                following,
                unit_path: unit_path.into(),
                job_id,
                job_type,
                job_path: job_path.into(),
            }
        },
    ))
}

/// Order by machine, type and name.
pub fn unit_info_compare(a: &UnitInfo, b: &UnitInfo) -> Ordering {
    fn suffix(u: &UnitInfo) -> &str {
        u.id.rfind('.').map_or("", |i| &u.id[i..])
    }
    strcasecmp_ptr(a.machine.as_deref(), b.machine.as_deref())
        .then_with(|| ascii_strcasecmp(suffix(a), suffix(b)))
        .then_with(|| ascii_strcasecmp(&a.id, &b.id))
}

pub fn strcasecmp_ptr(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => ascii_strcasecmp(a, b),
        (a, b) => a.is_some().cmp(&b.is_some()),
    }
}

/// Appends `(sv)` for the assignment. Only the functions of properties that are not known by name
/// return false, for one they do not know either.
type Convert = fn(&mut Message, &str, &str) -> Result<bool>;

fn parse_log_error(e: Errno, field: &str, eq: &str) -> Errno {
    log_error_errno!(e, "Failed to parse {field}= value '{eq}'")
}

fn log_syntax_error(field: &str, eq: &str) -> Errno {
    log_error_synthetic!(Errno::EINVAL, "Invalid syntax for {field}= value: '{eq}'")
}

fn append<T: Encode>(m: &mut Message, field: &str, value: T) -> Result<bool> {
    m.append(&(field, Variant(value)))
        .map_err(bus_log_create_error)?;
    Ok(true)
}

/// A list of one entry, or an empty one to reset what was set before if there is no value.
fn append_trivial_array<T: Encode>(
    m: &mut Message,
    field: &str,
    eq: &str,
    entry: T,
) -> Result<bool> {
    append(m, field, if eq.is_empty() { vec![] } else { vec![entry] })
}

fn warn_deprecated(_: &mut Message, field: &str, eq: &str) -> Result<bool> {
    log_warning!("D-Bus property {field} is deprecated, ignoring assignment: {field}={eq}");
    Ok(true)
}

macro_rules! bus_append_parse {
    ($($name:ident: $t:ty = |$s:ident| $parse:expr;)*) => {$(
        fn $name(m: &mut Message, field: &str, $s: &str) -> Result<bool> {
            let v = $parse.map_err(|e: Errno| parse_log_error(e, field, $s))?;
            append(m, field, v as $t)
        }
    )*};
}

bus_append_parse! {
    bus_append_parse_boolean: bool = |s| parse_boolean(s);
    bus_append_ioprio_class_from_string: i32 = |s| ioprio_class_from_string(s);
    bus_append_ip_tos_from_string: i32 = |s| ip_tos_from_string(s);
    bus_append_log_facility_unshifted_from_string: i32 =
        |s| log_facility_unshifted_from_string(s).ok_or(Errno::EINVAL);
    bus_append_log_level_from_string: i32 = |s| log_level_from_string(s).ok_or(Errno::EINVAL);
    bus_append_seccomp_parse_errno_or_action: i32 = |s| seccomp_parse_errno_or_action(s);
    bus_append_sched_policy_from_string: i32 = |s| sched_policy_from_string(s);
    bus_append_secure_bits_from_string: i32 = |s| Ok(secure_bits_from_string(s));
    bus_append_signal_from_string: i32 = |s| signal_from_string(s);
    bus_append_parse_ip_protocol: i32 = |s| parse_ip_protocol(s);
    bus_append_mpol_from_string: i32 = |s| Mpol::from_string(s).ok_or(Errno::EINVAL);
    bus_append_ioprio_parse_priority: i32 = |s| ioprio_parse_priority(s);
    bus_append_parse_nice: i32 = |s| parse_nice(s);
    bus_append_safe_atoi: i32 = |s| safe_atoi(s);
    bus_append_parse_nsec: u64 = |s| parse_nsec(s);
    bus_append_cg_weight_parse: u64 = |s| cg_weight_parse(s);
    bus_append_cg_cpu_weight_parse: u64 = |s| cg_cpu_weight_parse(s);
    bus_append_mount_propagation_flag_from_string: u64 =
        |s| mount_propagation_flag_from_string(s).map(|f| f.bits());
    bus_append_safe_atou64: u64 = |s| safe_atou64(s);
    bus_append_parse_mode: u32 = |s| parse_mode(s);
    bus_append_safe_atou: u32 = |s| safe_atou(s);
    bus_append_safe_atoi64: i64 = |s| safe_atoi64(s);
    bus_append_coredump_filter_mask_from_string: u64 = |s| coredump_filter_mask_from_string(s);
    bus_append_parse_size: u64 = |s| parse_size(s, 1024);
    bus_append_parse_size_i64: i64 =
        |s| parse_size(s, 1024).and_then(|v| i64::try_from(v).ok().ok_or(Errno::ERANGE));
    // Scaled so that 2^32-1 is 100%.
    bus_append_parse_permyriad: u32 = |s| parse_permyriad(s).map(uint32_scale_from_permyriad);
}

fn bus_append_string(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    append(m, field, eq)
}

fn split_words(
    field: &str,
    eq: &str,
    s: &str,
    separators: Option<&str>,
    flags: ExtractFlags,
) -> Result<Vec<String>> {
    let mut p = Some(s);
    let mut words = Vec::new();
    while let Some(word) =
        extract_first_word(&mut p, separators, flags).map_err(|e| parse_log_error(e, field, eq))?
    {
        words.push(word);
    }
    Ok(words)
}

fn bus_append_strv_full(
    m: &mut Message,
    field: &str,
    eq: &str,
    separators: Option<&str>,
    flags: ExtractFlags,
) -> Result<bool> {
    let l = split_words(field, eq, eq, separators, flags)?;
    append(m, field, l)
}

fn bus_append_strv(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    bus_append_strv_full(m, field, eq, None, ExtractFlags::UNQUOTE)
}

fn bus_append_strv_cunescape(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    bus_append_strv_full(
        m,
        field,
        eq,
        None,
        ExtractFlags::UNQUOTE | ExtractFlags::CUNESCAPE,
    )
}

fn bus_append_strv_colon(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    bus_append_strv_full(
        m,
        field,
        eq,
        Some(&format!(":{WHITESPACE}")),
        ExtractFlags::UNQUOTE,
    )
}

fn bus_append_xattr(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let mut l = Vec::new();
    if !eq.is_empty() {
        l.push(split_pair(eq, "=").map_err(|e| {
            log_error_errno!(e, "Failed to parse extended attribute expression '{eq}'")
        })?);
    }
    append(m, field, l)
}

/// FooSec= is called FooUSec on the bus.
fn bus_append_parse_sec_rename(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let t = parse_sec(eq).map_err(|e| parse_log_error(e, field, eq))?;
    append(m, &format!("{}USec", &field[..field.len() - 3]), t)
}

fn bus_append_parse_sec_rename_infinity(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    bus_append_parse_sec_rename(m, field, if eq.is_empty() { "infinity" } else { eq })
}

fn bus_append_parse_cpu_set(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let cpuset = parse_cpu_set(eq).map_err(|e| parse_log_error(e, field, eq))?;
    append(m, field, cpu_set_to_dbus(&cpuset))
}

fn bus_append_parse_delegate(m: &mut Message, _: &str, eq: &str) -> Result<bool> {
    match parse_boolean(eq) {
        Ok(b) => append(m, "Delegate", b),
        Err(_) => bus_append_strv(m, "DelegateControllers", eq),
    }
}

fn bus_append_parse_resource_limit(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    if eq == "infinity" {
        return append(m, field, CGROUP_LIMIT_MAX);
    }
    if eq.is_empty() {
        let protection = matches!(field, "MemoryLow" | "MemoryMin");
        return append(
            m,
            field,
            if protection {
                CGROUP_LIMIT_MIN
            } else {
                CGROUP_LIMIT_MAX
            },
        );
    }

    // Only the server knows how much memory there is, so leave it to it what a percentage means.
    if let Ok(r) = parse_permyriad(eq) {
        return append(m, &format!("{field}Scale"), uint32_scale_from_permyriad(r));
    }

    if field == "TasksMax" {
        return bus_append_safe_atou64(m, field, eq);
    }
    bus_append_parse_size(m, field, eq)
}

fn bus_append_parse_cpu_quota(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let x = if eq.is_empty() {
        USEC_INFINITY
    } else {
        match parse_permyriad_unbounded(eq).map_err(|e| parse_log_error(e, field, eq))? {
            0 => return Err(parse_log_error(Errno::ERANGE, field, eq)),
            r => r as u64 * USEC_PER_SEC / 10000,
        }
    };
    append(m, "CPUQuotaPerSecUSec", x)
}

fn bus_append_parse_device_allow(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    append_trivial_array(m, field, eq, eq.split_once(' ').unwrap_or((eq, "")))
}

fn bus_try_append_parse_cgroup_io_limit(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    if CGroupIOLimitType::from_string(field).is_none() {
        return Ok(false);
    }
    let mut l = Vec::new();
    if !eq.is_empty() {
        let (path, bandwidth) = eq
            .split_once(' ')
            .ok_or_else(|| log_syntax_error(field, eq))?;
        let bytes = if bandwidth == "infinity" {
            CGROUP_LIMIT_MAX
        } else {
            parse_size(bandwidth, 1000).map_err(|e| parse_log_error(e, field, eq))?
        };
        l.push((path, bytes));
    }
    append(m, field, l)
}

fn cgroup_io_limits_list() {
    for t in CGroupIOLimitType::ALL {
        println!("{t}");
    }
}

fn bus_append_parse_io_device_weight(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let mut l = Vec::new();
    if !eq.is_empty() {
        let (path, weight) = eq
            .split_once(' ')
            .ok_or_else(|| log_syntax_error(field, eq))?;
        l.push((
            path,
            safe_atou64(weight).map_err(|e| parse_log_error(e, field, weight))?,
        ));
    }
    append(m, field, l)
}

fn bus_append_parse_io_device_latency(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let mut l = Vec::new();
    if !eq.is_empty() {
        let (path, target) = eq
            .split_once(' ')
            .ok_or_else(|| log_syntax_error(field, eq))?;
        l.push((
            path,
            parse_sec(target).map_err(|e| parse_log_error(e, field, target))?,
        ));
    }
    append(m, "IODeviceLatencyTargetUSec", l)
}

fn bus_append_bpf_program(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let mut p = Some(eq);
    let word = extract_first_word(&mut p, Some(":"), ExtractFlags::empty())
        .map_err(|e| parse_log_error(e, field, eq))?;
    append_trivial_array(m, field, eq, (word, p))
}

fn bus_append_socket_filter(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let mut l = Vec::new();
    if !eq.is_empty() {
        let i = parse_socket_bind_item(eq).map_err(|e| parse_log_error(e, field, eq))?;
        l.push((i.address_family, i.ip_protocol, i.nr_ports, i.port_min));
    }
    append(m, field, l)
}

fn bus_append_exec_command(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let mut explicit_path = false;
    let mut ambient_hack = false;
    let mut flags = ExecCommandFlags::empty();
    let mut rest = eq;

    // Each prefix is accepted once, after that it is part of the path.
    loop {
        match rest.as_bytes().first() {
            Some(b'-') if !flags.contains(ExecCommandFlags::IGNORE_FAILURE) => {
                flags |= ExecCommandFlags::IGNORE_FAILURE;
            }
            Some(b'@') if !explicit_path => explicit_path = true,
            Some(b':') if !flags.contains(ExecCommandFlags::NO_ENV_EXPAND) => {
                flags |= ExecCommandFlags::NO_ENV_EXPAND;
            }
            Some(b'+')
                if !flags.intersects(
                    ExecCommandFlags::FULLY_PRIVILEGED | ExecCommandFlags::NO_SETUID,
                ) && !ambient_hack =>
            {
                flags |= ExecCommandFlags::FULLY_PRIVILEGED;
            }
            Some(b'!') if !flags.contains(ExecCommandFlags::FULLY_PRIVILEGED) && !ambient_hack => {
                if flags.contains(ExecCommandFlags::NO_SETUID) {
                    // The "!!" of old for systems without ambient capabilities, which did nothing on
                    // all others.
                    flags -= ExecCommandFlags::NO_SETUID;
                    ambient_hack = true;
                    log_notice!(
                        "!! modifier for {field}= fields is no longer supported and is now ignored."
                    );
                } else {
                    flags |= ExecCommandFlags::NO_SETUID;
                }
            }
            Some(b'|') if !flags.contains(ExecCommandFlags::VIA_SHELL) => {
                flags |= ExecCommandFlags::VIA_SHELL;
            }
            _ => break,
        }
        rest = &rest[1..];
    }

    // Only ExecXYZEx= can express anything but '-' and '@'.
    let ex_prop = !(flags - ExecCommandFlags::IGNORE_FAILURE).is_empty();
    let base = field.strip_suffix("Ex").unwrap_or(field);
    let field = &if ex_prop {
        format!("{base}Ex")
    } else {
        base.to_owned()
    };
    let ex_opts = if ex_prop {
        exec_command_flags_to_strv(flags)
            .map_err(|e| log_error_errno!(e, "Failed to serialize ExecCommand flags"))?
    } else {
        vec![]
    };

    let unescape = ExtractFlags::UNQUOTE | ExtractFlags::CUNESCAPE;
    let via_shell = flags.contains(ExecCommandFlags::VIA_SHELL);
    let mut path = None;
    if via_shell {
        path = Some("/bin/sh".to_owned());
    } else if explicit_path {
        let mut p = Some(rest);
        path = extract_first_word(&mut p, None, unescape)
            .map_err(|e| parse_log_error(e, field, p.unwrap_or("")))?;
        if path.is_none() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "No executable path specified for {field}=, refusing."
            ));
        }
        rest = p.unwrap_or("");
        if rest.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Got empty command line for {field}=, refusing."
            ));
        }
    }

    let mut cmdline =
        strv_split_full(rest, None, unescape).map_err(|e| parse_log_error(e, field, rest))?;
    if via_shell {
        cmdline.insert(0, if explicit_path { "-sh" } else { "sh" }.into());
    }

    let mut plain = vec![];
    let mut ex = vec![];
    if let Some(first) = cmdline.first() {
        let path = path.unwrap_or_else(|| first.clone());
        if ex_prop {
            ex.push((path, cmdline, ex_opts));
        } else {
            plain.push((
                path,
                cmdline,
                flags.contains(ExecCommandFlags::IGNORE_FAILURE),
            ));
        }
    }
    if ex_prop {
        append(m, field, ex)
    } else {
        append(m, field, plain)
    }
}

fn bus_append_open_file(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let of = open_file_parse(eq).map_err(|e| parse_log_error(e, field, eq))?;
    append(m, field, vec![(of.path, of.fdname, of.flags.bits() as u64)])
}

fn bus_append_parse_ip_address_filter(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    fn entry(address: impl Into<IpAddr>, prefixlen: u8) -> (i32, Vec<u8>, u32) {
        match address.into() {
            IpAddr::V4(a) => (libc::AF_INET, a.octets().into(), prefixlen.into()),
            IpAddr::V6(a) => (libc::AF_INET6, a.octets().into(), prefixlen.into()),
        }
    }

    let l = match eq {
        "" => vec![],
        "any" => vec![
            entry(Ipv4Addr::UNSPECIFIED, 0),
            entry(Ipv6Addr::UNSPECIFIED, 0),
        ],
        _ if is_localhost(eq) => {
            vec![
                entry(Ipv4Addr::new(127, 0, 0, 0), 8),
                entry(Ipv6Addr::LOCALHOST, 128),
            ]
        }
        "link-local" => vec![
            entry(Ipv4Addr::new(169, 254, 0, 0), 16),
            entry(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 64),
        ],
        "multicast" => vec![
            entry(Ipv4Addr::new(224, 0, 0, 0), 4),
            entry(Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8),
        ],
        _ => {
            let mut l = vec![];
            for word in split_words(field, eq, eq, None, ExtractFlags::empty())? {
                let p = in_addr_prefix_from_string_auto(&word).map_err(|e| {
                    log_error_errno!(e, "Failed to parse IP address prefix '{word}'")
                })?;
                l.push(entry(p.address, p.prefixlen));
            }
            l
        }
    };
    append(m, field, l)
}

fn bus_append_ip_filter_path(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    append_trivial_array(m, field, eq, eq)
}

sd_basic::string_table! {
    /// `NFT_SET_SOURCE_*`, numbered as on the bus.
    enum NftSetSource {
        Address = "address",
        Prefix = "prefix",
        Ifindex = "ifindex",
        CGroup = "cgroup",
        User = "user",
        Group = "group",
    }
}

fn bus_append_nft_set(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let mut l = vec![];
    for tuple in split_words(
        field,
        eq,
        eq,
        None,
        ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE,
    )? {
        if tuple.is_empty() {
            return Err(log_syntax_error(field, eq));
        }

        let mut q = Some(tuple.as_str());
        let Ok([Some(source_str), Some(nfproto_str), Some(table), Some(set)]) =
            extract_many_words(&mut q, Some(":"), ExtractFlags::CUNESCAPE)
        else {
            return Err(log_syntax_error(field, &tuple));
        };
        if q.is_some_and(|q| !q.is_empty()) {
            return Err(log_syntax_error(field, &tuple));
        }

        let source = NftSetSource::from_string(&source_str).ok_or_else(|| {
            log_error_errno!(
                Errno::EINVAL,
                "Failed to parse NFT set source '{source_str}'"
            )
        })?;
        if !matches!(
            source,
            NftSetSource::CGroup | NftSetSource::User | NftSetSource::Group
        ) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Bad NFT set source value '{source}'."
            ));
        }
        let nfproto = nfproto_from_string(&nfproto_str).ok_or_else(|| {
            log_error_errno!(
                Errno::EINVAL,
                "Failed to parse nft protocol '{nfproto_str}'"
            )
        })?;
        for name in [&table, &set] {
            if !nft_identifier_valid(name) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Bad NFT identifier name '{name}'."
                ));
            }
        }
        l.push((source as i32, nfproto, table, set));
    }
    append(m, field, l)
}

fn bus_append_environment_files(m: &mut Message, _: &str, eq: &str) -> Result<bool> {
    let path = eq.strip_prefix('-');
    append_trivial_array(
        m,
        "EnvironmentFiles",
        eq,
        (path.unwrap_or(eq), path.is_some()),
    )
}

fn bus_append_set_credential(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let mut l = vec![];
    if !eq.is_empty() {
        let mut p = Some(eq);
        let word = extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)
            .map_err(|e| parse_log_error(e, field, eq))?;
        let (Some(word), Some(p)) = (word, p) else {
            return Err(log_syntax_error(field, eq));
        };

        let data = if field.ends_with("Encrypted") {
            unbase64mem(p)
                .map_err(|e| log_error_errno!(e, "Failed to decode base64 data for {field}="))?
        } else {
            cunescape_bytes(p, UnescapeFlags::ACCEPT_NUL).map_err(|e| {
                log_error_errno_field!(e, "Failed to unescape value for {field}=: {p}")
            })?
        };
        l.push((word, data));
    }
    append(m, field, l)
}

fn bus_append_load_credential(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let mut p = Some(eq);
    let word = extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)
        .map_err(|e| parse_log_error(e, field, eq))?;
    // If there is only one field it means "inherit from above".
    let p = p.filter(|p| !p.is_empty()).unwrap_or(eq);
    append_trivial_array(m, field, eq, (word, p))
}

fn bus_append_import_credential(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    if eq.is_empty() {
        return append(m, "ImportCredential", Vec::<&str>::new());
    }
    let mut p = Some(eq);
    let word = extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)
        .map_err(|e| parse_log_error(e, field, eq))?;
    match p {
        None => append(m, "ImportCredential", vec![eq]),
        Some(p) => append(m, "ImportCredentialEx", vec![(word, p)]),
    }
}

fn bus_append_refresh_on_reload(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let rest = eq.strip_prefix('~');
    let words = split_words(field, eq, rest.unwrap_or(eq), None, ExtractFlags::empty())?;
    append(
        m,
        field,
        words
            .iter()
            .map(|w| (rest.is_some(), w))
            .collect::<Vec<_>>(),
    )
}

fn bus_append_log_extra_fields(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    append(m, field, vec![eq.as_bytes().to_vec()])
}

fn bus_append_log_filter_patterns(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let denied = eq.strip_prefix('~');
    append_trivial_array(m, field, eq, (denied.is_none(), denied.unwrap_or(eq)))
}

fn bus_append_standard_inputs(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    for (prefix, suffix) in [
        ("fd:", "FileDescriptorName"),
        ("file:", "File"),
        ("append:", "FileToAppend"),
        ("truncate:", "FileToTruncate"),
    ] {
        if let Some(n) = eq.strip_prefix(prefix) {
            return append(m, &format!("{field}{suffix}"), n);
        }
    }
    append(m, field, eq)
}

fn bus_append_standard_input_text(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let mut unescaped = cunescape(eq, UnescapeFlags::empty())
        .map_err(|e| log_error_errno_field!(e, "Failed to unescape value for {field}=: {eq}"))?;
    unescaped.push('\n');
    // Specifiers are not expanded, this is a programmatic interface anyway.
    append(m, "StandardInputData", unescaped.into_bytes())
}

fn bus_append_standard_input_data(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let decoded = unbase64mem(eq)
        .map_err(|e| log_error_errno!(e, "Failed to decode base64 data for {field}="))?;
    append(m, field, decoded)
}

fn bus_try_append_resource_limit(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let Some(rl) = field.strip_prefix("Limit").and_then(rlimit_from_string) else {
        return Ok(false);
    };
    let l = rlimit_parse(rl, eq).map_err(|e| parse_log_error(e, field, eq))?;
    append(m, field, l.rlim_max)?;
    append(m, &format!("{field}Soft"), l.rlim_cur)
}

fn dump_resource_limits() {
    rlimits_list("Limit");
}

fn bus_append_string_with_ignore(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let s = eq.strip_prefix('-');
    append(m, field, (s.is_some(), s.unwrap_or(eq)))
}

fn bus_append_capabilities(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let inverted = eq.strip_prefix('~');
    let (sum, _) = capability_set_from_string(inverted.unwrap_or(eq))
        .map_err(|e| parse_log_error(e, field, eq))?;
    append(m, field, if inverted.is_some() { !sum } else { sum })
}

fn bus_append_cpu_affinity(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    if eq == "numa" {
        return append(m, "CPUAffinityFromNUMA", true);
    }
    bus_append_parse_cpu_set(m, field, eq)
}

fn bus_append_numa_mask(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let nodes = if eq == "all" {
        let mut nodes = CpuSet::default();
        numa_mask_add_all(&mut nodes).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to create NUMA mask representing \"all\" NUMA nodes"
            )
        })?;
        nodes
    } else {
        parse_cpu_set(eq).map_err(|e| parse_log_error(e, field, eq))?
    };
    append(m, field, cpu_set_to_dbus(&nodes))
}

fn bus_append_filter_list(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let denied = eq.strip_prefix('~');
    let l = split_words(field, eq, denied.unwrap_or(eq), None, ExtractFlags::UNQUOTE)?;
    append(m, field, (denied.is_none(), l))
}

fn bus_append_namespace_list(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let restrict = field == "RestrictNamespaces";
    let mut all = NAMESPACE_FLAGS_ALL;
    if field == "DelegateNamespaces" {
        all &= !(libc::CLONE_NEWUSER as u64);
    }

    let flags = match parse_boolean(eq) {
        // The value on the bus is what is retained, so RestrictNamespaces=yes means none.
        Ok(b) => {
            if b == restrict {
                0
            } else {
                all
            }
        }
        Err(_) => {
            let inverted = eq.strip_prefix('~');
            let s = inverted.unwrap_or(eq);
            let flags = namespace_flags_from_string(s).map_err(|e| parse_log_error(e, field, s))?;
            if inverted.is_some() {
                !flags & all
            } else {
                flags
            }
        }
    };
    append(m, field, flags)
}

/// Whether the word before the rest `p` of `s` was terminated by a colon.
fn after_colon(s: &str, p: Option<&str>) -> bool {
    p.is_some_and(|p| s[..s.len() - p.len()].ends_with(':'))
}

fn bus_append_bind_paths(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let separators = format!(":{WHITESPACE}");
    let flags = ExtractFlags::UNQUOTE | ExtractFlags::DONT_COALESCE_SEPARATORS;
    let mut p = Some(eq);
    let mut l = vec![];
    while let Some(source) = extract_first_word(&mut p, Some(&separators), flags)
        .map_err(|e| parse_log_error(e, field, eq))?
    {
        let s = source.strip_prefix('-');
        let ignore_enoent = s.is_some();
        let s = s.unwrap_or(&source).to_owned();

        let mut rbind = libc::MS_REC;
        let d = if after_colon(eq, p) {
            let destination = extract_first_word(&mut p, Some(&separators), flags)
                .map_err(|e| parse_log_error(e, field, p.unwrap_or("")))?
                .ok_or_else(|| {
                    log_error_synthetic!(Errno::EINVAL, "Missing argument after ':': {eq}")
                })?;
            if after_colon(eq, p) {
                let options = extract_first_word(&mut p, None, ExtractFlags::UNQUOTE)
                    .map_err(|e| parse_log_error(e, field, p.unwrap_or("")))?;
                rbind = match options.as_deref() {
                    None | Some("" | "rbind") => libc::MS_REC,
                    Some("norbind") => 0,
                    _ => return Err(log_error_synthetic!(Errno::EINVAL, "Unknown options: {eq}")),
                };
            }
            destination
        } else {
            s.clone()
        };
        l.push((s, d, ignore_enoent, rbind));
    }
    append(m, field, l)
}

fn bus_append_temporary_file_system(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let words = split_words(field, eq, eq, None, ExtractFlags::UNQUOTE)?;
    let mut l = vec![];
    for word in &words {
        let mut w = Some(word.as_str());
        let path = extract_first_word(&mut w, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)
            .map_err(|e| parse_log_error(e, field, eq))?
            .ok_or_else(|| log_syntax_error(field, eq))?;
        l.push((path, w));
    }
    append(m, field, l)
}

fn bus_append_root_hash(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    if path_is_absolute(eq) {
        return append(m, "RootHashPath", eq);
    }
    let decoded = unhexmem(eq)
        .map_err(|e| log_error_errno!(e, "Failed to decode base64 data for {field}="))?;
    if decoded.len() < 16 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "{field} value '{eq}' is too short."
        ));
    }
    append(m, field, decoded)
}

fn bus_append_root_hash_signature(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    if path_is_absolute(eq) {
        return append(m, "RootHashSignaturePath", eq);
    }
    let value = eq.strip_prefix("base64:").ok_or_else(|| {
        log_error_synthetic!(
            Errno::EINVAL,
            "Failed to decode {field} value '{eq}': neither a path nor starts with 'base64:'."
        )
    })?;
    let decoded = unbase64mem(value)
        .map_err(|e| log_error_errno!(e, "Failed to decode base64 data for {field}="))?;
    append(m, field, decoded)
}

fn bus_append_root_image_options(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let l = strv_split_colon_pairs(eq).map_err(|e| parse_log_error(e, field, eq))?;
    let pairs: Vec<(&str, &str)> = l
        .as_chunks()
        .0
        .iter()
        .map(|[first, second]| {
            if second.is_empty() {
                ("root", first.as_str())
            } else {
                (first.as_str(), second.as_str())
            }
        })
        .collect();
    append(m, field, pairs)
}

/// The mount options per partition at the end of an image specification.
fn parse_partition_options(
    field: &str,
    eq: &str,
    mut q: Option<&str>,
) -> Result<Vec<(String, String)>> {
    let mut l = vec![];
    loop {
        let words = extract_many_words::<2>(
            &mut q,
            Some(":"),
            ExtractFlags::CUNESCAPE | ExtractFlags::UNESCAPE_SEPARATORS,
        )
        .map_err(|e| parse_log_error(e, field, eq))?;
        match words {
            [None, _] => return Ok(l),
            // Just options, they are for the root partition or the only file system.
            [Some(options), None] => {
                l.push(("root".into(), options));
                return Ok(l);
            }
            [Some(partition), Some(options)] => l.push((partition, options)),
        }
    }
}

fn bus_append_mount_images(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNESCAPE_SEPARATORS;
    let mut l = vec![];
    for tuple in split_words(
        field,
        eq,
        eq,
        None,
        ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE,
    )? {
        let mut q = Some(tuple.as_str());
        let [first, second] = extract_many_words::<2>(&mut q, Some(":"), flags)
            .map_err(|e| parse_log_error(e, field, eq))?;
        let Some(first) = first else { continue };
        let source = first.strip_prefix('-');
        let Some(second) = second.filter(|s| !s.is_empty()) else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Missing argument after ':' for {field}=: '{eq}'"
            ));
        };
        let options = parse_partition_options(field, eq, q)?;
        l.push((
            source.unwrap_or(&first).to_owned(),
            second,
            source.is_some(),
            options,
        ));
    }
    append(m, field, l)
}

fn bus_append_extension_images(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNESCAPE_SEPARATORS;
    let mut l = vec![];
    for tuple in split_words(
        field,
        eq,
        eq,
        None,
        ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE,
    )? {
        let mut q = Some(tuple.as_str());
        let Some(first) = extract_first_word(&mut q, Some(":"), flags)
            .map_err(|e| parse_log_error(e, field, eq))?
        else {
            continue;
        };
        let source = first.strip_prefix('-');
        let options = parse_partition_options(field, eq, q)?;
        l.push((
            source.unwrap_or(&first).to_owned(),
            source.is_some(),
            options,
        ));
    }
    append(m, field, l)
}

/// `EXEC_DIRECTORY_READ_ONLY`, the only flag that is part of the bus API.
pub const EXEC_DIRECTORY_READ_ONLY: u64 = 1 << 0;

pub fn exec_directory_flags_from_string(s: &str) -> Option<u64> {
    match s {
        "" => Some(0),
        "ro" => Some(EXEC_DIRECTORY_READ_ONLY),
        _ => None,
    }
}

/// `None` for flags that have no name.
pub fn exec_directory_flags_to_string(flags: u64) -> Option<&'static str> {
    match flags {
        0 => Some(""),
        EXEC_DIRECTORY_READ_ONLY => Some("ro"),
        _ => None,
    }
}

fn bus_append_directory(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let (mut sources, mut symlinks, mut symlinks_ro, mut sources_ro) =
        (vec![], vec![], vec![], vec![]);

    for tuple in split_words(field, eq, eq, None, ExtractFlags::UNQUOTE)? {
        let mut t = Some(tuple.as_str());
        let words = extract_many_words::<3>(
            &mut t,
            Some(":"),
            ExtractFlags::UNQUOTE | ExtractFlags::DONT_COALESCE_SEPARATORS,
        )
        .map_err(|e| parse_log_error(e, field, eq))?;
        let [Some(source), dest, flags] = words else {
            return Err(log_syntax_error(field, eq));
        };
        let source = path_simplify(&source);
        let dest = path_simplify(&dest.unwrap_or_default());
        let flags = flags.unwrap_or_default();

        if flags.is_empty() {
            if dest.is_empty() {
                sources.push(source);
            } else {
                symlinks.push((source, dest, 0u64));
            }
            continue;
        }
        let Some(f) = exec_directory_flags_from_string(&flags) else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Failed to parse flags for {field}=: '{flags}'"
            ));
        };
        if dest.is_empty() {
            &mut sources_ro
        } else {
            &mut symlinks_ro
        }
        .push((source, dest, f));
    }

    if !sources.is_empty() {
        append(m, field, sources)?;
    }
    // The signature of the old property could not be changed, so it takes another one for the rest.
    symlinks.append(&mut symlinks_ro);
    symlinks.append(&mut sources_ro);
    if !symlinks.is_empty() {
        append(m, &format!("{field}Symlink"), symlinks)?;
    }
    Ok(true)
}

fn bus_append_quota_directory(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let (mut quota_absolute, mut quota_scale) = (u64::MAX, u32::MAX);
    let quota_enforce = !matches!(eq, "" | "off");
    if quota_enforce {
        match parse_permyriad(eq) {
            Ok(r) => quota_scale = uint32_scale_from_permyriad(r),
            Err(_) => {
                quota_absolute = parse_size(eq, 1024).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse argument: {field}={eq}")
                })?;
            }
        }
    }
    append(
        m,
        field,
        (quota_absolute, quota_scale, yes_no(quota_enforce)),
    )
}

/// Accepts ProtectHostnameEx for compatibility, and sets whichever of the two is needed.
fn bus_append_protect_hostname(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    if let Ok(b) = parse_boolean(eq) {
        return append(m, "ProtectHostname", b);
    }
    let value = match eq.split_once(':') {
        Some((_, "")) => return Err(log_syntax_error(field, eq)),
        Some(v) => v,
        None => (eq, ""),
    };
    append(m, "ProtectHostnameEx", value)
}

/// Any other string is for the server to verify.
fn bus_append_boolean_or_ex_string(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let base = field.strip_suffix("Ex").unwrap_or(field);
    match parse_boolean(eq) {
        Ok(b) => append(m, base, b),
        Err(_) => append(m, &format!("{base}Ex"), eq),
    }
}

fn bus_append_paths(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    append_trivial_array(m, "Paths", eq, (field, eq))
}

fn bus_append_exit_status(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let (mut status, mut signal) = (vec![], vec![]);
    for word in split_words(field, eq, eq, None, ExtractFlags::UNQUOTE)? {
        // Numbers are exit statuses, not signals, hence try that first.
        match exit_status_from_string(&word) {
            Ok(s) => status.push(i32::from(s)),
            Err(_) => signal
                .push(signal_from_string(&word).map_err(|e| parse_log_error(e, field, &word))?),
        }
    }
    append(m, field, (status, signal))
}

fn bus_append_action_exit_status(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let v = if eq.is_empty() {
        -1
    } else {
        i32::from(safe_atou8(eq).map_err(|e| parse_log_error(e, field, eq))?)
    };
    append(m, field, v)
}

fn bus_append_listen(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    append_trivial_array(
        m,
        "Listen",
        eq,
        (field.strip_prefix("Listen").unwrap_or(field), eq),
    )
}

fn bus_append_timers_monotonic(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let mut l = vec![];
    if !eq.is_empty() {
        l.push((
            field,
            parse_sec(eq).map_err(|e| parse_log_error(e, field, eq))?,
        ));
    }
    append(m, "TimersMonotonic", l)
}

fn bus_append_timers_calendar(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    append_trivial_array(m, "TimersCalendar", eq, (field, eq))
}

fn bus_append_timeout_sec(m: &mut Message, _: &str, eq: &str) -> Result<bool> {
    bus_append_parse_sec_rename(m, "TimeoutStartSec", eq)?;
    bus_append_parse_sec_rename(m, "TimeoutStopSec", eq)
}

fn bus_try_append_condition(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    let is_condition = condition_type_from_string(field).is_some();
    if !is_condition && assert_type_from_string(field).is_none() {
        return Ok(false);
    }
    let p = eq.strip_prefix('|');
    let trigger = p.is_some();
    let p = p.unwrap_or(eq);
    let n = p.strip_prefix('!');
    append_trivial_array(
        m,
        if is_condition {
            "Conditions"
        } else {
            "Asserts"
        },
        eq,
        (field, trigger, n.is_some(), n.unwrap_or(p)),
    )
}

fn dump_conditions() {
    for t in ConditionType::ALL {
        println!("{}", condition_type_to_string(*t));
    }
    for t in ConditionType::ALL {
        println!("{}", assert_type_to_string(*t));
    }
}

fn bus_try_append_unit_dependency(m: &mut Message, field: &str, eq: &str) -> Result<bool> {
    if UnitDependency::from_string(field).is_none() {
        return Ok(false);
    }
    bus_append_strv(m, field, eq)
}

fn unit_types_list() {
    for d in UnitDependency::ALL {
        println!("{d}");
    }
}

enum BusProperty {
    Named(&'static str, Convert),
    /// Still accepted, but does nothing.
    Deprecated(&'static str),
    /// For a family of names. The second function prints them.
    Try(Convert, fn()),
}

use BusProperty::{Deprecated, Named, Try};

const CGROUP_PROPERTIES: &[BusProperty] = &[
    Named("DevicePolicy", bus_append_string),
    Named("Slice", bus_append_string),
    Named("ManagedOOMSwap", bus_append_string),
    Named("ManagedOOMMemoryPressure", bus_append_string),
    Named("ManagedOOMPreference", bus_append_string),
    Named("OOMRules", bus_append_strv),
    Named("MemoryPressureWatch", bus_append_string),
    Named("CPUPressureWatch", bus_append_string),
    Named("IOPressureWatch", bus_append_string),
    Named("DelegateSubgroup", bus_append_string),
    Named("ManagedOOMMemoryPressureLimit", bus_append_parse_permyriad),
    Named("MemoryAccounting", bus_append_parse_boolean),
    Named("MemoryZSwapWriteback", bus_append_parse_boolean),
    Named("IOAccounting", bus_append_parse_boolean),
    Named("TasksAccounting", bus_append_parse_boolean),
    Named("IPAccounting", bus_append_parse_boolean),
    Named("CoredumpReceive", bus_append_parse_boolean),
    Named("CPUWeight", bus_append_cg_cpu_weight_parse),
    Named("StartupCPUWeight", bus_append_cg_cpu_weight_parse),
    Named("IOWeight", bus_append_cg_weight_parse),
    Named("StartupIOWeight", bus_append_cg_weight_parse),
    Named("AllowedCPUs", bus_append_parse_cpu_set),
    Named("StartupAllowedCPUs", bus_append_parse_cpu_set),
    Named("AllowedMemoryNodes", bus_append_parse_cpu_set),
    Named("StartupAllowedMemoryNodes", bus_append_parse_cpu_set),
    Named("CPUSetPartition", bus_append_string),
    Named("DisableControllers", bus_append_strv),
    Named("Delegate", bus_append_parse_delegate),
    Named("MemoryMin", bus_append_parse_resource_limit),
    Named("MemoryLow", bus_append_parse_resource_limit),
    Named("MemoryHigh", bus_append_parse_resource_limit),
    Named("MemoryMax", bus_append_parse_resource_limit),
    Named("MemorySwapMax", bus_append_parse_resource_limit),
    Named("MemoryZSwapMax", bus_append_parse_resource_limit),
    Named("TasksMax", bus_append_parse_resource_limit),
    Named("CPUQuota", bus_append_parse_cpu_quota),
    Named("CPUQuotaPeriodSec", bus_append_parse_sec_rename_infinity),
    Named("DeviceAllow", bus_append_parse_device_allow),
    Named("IODeviceWeight", bus_append_parse_io_device_weight),
    Named(
        "IODeviceLatencyTargetSec",
        bus_append_parse_io_device_latency,
    ),
    Named("IPAddressAllow", bus_append_parse_ip_address_filter),
    Named("IPAddressDeny", bus_append_parse_ip_address_filter),
    Named("IPIngressFilterPath", bus_append_ip_filter_path),
    Named("IPEgressFilterPath", bus_append_ip_filter_path),
    Named("BPFProgram", bus_append_bpf_program),
    Named("SocketBindAllow", bus_append_socket_filter),
    Named("SocketBindDeny", bus_append_socket_filter),
    Named("MemoryPressureThresholdSec", bus_append_parse_sec_rename),
    Named("CPUPressureThresholdSec", bus_append_parse_sec_rename),
    Named("IOPressureThresholdSec", bus_append_parse_sec_rename),
    Named("NFTSet", bus_append_nft_set),
    Named("BindNetworkInterface", bus_append_string),
    // While infinity is disallowed in unit file, infinity is allowed in D-Bus API which
    // means use the default memory pressure duration from oomd.conf.
    Named(
        "ManagedOOMMemoryPressureDurationSec",
        bus_append_parse_sec_rename_infinity,
    ),
    Deprecated("MemoryLimit"),
    Deprecated("CPUShares"),
    Deprecated("StartupCPUShares"),
    Deprecated("BlockIOAccounting"),
    Deprecated("BlockIOWeight"),
    Deprecated("StartupBlockIOWeight"),
    Deprecated("BlockIODeviceWeight"),
    Deprecated("BlockIOReadBandwidth"),
    Deprecated("BlockIOWriteBandwidth"),
    Deprecated("CPUAccounting"),
    Deprecated("DefaultMemoryMin"),
    Deprecated("DefaultMemoryLow"),
    Try(bus_try_append_parse_cgroup_io_limit, cgroup_io_limits_list),
];

const AUTOMOUNT_PROPERTIES: &[BusProperty] = &[
    Named("Where", bus_append_string),
    Named("ExtraOptions", bus_append_string),
    Named("DirectoryMode", bus_append_parse_mode),
    Named("TimeoutIdleSec", bus_append_parse_sec_rename),
];

const EXECUTE_PROPERTIES: &[BusProperty] = &[
    Named("User", bus_append_string),
    Named("Group", bus_append_string),
    Named("UtmpIdentifier", bus_append_string),
    Named("UtmpMode", bus_append_string),
    Named("PAMName", bus_append_string),
    Named("TTYPath", bus_append_string),
    Named("WorkingDirectory", bus_append_string),
    Named("RootDirectory", bus_append_string),
    Named("SyslogIdentifier", bus_append_string),
    Named("ProtectSystem", bus_append_string),
    Named("ProtectHome", bus_append_string),
    Named("SELinuxContext", bus_append_string),
    Named("RootImage", bus_append_string),
    Named("RootVerity", bus_append_string),
    Named("RootMStack", bus_append_string),
    Named("RuntimeDirectoryPreserve", bus_append_string),
    Named("Personality", bus_append_string),
    Named("KeyringMode", bus_append_string),
    Named("ProtectProc", bus_append_string),
    Named("ProcSubset", bus_append_string),
    Named("NetworkNamespacePath", bus_append_string),
    Named("UserNamespacePath", bus_append_string),
    Named("IPCNamespacePath", bus_append_string),
    Named("LogNamespace", bus_append_string),
    Named("RootImagePolicy", bus_append_string),
    Named("MountImagePolicy", bus_append_string),
    Named("ExtensionImagePolicy", bus_append_string),
    Named("PrivatePIDs", bus_append_string),
    Named("PrivateBPF", bus_append_string),
    Named("BPFDelegateCommands", bus_append_string),
    Named("BPFDelegateMaps", bus_append_string),
    Named("BPFDelegatePrograms", bus_append_string),
    Named("BPFDelegateAttachments", bus_append_string),
    Named("IgnoreSIGPIPE", bus_append_parse_boolean),
    Named("TTYVHangup", bus_append_parse_boolean),
    Named("TTYReset", bus_append_parse_boolean),
    Named("TTYVTDisallocate", bus_append_parse_boolean),
    Named("PrivateDevices", bus_append_parse_boolean),
    Named("PrivateNetwork", bus_append_parse_boolean),
    Named("PrivateMounts", bus_append_parse_boolean),
    Named("PrivateIPC", bus_append_parse_boolean),
    Named("NoNewPrivileges", bus_append_parse_boolean),
    Named("SyslogLevelPrefix", bus_append_parse_boolean),
    Named("MemoryDenyWriteExecute", bus_append_parse_boolean),
    Named("RestrictRealtime", bus_append_parse_boolean),
    Named("DynamicUser", bus_append_parse_boolean),
    Named("RemoveIPC", bus_append_parse_boolean),
    Named("ProtectKernelTunables", bus_append_parse_boolean),
    Named("ProtectKernelModules", bus_append_parse_boolean),
    Named("ProtectKernelLogs", bus_append_parse_boolean),
    Named("ProtectClock", bus_append_parse_boolean),
    Named("MountAPIVFS", bus_append_parse_boolean),
    Named("BindLogSockets", bus_append_parse_boolean),
    Named("CPUSchedulingResetOnFork", bus_append_parse_boolean),
    Named("LockPersonality", bus_append_parse_boolean),
    Named("MemoryKSM", bus_append_parse_boolean),
    Named("MemoryTHP", bus_append_string),
    Named("RestrictSUIDSGID", bus_append_parse_boolean),
    Named("RootEphemeral", bus_append_parse_boolean),
    Named("SetLoginEnvironment", bus_append_parse_boolean),
    Named("ReadWriteDirectories", bus_append_strv),
    Named("ReadOnlyDirectories", bus_append_strv),
    Named("InaccessibleDirectories", bus_append_strv),
    Named("ReadWritePaths", bus_append_strv),
    Named("ReadOnlyPaths", bus_append_strv),
    Named("InaccessiblePaths", bus_append_strv),
    Named("ExecPaths", bus_append_strv),
    Named("NoExecPaths", bus_append_strv),
    Named("ExecSearchPath", bus_append_strv_colon),
    Named("ExtensionDirectories", bus_append_strv),
    Named("ConfigurationDirectory", bus_append_strv),
    Named("SupplementaryGroups", bus_append_strv),
    Named("SystemCallArchitectures", bus_append_strv),
    Named("SyslogLevel", bus_append_log_level_from_string),
    Named("LogLevelMax", bus_append_log_level_from_string),
    Named(
        "SyslogFacility",
        bus_append_log_facility_unshifted_from_string,
    ),
    Named("SecureBits", bus_append_secure_bits_from_string),
    Named("CPUSchedulingPolicy", bus_append_sched_policy_from_string),
    Named("CPUSchedulingPriority", bus_append_safe_atoi),
    Named("OOMScoreAdjust", bus_append_safe_atoi),
    Named(
        "CoredumpFilter",
        bus_append_coredump_filter_mask_from_string,
    ),
    Named("Nice", bus_append_parse_nice),
    Named(
        "SystemCallErrorNumber",
        bus_append_seccomp_parse_errno_or_action,
    ),
    Named("IOSchedulingClass", bus_append_ioprio_class_from_string),
    Named("IOSchedulingPriority", bus_append_ioprio_parse_priority),
    Named("RuntimeDirectoryMode", bus_append_parse_mode),
    Named("StateDirectoryMode", bus_append_parse_mode),
    Named("CacheDirectoryMode", bus_append_parse_mode),
    Named("LogsDirectoryMode", bus_append_parse_mode),
    Named("ConfigurationDirectoryMode", bus_append_parse_mode),
    Named("UMask", bus_append_parse_mode),
    Named("TimerSlackNSec", bus_append_parse_nsec),
    Named("LogRateLimitIntervalSec", bus_append_parse_sec_rename),
    Named("LogRateLimitBurst", bus_append_safe_atou),
    Named("TTYRows", bus_append_safe_atou),
    Named("TTYColumns", bus_append_safe_atou),
    Named("MountFlags", bus_append_mount_propagation_flag_from_string),
    Named("Environment", bus_append_strv_cunescape),
    Named("UnsetEnvironment", bus_append_strv_cunescape),
    Named("PassEnvironment", bus_append_strv_cunescape),
    Named("EnvironmentFile", bus_append_environment_files),
    Named("SetCredential", bus_append_set_credential),
    Named("SetCredentialEncrypted", bus_append_set_credential),
    Named("LoadCredential", bus_append_load_credential),
    Named("LoadCredentialEncrypted", bus_append_load_credential),
    Named("ImportCredential", bus_append_import_credential),
    Named("ImportCredentialEx", bus_append_import_credential),
    Named("LogExtraFields", bus_append_log_extra_fields),
    Named("LogFilterPatterns", bus_append_log_filter_patterns),
    Named("StandardInput", bus_append_standard_inputs),
    Named("StandardOutput", bus_append_standard_inputs),
    Named("StandardError", bus_append_standard_inputs),
    Named("StandardInputText", bus_append_standard_input_text),
    Named("StandardInputData", bus_append_standard_input_data),
    Named("AppArmorProfile", bus_append_string_with_ignore),
    Named("SmackProcessLabel", bus_append_string_with_ignore),
    Named("CapabilityBoundingSet", bus_append_capabilities),
    Named("AmbientCapabilities", bus_append_capabilities),
    Named("CPUAffinity", bus_append_cpu_affinity),
    Named("NUMAPolicy", bus_append_mpol_from_string),
    Named("NUMAMask", bus_append_numa_mask),
    Named("RestrictAddressFamilies", bus_append_filter_list),
    Named("RestrictFileSystems", bus_append_filter_list),
    Named("SystemCallFilter", bus_append_filter_list),
    Named("SystemCallLog", bus_append_filter_list),
    Named("RestrictNetworkInterfaces", bus_append_filter_list),
    Named("RestrictNamespaces", bus_append_namespace_list),
    Named("DelegateNamespaces", bus_append_namespace_list),
    Named("BindPaths", bus_append_bind_paths),
    Named("BindReadOnlyPaths", bus_append_bind_paths),
    Named("TemporaryFileSystem", bus_append_temporary_file_system),
    Named("RootHash", bus_append_root_hash),
    Named("RootHashSignature", bus_append_root_hash_signature),
    Named("RootImageOptions", bus_append_root_image_options),
    Named("MountImages", bus_append_mount_images),
    Named("ExtensionImages", bus_append_extension_images),
    Named("StateDirectory", bus_append_directory),
    Named("RuntimeDirectory", bus_append_directory),
    Named("CacheDirectory", bus_append_directory),
    Named("LogsDirectory", bus_append_directory),
    Named("ProtectHostname", bus_append_protect_hostname),
    Named("ProtectHostnameEx", bus_append_protect_hostname),
    Named("PrivateTmp", bus_append_boolean_or_ex_string),
    Named("PrivateTmpEx", bus_append_boolean_or_ex_string),
    Named("ProtectControlGroups", bus_append_boolean_or_ex_string),
    Named("ProtectControlGroupsEx", bus_append_boolean_or_ex_string),
    Named("PrivateUsers", bus_append_boolean_or_ex_string),
    Named("PrivateUsersEx", bus_append_boolean_or_ex_string),
    Named("StateDirectoryQuota", bus_append_quota_directory),
    Named("CacheDirectoryQuota", bus_append_quota_directory),
    Named("LogsDirectoryQuota", bus_append_quota_directory),
    Named("StateDirectoryAccounting", bus_append_parse_boolean),
    Named("CacheDirectoryAccounting", bus_append_parse_boolean),
    Named("LogsDirectoryAccounting", bus_append_parse_boolean),
    Try(bus_try_append_resource_limit, dump_resource_limits),
];

const KILL_PROPERTIES: &[BusProperty] = &[
    Named("KillMode", bus_append_string),
    Named("SendSIGHUP", bus_append_parse_boolean),
    Named("SendSIGKILL", bus_append_parse_boolean),
    Named("KillSignal", bus_append_signal_from_string),
    Named("RestartKillSignal", bus_append_signal_from_string),
    Named("FinalKillSignal", bus_append_signal_from_string),
    Named("WatchdogSignal", bus_append_signal_from_string),
];

const MOUNT_PROPERTIES: &[BusProperty] = &[
    Named("What", bus_append_string),
    Named("Where", bus_append_string),
    Named("Options", bus_append_string),
    Named("Type", bus_append_string),
    Named("TimeoutSec", bus_append_parse_sec_rename),
    Named("DirectoryMode", bus_append_parse_mode),
    Named("SloppyOptions", bus_append_parse_boolean),
    Named("LazyUnmount", bus_append_parse_boolean),
    Named("ForceUnmount", bus_append_parse_boolean),
    Named("ReadwriteOnly", bus_append_parse_boolean),
];

const PATH_PROPERTIES: &[BusProperty] = &[
    Named("MakeDirectory", bus_append_parse_boolean),
    Named("DirectoryMode", bus_append_parse_mode),
    Named("PathExists", bus_append_paths),
    Named("PathExistsGlob", bus_append_paths),
    Named("PathChanged", bus_append_paths),
    Named("PathModified", bus_append_paths),
    Named("DirectoryNotEmpty", bus_append_paths),
    Named("TriggerLimitBurst", bus_append_safe_atou),
    Named("PollLimitBurst", bus_append_safe_atou),
    Named("TriggerLimitIntervalSec", bus_append_parse_sec_rename),
    Named("PollLimitIntervalSec", bus_append_parse_sec_rename),
];

const SCOPE_PROPERTIES: &[BusProperty] = &[
    Named("RuntimeMaxSec", bus_append_parse_sec_rename),
    Named("RuntimeRandomizedExtraSec", bus_append_parse_sec_rename),
    Named("TimeoutStopSec", bus_append_parse_sec_rename),
    Named("OOMPolicy", bus_append_string),
    // Scope units don't have execution context but we still want to allow setting these two,
    // so let's handle them separately.
    Named("User", bus_append_string),
    Named("Group", bus_append_string),
];

const SERVICE_PROPERTIES: &[BusProperty] = &[
    Named("PIDFile", bus_append_string),
    Named("Type", bus_append_string),
    Named("ExitType", bus_append_string),
    Named("Restart", bus_append_string),
    Named("RestartMode", bus_append_string),
    Named("BusName", bus_append_string),
    Named("NotifyAccess", bus_append_string),
    Named("USBFunctionDescriptors", bus_append_string),
    Named("USBFunctionStrings", bus_append_string),
    Named("OOMPolicy", bus_append_string),
    Named("TimeoutStartFailureMode", bus_append_string),
    Named("TimeoutStopFailureMode", bus_append_string),
    Named("FileDescriptorStorePreserve", bus_append_string),
    Named("LUOSession", bus_append_strv),
    Named("PermissionsStartOnly", bus_append_parse_boolean),
    Named("RootDirectoryStartOnly", bus_append_parse_boolean),
    Named("RemainAfterExit", bus_append_parse_boolean),
    Named("GuessMainPID", bus_append_parse_boolean),
    Named("RestartSec", bus_append_parse_sec_rename),
    Named("RestartMaxDelaySec", bus_append_parse_sec_rename),
    Named("RestartRandomizedDelaySec", bus_append_parse_sec_rename),
    Named("TimeoutStartSec", bus_append_parse_sec_rename),
    Named("TimeoutStopSec", bus_append_parse_sec_rename),
    Named("TimeoutAbortSec", bus_append_parse_sec_rename),
    Named("RuntimeMaxSec", bus_append_parse_sec_rename),
    Named("RuntimeRandomizedExtraSec", bus_append_parse_sec_rename),
    Named("WatchdogSec", bus_append_parse_sec_rename),
    Named("TimeoutSec", bus_append_timeout_sec),
    Named("FileDescriptorStoreMax", bus_append_safe_atou),
    Named("RestartSteps", bus_append_safe_atou),
    Named("ExecCondition", bus_append_exec_command),
    Named("ExecConditionEx", bus_append_exec_command),
    Named("ExecStartPre", bus_append_exec_command),
    Named("ExecStartPreEx", bus_append_exec_command),
    Named("ExecStart", bus_append_exec_command),
    Named("ExecStartEx", bus_append_exec_command),
    Named("ExecStartPost", bus_append_exec_command),
    Named("ExecStartPostEx", bus_append_exec_command),
    Named("ExecReload", bus_append_exec_command),
    Named("ExecReloadEx", bus_append_exec_command),
    Named("ExecReloadPost", bus_append_exec_command),
    Named("ExecReloadPostEx", bus_append_exec_command),
    Named("ExecStop", bus_append_exec_command),
    Named("ExecStopEx", bus_append_exec_command),
    Named("ExecStopPost", bus_append_exec_command),
    Named("ExecStopPostEx", bus_append_exec_command),
    Named("RestartPreventExitStatus", bus_append_exit_status),
    Named("RestartForceExitStatus", bus_append_exit_status),
    Named("SuccessExitStatus", bus_append_exit_status),
    Named("OpenFile", bus_append_open_file),
    Named("ReloadSignal", bus_append_signal_from_string),
    Named("RefreshOnReload", bus_append_refresh_on_reload),
];

const SOCKET_PROPERTIES: &[BusProperty] = &[
    Named("Accept", bus_append_parse_boolean),
    Named("FlushPending", bus_append_parse_boolean),
    Named("Writable", bus_append_parse_boolean),
    Named("KeepAlive", bus_append_parse_boolean),
    Named("NoDelay", bus_append_parse_boolean),
    Named("FreeBind", bus_append_parse_boolean),
    Named("Transparent", bus_append_parse_boolean),
    Named("Broadcast", bus_append_parse_boolean),
    Named("PassCredentials", bus_append_parse_boolean),
    Named("PassFileDescriptorsToExec", bus_append_parse_boolean),
    Named("PassSecurity", bus_append_parse_boolean),
    Named("PassPacketInfo", bus_append_parse_boolean),
    Named("ReusePort", bus_append_parse_boolean),
    Named("RemoveOnStop", bus_append_parse_boolean),
    Named("SELinuxContextFromNet", bus_append_parse_boolean),
    Named("Priority", bus_append_safe_atoi),
    Named("IPTTL", bus_append_safe_atoi),
    Named("Mark", bus_append_safe_atoi),
    Named("IPTOS", bus_append_ip_tos_from_string),
    Named("Backlog", bus_append_safe_atou),
    Named("MaxConnections", bus_append_safe_atou),
    Named("MaxConnectionsPerSource", bus_append_safe_atou),
    Named("KeepAliveProbes", bus_append_safe_atou),
    Named("TriggerLimitBurst", bus_append_safe_atou),
    Named("PollLimitBurst", bus_append_safe_atou),
    Named("SocketMode", bus_append_parse_mode),
    Named("DirectoryMode", bus_append_parse_mode),
    Named("MessageQueueMaxMessages", bus_append_safe_atoi64),
    Named("TimeoutSec", bus_append_parse_sec_rename),
    Named("KeepAliveTimeSec", bus_append_parse_sec_rename),
    Named("KeepAliveIntervalSec", bus_append_parse_sec_rename),
    Named("DeferAcceptSec", bus_append_parse_sec_rename),
    Named("TriggerLimitIntervalSec", bus_append_parse_sec_rename),
    Named("PollLimitIntervalSec", bus_append_parse_sec_rename),
    Named("DeferTriggerMaxSec", bus_append_parse_sec_rename),
    Named("ReceiveBuffer", bus_append_parse_size),
    Named("SendBuffer", bus_append_parse_size),
    Named("PipeSize", bus_append_parse_size),
    Named("MessageQueueMessageSize", bus_append_parse_size_i64),
    Named("ExecStartPre", bus_append_exec_command),
    Named("ExecStartPost", bus_append_exec_command),
    Named("ExecReload", bus_append_exec_command),
    Named("ExecStopPost", bus_append_exec_command),
    Named("SmackLabel", bus_append_string),
    Named("SmackLabelIPIn", bus_append_string),
    Named("SmackLabelIPOut", bus_append_string),
    Named("TCPCongestion", bus_append_string),
    Named("BindToDevice", bus_append_string),
    Named("BindIPv6Only", bus_append_string),
    Named("FileDescriptorName", bus_append_string),
    Named("SocketUser", bus_append_string),
    Named("SocketGroup", bus_append_string),
    Named("Timestamping", bus_append_string),
    Named("DeferTrigger", bus_append_string),
    Named("Symlinks", bus_append_strv),
    Named("XAttrEntryPoint", bus_append_xattr),
    Named("XAttrListen", bus_append_xattr),
    Named("XAttrAccept", bus_append_xattr),
    Named("SocketProtocol", bus_append_parse_ip_protocol),
    Named("ListenStream", bus_append_listen),
    Named("ListenDatagram", bus_append_listen),
    Named("ListenSequentialPacket", bus_append_listen),
    Named("ListenNetlink", bus_append_listen),
    Named("ListenSpecial", bus_append_listen),
    Named("ListenMessageQueue", bus_append_listen),
    Named("ListenFIFO", bus_append_listen),
    Named("ListenUSBFunction", bus_append_listen),
];

const TIMER_PROPERTIES: &[BusProperty] = &[
    Named("WakeSystem", bus_append_parse_boolean),
    Named("RemainAfterElapse", bus_append_parse_boolean),
    Named("Persistent", bus_append_parse_boolean),
    Named("OnTimezoneChange", bus_append_parse_boolean),
    Named("OnClockChange", bus_append_parse_boolean),
    Named("FixedRandomDelay", bus_append_parse_boolean),
    Named("DeferReactivation", bus_append_parse_boolean),
    Named("AccuracySec", bus_append_parse_sec_rename),
    Named("RandomizedDelaySec", bus_append_parse_sec_rename),
    Named("RandomizedOffsetSec", bus_append_parse_sec_rename),
    Named("OnActiveSec", bus_append_timers_monotonic),
    Named("OnBootSec", bus_append_timers_monotonic),
    Named("OnStartupSec", bus_append_timers_monotonic),
    Named("OnUnitActiveSec", bus_append_timers_monotonic),
    Named("OnUnitInactiveSec", bus_append_timers_monotonic),
    Named("OnCalendar", bus_append_timers_calendar),
];

const UNIT_PROPERTIES: &[BusProperty] = &[
    Named("Description", bus_append_string),
    Named("SourcePath", bus_append_string),
    Named("OnFailureJobMode", bus_append_string),
    Named("JobTimeoutAction", bus_append_string),
    Named("JobTimeoutRebootArgument", bus_append_string),
    Named("StartLimitAction", bus_append_string),
    Named("FailureAction", bus_append_string),
    Named("SuccessAction", bus_append_string),
    Named("RebootArgument", bus_append_string),
    Named("CollectMode", bus_append_string),
    Named("StopWhenUnneeded", bus_append_parse_boolean),
    Named("RefuseManualStart", bus_append_parse_boolean),
    Named("RefuseManualStop", bus_append_parse_boolean),
    Named("AllowIsolate", bus_append_parse_boolean),
    Named("IgnoreOnIsolate", bus_append_parse_boolean),
    Named("SurviveFinalKillSignal", bus_append_parse_boolean),
    Named("DefaultDependencies", bus_append_parse_boolean),
    Named("JobTimeoutSec", bus_append_parse_sec_rename),
    Named("JobRunningTimeoutSec", bus_append_parse_sec_rename),
    Named("StartLimitIntervalSec", bus_append_parse_sec_rename),
    Named("StartLimitBurst", bus_append_safe_atou),
    Named("SuccessActionExitStatus", bus_append_action_exit_status),
    Named("FailureActionExitStatus", bus_append_action_exit_status),
    Named("Documentation", bus_append_strv),
    Named("RequiresMountsFor", bus_append_strv),
    Named("WantsMountsFor", bus_append_strv),
    Named("Markers", bus_append_strv),
    Try(bus_try_append_unit_dependency, unit_types_list),
    Try(bus_try_append_condition, dump_conditions),
];

const fn unit_type_properties(t: UnitType) -> &'static [&'static [BusProperty]] {
    match t {
        UnitType::Service => &[
            CGROUP_PROPERTIES,
            EXECUTE_PROPERTIES,
            KILL_PROPERTIES,
            SERVICE_PROPERTIES,
            UNIT_PROPERTIES,
        ],
        UnitType::Socket => &[
            CGROUP_PROPERTIES,
            EXECUTE_PROPERTIES,
            KILL_PROPERTIES,
            SOCKET_PROPERTIES,
            UNIT_PROPERTIES,
        ],
        UnitType::Timer => &[TIMER_PROPERTIES, UNIT_PROPERTIES],
        UnitType::Path => &[PATH_PROPERTIES, UNIT_PROPERTIES],
        UnitType::Slice => &[CGROUP_PROPERTIES, UNIT_PROPERTIES],
        UnitType::Scope => &[
            CGROUP_PROPERTIES,
            KILL_PROPERTIES,
            SCOPE_PROPERTIES,
            UNIT_PROPERTIES,
        ],
        UnitType::Mount => &[
            CGROUP_PROPERTIES,
            EXECUTE_PROPERTIES,
            KILL_PROPERTIES,
            MOUNT_PROPERTIES,
            UNIT_PROPERTIES,
        ],
        UnitType::Automount => &[AUTOMOUNT_PROPERTIES, UNIT_PROPERTIES],
        UnitType::Target => &[UNIT_PROPERTIES],
        UnitType::Device => &[UNIT_PROPERTIES],
        UnitType::Swap => &[UNIT_PROPERTIES],
    }
}

/// Appends `(sv)` for an assignment as in a unit file. The array `a(sv)` has to be open.
pub fn bus_append_unit_property_assignment(
    m: &mut Message,
    t: UnitType,
    assignment: &str,
) -> Result {
    let (field, eq) = assignment
        .split_once('=')
        .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Not an assignment: {assignment}"))?;

    for item in unit_type_properties(t).iter().copied().flatten() {
        let done = match item {
            Named(name, convert) => *name == field && convert(m, field, eq)?,
            Deprecated(name) => *name == field && warn_deprecated(m, field, eq)?,
            Try(convert, _) => convert(m, field, eq)?,
        };
        if done {
            return Ok(());
        }
    }
    Err(log_error_synthetic!(
        Errno::EINVAL,
        "Unknown assignment: {assignment}"
    ))
}

pub fn bus_append_unit_property_assignment_many<T: AsRef<str>>(
    m: &mut Message,
    t: UnitType,
    l: &[T],
) -> Result {
    l.iter()
        .try_for_each(|i| bus_append_unit_property_assignment(m, t, i.as_ref()))
}

/// Prints the names of all settings, for shell completion.
pub fn bus_dump_transient_settings(t: UnitType) {
    for item in unit_type_properties(t).iter().copied().flatten() {
        match item {
            // All "Ex" variants are deprecated.
            Named(name, _) if !name.ends_with("Ex") => println!("{name}"),
            Named(..) | Deprecated(_) => {}
            Try(_, dump) => dump(),
        }
    }
}

/// Appends `(sv)` with the process that a new scope is for.
pub fn bus_append_scope_pidref(m: &mut Message, pidref: &PidRef, allow_pidfd: bool) -> Result {
    if !pidref_is_set(pidref) {
        return Err(Errno::ESRCH);
    }
    match pidref.pidfd() {
        Some(fd) if allow_pidfd => m.append(&("PIDFDs", Variant([fd]))),
        _ => m.append(&("PIDs", Variant([pidref.pid as u32]))),
    }
}

/// Logs what EnableUnitFiles() and its relatives reply.
pub fn bus_deserialize_and_dump_unit_file_changes(m: &Message, quiet: bool) -> Result {
    let mut changes: Vec<InstallChange> = vec![];
    for (type_, path, source) in m
        .read::<Vec<(&str, &str, &str)>>()
        .map_err(bus_log_parse_error)?
    {
        // Errors are not sent over the bus, and hence none of the types.
        let Some(t) = InstallChangeType::from_string(type_) else {
            log_notice_errno_field!(
                Errno::EINVAL,
                "Manager reported unknown change type \"{type_}\" for path \"{path}\", ignoring."
            );
            continue;
        };
        install_changes_add(
            &mut changes,
            Ok(t),
            path,
            Some(source).filter(|s| !s.is_empty()),
        )?;
    }
    let _ = install_changes_dump(Ok(()), "", &changes, quiet);
    Ok(())
}

/// Logs errors itself, because otherwise it would be awkward to pass them around.
pub fn unit_load_state(bus: &Bus, name: &str) -> Result<String> {
    let locator = BusLocator {
        path: &unit_dbus_path_from_name(name),
        interface: "org.freedesktop.systemd1.Unit",
        ..BUS_SYSTEMD_MGR
    };
    bus_get_property_value(bus, &locator, "LoadState")
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get load state of {name}: {e}"))
}

pub fn bus_service_manager_reload(bus: &Bus) -> Result {
    let m = bus_message_new_method_call(bus, &BUS_SYSTEMD_MGR, "Reload")
        .map_err(bus_log_create_error)?;
    // Reloading may take long.
    bus.call(m, DAEMON_RELOAD_TIMEOUT_SEC)
        .map(drop)
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to reload service manager: {e}"))
}

/// Freezes a unit while something is going on, on a connection that survives that.
pub struct UnitFreezer {
    name: String,
    bus: Bus,
}

const FREEZE_BUS_CALL_TIMEOUT: u64 = 60 * USEC_PER_SEC;

pub fn unit_freezer_new(name: &str) -> Result<UnitFreezer> {
    let bus = bus_connect_system_systemd()
        .map_err(|e| log_error_errno!(e, "Failed to open connection to systemd"))?;
    bus.set_method_call_timeout(FREEZE_BUS_CALL_TIMEOUT);
    Ok(UnitFreezer {
        name: name.into(),
        bus,
    })
}

impl Drop for UnitFreezer {
    fn drop(&mut self) {
        self.bus.flush_close();
    }
}

/// Returns false if there is nothing to freeze.
fn unit_freezer_action(f: &UnitFreezer, freeze: bool) -> Result<bool> {
    let name = &f.name;
    let member = if freeze { "FreezeUnit" } else { "ThawUnit" };
    if let Err(e) = bus_call_method(&f.bus, &BUS_SYSTEMD_MGR, member, &(name,)) {
        if e.has_names(&[
            BUS_ERROR_NO_SUCH_UNIT,
            BUS_ERROR_UNIT_INACTIVE,
            SD_BUS_ERROR_NOT_SUPPORTED,
        ]) {
            log_debug_errno_field!(e, "Skipping freezer for '{name}': {e}");
            return Ok(false);
        }
        return Err(log_error_errno_field!(
            e.errno(),
            "Failed to {} unit '{name}': {e}",
            if freeze { "freeze" } else { "thaw" }
        ));
    }
    log_info!(
        "Successfully {} unit '{name}'.",
        if freeze { "froze" } else { "thawed" }
    );
    Ok(true)
}

pub fn unit_freezer_freeze(f: &UnitFreezer) -> Result<bool> {
    unit_freezer_action(f, true)
}

pub fn unit_freezer_thaw(f: &UnitFreezer) -> Result<bool> {
    unit_freezer_action(f, false)
}

#[cfg(test)]
#[path = "tests/bus_unit_util.rs"]
mod tests;
