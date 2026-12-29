//! `src/nspawn/nspawn-oci.c`: the config.json of an OCI bundle as settings.
//!
//! See the C file for the known problems of the specification. Not supported are apparmorProfile, SELinux
//! labels, hugepageLimits, network, rdma, intelRdt, swappiness, disableOOMKiller, kernel, kernelTCP and
//! leafWeight, control group paths that are no slices, propagation other than slave and shared, more than
//! one UID or GID mapping, ones that do not start at 0 in the container or differ from each other, and
//! rules for devices beyond what "DeviceAllow=" can express.

use nix::sys::stat::makedev;
use sd_basic::capability_util::{CAP_MASK_UNSET, CapabilityQuintet, capability_from_name};
use sd_basic::cgroup_util::{cg_path_get_slice, cg_slice_to_path};
use sd_basic::cpu_set_util::{CpuSet, parse_cpu_set};
use sd_basic::devnum_util::device_path_make_major_minor;
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_util::{path_equal, path_is_absolute, path_join, path_startswith};
use sd_basic::rlimit_util::rlimit_from_string;
use sd_basic::seccomp_bpf::{
    Compare, Condition, SCMP_ACT_ALLOW, SCMP_ACT_KILL_PROCESS, SCMP_ACT_KILL_THREAD, SCMP_ACT_LOG,
    SeccompFilter, scmp_act_errno,
};
use sd_basic::syscall_list::{NATIVE_ARCH, seccomp_syscall_resolve_name};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec};
use sd_basic::user_util::{GID_INVALID, UID_INVALID, uid_is_valid};
use sd_basic::{Errno, Result, log_error_errno, log_full};
use sd_bus::{Encode, Variant};
use sd_bus_shared::bus_util::bus_log_create_error;
use sd_device::devname_from_devnum;
use sd_shared::log_error_synthetic;
use sd_varlink::dispatch_table;
use sd_varlink::json::{
    self, DispatchField, DispatchFlags, DispatchFn, MANDATORY, PERMISSIVE, ParseFlags, Value,
    VariantType, dispatch_full, dispatch_path, dispatch_string, dispatch_strv,
    dispatch_strv_environment, dispatch_tristate, dispatch_uid_gid, json_log, json_log_errno,
    json_log_errno_field,
};

use crate::nspawn_mount::{CustomMount, CustomMountType};
use crate::nspawn_settings::{
    ConsoleMode, DeviceNode, LinkJournal, OciHook, ResolvConfMode, Settings, StartMode,
    TimezoneMode, UserNamespaceMode, settings_allocate_properties,
};

/// `return json_log(v, flags, SYNTHETIC_ERRNO(EINVAL), ...)`
macro_rules! refuse {
    ($v:expr, $flags:expr, $errno:ident, $($arg:tt)+) => {{
        json_log!($v, $flags, $($arg)+);
        return Err(Errno::$errno);
    }};
}

const OOM_SCORE_ADJ_MIN: i64 = -1000;
const OOM_SCORE_ADJ_MAX: i64 = 1000;

const CGROUP_WEIGHT_MIN: u64 = 1;
const CGROUP_WEIGHT_MAX: u64 = 10000;
const CGROUP_WEIGHT_DEFAULT: u64 = 100;
/// cpu.shares of cgroup v1
const CGROUP_CPU_SHARES: std::ops::RangeInclusive<u64> = 2..=262_144;
const CGROUP_CPU_SHARES_DEFAULT: u64 = 1024;
/// blkio.weight of cgroup v1
const CGROUP_BLKIO_WEIGHT: std::ops::RangeInclusive<u64> = 10..=1000;
const CGROUP_BLKIO_WEIGHT_DEFAULT: u64 = 500;

fn oci_unexpected<T>(name: &str, v: &Value, flags: DispatchFlags, _: &mut T) -> Result {
    refuse!(
        v,
        flags,
        EINVAL,
        "Unexpected OCI element '{name}' of type '{}'.",
        json::type_to_string(v)
    );
}

fn oci_unsupported<T>(name: &str, v: &Value, flags: DispatchFlags, _: &mut T) -> Result {
    refuse!(
        v,
        flags,
        EOPNOTSUPP,
        "Unsupported OCI element '{name}' of type '{}'.",
        json::type_to_string(v)
    );
}

fn oci_dispatch<T>(
    v: &Value,
    table: &[DispatchField<T>],
    flags: DispatchFlags,
    target: &mut T,
) -> Result {
    dispatch_full(v, table, Some(oci_unexpected), flags, target)?;
    Ok(())
}

/// A field that sets more than one member.
const fn whole<T>(
    name: &'static str,
    type_: VariantType,
    callback: DispatchFn<T>,
    flags: u32,
) -> DispatchField<T> {
    DispatchField {
        name,
        field_type: Some(type_),
        callback: Some(callback),
        flags: DispatchFlags::from_bits_truncate(flags),
    }
}

/// Of a value that the table has made sure is a string, number or list.
fn string(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn is_negative(v: &Value) -> bool {
    v.as_i64().is_some_and(|i| i < 0) || v.as_f64().is_some_and(|f| f < 0.0)
}

fn elements(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

/// If not specified or true the console is interactive or read-only, false is "pipe" mode.
fn oci_terminal(_name: &str, v: &Value, _flags: DispatchFlags, s: &mut Settings) -> Result {
    s.console_mode = if v.as_bool() == Some(true) {
        None
    } else {
        Some(ConsoleMode::Pipe)
    };
    Ok(())
}

fn oci_console_dimension(name: &str, v: &Value, flags: DispatchFlags, u: &mut u32) -> Result {
    let k = json::unsigned(v).unwrap_or_default();
    if k == 0 {
        refuse!(
            v,
            flags,
            ERANGE,
            "Console size field '{name}' is too small."
        );
    }
    // The kernel has 16 bits for each.
    if k > u16::MAX.into() {
        refuse!(
            v,
            flags,
            ERANGE,
            "Console size field '{name}' is too large."
        );
    }
    *u = k as u32;
    Ok(())
}

fn oci_console_size(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    static TABLE: &[DispatchField<Settings>] = dispatch_table! { Settings;
        "height", VariantType::Unsigned, oci_console_dimension, console_height, MANDATORY;
        "width",  VariantType::Unsigned, oci_console_dimension, console_width,  MANDATORY;
    };
    oci_dispatch(v, TABLE, flags, s)
}

fn oci_args(_name: &str, v: &Value, flags: DispatchFlags, value: &mut Vec<String>) -> Result {
    let l = json::variant_strv(v)
        .map_err(|e| json_log_errno!(v, flags, e, "Cannot parse arguments as list of strings"))?;
    if l.is_empty() {
        refuse!(v, flags, EINVAL, "Argument list empty, refusing.");
    }
    if l[0].is_empty() {
        refuse!(v, flags, EINVAL, "Executable name is empty, refusing.");
    }
    *value = l;
    Ok(())
}

struct RlimitData {
    type_: Option<u32>,
    soft: libc::rlim_t,
    hard: libc::rlim_t,
}

fn oci_rlimit_type(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    type_: &mut Option<u32>,
) -> Result {
    let s = string(v);
    let Some(z) = s.strip_prefix("RLIMIT_") else {
        refuse!(
            v,
            flags,
            EINVAL,
            "rlimit entry's name does not begin with 'RLIMIT_', refusing: {s}"
        );
    };
    *type_ = rlimit_from_string(z);
    if type_.is_none() {
        return Err(json_log_errno_field!(
            v,
            flags,
            Errno::EINVAL,
            "rlimit name unknown: {s}"
        ));
    }
    Ok(())
}

fn oci_rlimit_value(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    value: &mut libc::rlim_t,
) -> Result {
    *value = if is_negative(v) {
        libc::RLIM_INFINITY
    } else if let Some(u) = json::unsigned(v) {
        u
    } else {
        refuse!(v, flags, ERANGE, "rlimits limit not unsigned, refusing.");
    };
    Ok(())
}

fn oci_rlimits(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    static TABLE: &[DispatchField<RlimitData>] = dispatch_table! { RlimitData;
        "soft", VariantType::Number, oci_rlimit_value, soft,  MANDATORY;
        "hard", VariantType::Number, oci_rlimit_value, hard,  MANDATORY;
        "type", VariantType::String, oci_rlimit_type,  type_, MANDATORY;
    };
    for e in elements(v) {
        let mut data = RlimitData {
            type_: None,
            soft: libc::RLIM_INFINITY,
            hard: libc::RLIM_INFINITY,
        };
        oci_dispatch(e, TABLE, flags, &mut data)?;
        let Some(type_) = data.type_ else { continue };
        let limit = &mut s.rlimit[type_ as usize];
        if limit.is_some() {
            refuse!(
                v,
                flags,
                EINVAL,
                "rlimits array contains duplicate entry, refusing."
            );
        }
        *limit = Some(libc::rlimit {
            rlim_cur: data.soft,
            rlim_max: data.hard,
        });
    }
    Ok(())
}

fn oci_capability_array(_name: &str, v: &Value, flags: DispatchFlags, mask: &mut u64) -> Result {
    let mut m = 0;
    for e in elements(v) {
        let Some(n) = e.as_str() else {
            refuse!(
                v,
                flags,
                EINVAL,
                "Entry in capabilities array is not a string."
            );
        };
        let Ok(cap) = capability_from_name(n) else {
            refuse!(v, flags, EINVAL, "Unknown capability: {n}");
        };
        m |= 1 << cap;
    }
    *mask = if *mask == CAP_MASK_UNSET {
        m
    } else {
        *mask | m
    };
    Ok(())
}

fn oci_capabilities(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    static TABLE: &[DispatchField<CapabilityQuintet>] = dispatch_table! { CapabilityQuintet;
        "effective",   VariantType::Array, oci_capability_array, effective,   0;
        "bounding",    VariantType::Array, oci_capability_array, bounding,    0;
        "inheritable", VariantType::Array, oci_capability_array, inheritable, 0;
        "permitted",   VariantType::Array, oci_capability_array, permitted,   0;
        "ambient",     VariantType::Array, oci_capability_array, ambient,     0;
    };
    oci_dispatch(v, TABLE, flags, &mut s.full_capabilities)?;

    if s.full_capabilities.bounding != CAP_MASK_UNSET {
        s.capability = s.full_capabilities.bounding;
        s.drop_capability = !s.full_capabilities.bounding;
    }
    Ok(())
}

fn oci_oom_score_adj(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    oom_score_adjust: &mut Option<i32>,
) -> Result {
    let k = json::integer(v).unwrap_or_default();
    if !(OOM_SCORE_ADJ_MIN..=OOM_SCORE_ADJ_MAX).contains(&k) {
        refuse!(v, flags, EINVAL, "oomScoreAdj value out of range: {k}");
    }
    *oom_score_adjust = Some(k as i32);
    Ok(())
}

fn oci_supplementary_gids(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    gids: &mut Vec<libc::gid_t>,
) -> Result {
    for e in elements(v) {
        if json::unsigned(e).is_none() {
            refuse!(v, flags, EINVAL, "Supplementary GID entry is not a UID.");
        }
        let mut gid = GID_INVALID;
        dispatch_uid_gid(name, e, flags, &mut gid)?;
        gids.push(gid);
    }
    Ok(())
}

fn oci_user(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    static TABLE: &[DispatchField<Settings>] = dispatch_table! { Settings;
        "uid",            VariantType::Unsigned, dispatch_uid_gid,       uid,                MANDATORY;
        "gid",            VariantType::Unsigned, dispatch_uid_gid,       gid,                MANDATORY;
        "additionalGids", VariantType::Array,    oci_supplementary_gids, supplementary_gids, 0;
    };
    oci_dispatch(v, TABLE, flags, s)
}

fn oci_process(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    use VariantType as V;
    const TABLE: &[DispatchField<Settings>] = &[
        whole("terminal", V::Boolean, oci_terminal, 0),
        whole("consoleSize", V::Object, oci_console_size, 0),
        whole(
            "cwd",
            V::String,
            |n, v, f, s| dispatch_path(n, v, f, &mut s.working_directory),
            0,
        ),
        whole(
            "env",
            V::Array,
            |n, v, f, s| dispatch_strv_environment(n, v, f, &mut s.environment),
            0,
        ),
        whole(
            "args",
            V::Array,
            |n, v, f, s| oci_args(n, v, f, &mut s.parameters),
            0,
        ),
        whole("rlimits", V::Array, oci_rlimits, 0),
        whole("apparmorProfile", V::String, oci_unsupported, PERMISSIVE),
        whole("capabilities", V::Object, oci_capabilities, 0),
        whole(
            "noNewPrivileges",
            V::Boolean,
            |n, v, f, s| dispatch_tristate(n, v, f, &mut s.no_new_privileges),
            0,
        ),
        whole(
            "oomScoreAdj",
            V::Integer,
            |n, v, f, s| oci_oom_score_adj(n, v, f, &mut s.oom_score_adjust),
            0,
        ),
        whole("selinuxLabel", V::String, oci_unsupported, PERMISSIVE),
        whole("user", V::Object, oci_user, 0),
    ];
    oci_dispatch(v, TABLE, flags, s)
}

fn oci_root(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    static TABLE: &[DispatchField<Settings>] = dispatch_table! { Settings;
        "path",     VariantType::String,  dispatch_string,   root,      0;
        "readonly", VariantType::Boolean, dispatch_tristate, read_only, 0;
    };
    oci_dispatch(v, TABLE, flags, s)?;
    if let Some(root) = s.root.as_mut().filter(|r| !path_is_absolute(r)) {
        *root = path_join(&[s.bundle.as_deref().unwrap_or_default(), root]);
    }
    Ok(())
}

fn oci_hostname(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    hostname: &mut Option<String>,
) -> Result {
    let n = string(v);
    if !hostname_is_valid(n, ValidHostnameFlags::empty()) {
        refuse!(
            v,
            flags,
            EINVAL,
            "Hostname string is not a valid hostname: {n}"
        );
    }
    *hostname = Some(n.to_string());
    Ok(())
}

/// What we insist on mounting ourselves, whatever the bundle says.
fn oci_exclude_mount(path: &str) -> bool {
    [
        "/dev",
        "/dev/mqueue",
        "/dev/pts",
        "/dev/shm",
        "/proc",
        "/proc/acpi",
        "/proc/apm",
        "/proc/asound",
        "/proc/bus",
        "/proc/fs",
        "/proc/irq",
        "/proc/kallsyms",
        "/proc/kcore",
        "/proc/keys",
        "/proc/scsi",
        "/proc/sys",
        "/proc/sys/net",
        "/proc/sysrq-trigger",
        "/proc/timer_list",
        "/run",
        "/sys",
        "/sys/fs/selinux",
        "/tmp",
    ]
    .iter()
    .any(|p| path_equal(p, path))
        || path_startswith(path, "/sys/fs/cgroup").is_some()
}

#[derive(Default)]
struct OciMountData {
    destination: Option<String>,
    source: Option<String>,
    type_: Option<String>,
    options: Option<Vec<String>>,
}

fn oci_mount_options(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    l: &mut Option<Vec<String>>,
) -> Result {
    dispatch_strv(name, v, flags, l.get_or_insert_default())
}

fn oci_mounts(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    static TABLE: &[DispatchField<OciMountData>] = dispatch_table! { OciMountData;
        "destination", VariantType::String, dispatch_path,     destination, MANDATORY;
        "source",      VariantType::String, dispatch_string,   source,      0;
        "options",     VariantType::Array,  oci_mount_options, options,     0;
        "type",        VariantType::String, dispatch_string,   type_,       0;
    };
    for e in elements(v) {
        let mut data = OciMountData::default();
        oci_dispatch(e, TABLE, flags, &mut data)?;
        let destination = data.destination.unwrap_or_default();
        if !path_is_absolute(&destination) {
            refuse!(
                e,
                flags,
                EINVAL,
                "Mount destination not an absolute path: {destination}"
            );
        }
        if oci_exclude_mount(&destination) {
            continue;
        }

        let mut source = data.source;
        let mut type_argument = data.type_;
        let mut type_ = CustomMountType::Arbitrary;
        if type_argument.as_deref().is_none_or(|t| t == "bind") {
            if let Some(source) = source.as_mut().filter(|s| !path_is_absolute(s)) {
                *source = path_join(&[s.bundle.as_deref().unwrap_or_default(), source]);
            }
            type_argument = None;
            type_ = CustomMountType::Bind;
        }
        s.custom_mounts.push(CustomMount {
            source,
            options: data.options.map(|o| o.join(",")),
            type_argument,
            ..CustomMount::new(type_, destination)
        });
    }
    Ok(())
}

#[derive(Default)]
struct NamespaceData {
    type_: i32,
    path: Option<String>,
}

fn oci_namespace_type(_name: &str, v: &Value, flags: DispatchFlags, nsflags: &mut i32) -> Result {
    // The names are not all the same as the kernel's.
    *nsflags = match string(v) {
        "pid" => libc::CLONE_NEWPID,
        "network" => libc::CLONE_NEWNET,
        "mount" => libc::CLONE_NEWNS,
        "ipc" => libc::CLONE_NEWIPC,
        "uts" => libc::CLONE_NEWUTS,
        "user" => libc::CLONE_NEWUSER,
        "cgroup" => libc::CLONE_NEWCGROUP,
        n => refuse!(v, flags, EINVAL, "Unknown namespace type, refusing: {n}"),
    };
    Ok(())
}

fn oci_namespaces(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    static TABLE: &[DispatchField<NamespaceData>] = dispatch_table! { NamespaceData;
        "type", VariantType::String, oci_namespace_type, type_, MANDATORY;
        "path", VariantType::String, dispatch_path,      path,  0;
    };
    let mut n = 0;
    for e in elements(v) {
        let mut data = NamespaceData::default();
        oci_dispatch(e, TABLE, flags, &mut data)?;

        if let Some(path) = data.path {
            if data.type_ != libc::CLONE_NEWNET {
                refuse!(
                    e,
                    flags,
                    EOPNOTSUPP,
                    "Specifying namespace path for non-network namespace is not supported."
                );
            }
            if s.network_namespace_path.is_some() {
                refuse!(
                    e,
                    flags,
                    EINVAL,
                    "Network namespace path specified more than once, refusing."
                );
            }
            s.network_namespace_path = Some(path);
        }
        if n & data.type_ != 0 {
            refuse!(
                e,
                flags,
                EINVAL,
                "Duplicate namespace specification, refusing."
            );
        }
        n |= data.type_;
    }

    if n & libc::CLONE_NEWNS == 0 {
        refuse!(
            v,
            flags,
            EOPNOTSUPP,
            "Containers without a mount namespace aren't supported."
        );
    }

    s.private_network = Some(n & libc::CLONE_NEWNET != 0);
    s.userns_mode = Some(if n & libc::CLONE_NEWUSER != 0 {
        UserNamespaceMode::Fixed
    } else {
        UserNamespaceMode::No
    });
    s.use_cgns = Some(n & libc::CLONE_NEWCGROUP != 0);
    s.clone_ns_flags = Some(n & (libc::CLONE_NEWIPC | libc::CLONE_NEWPID | libc::CLONE_NEWUTS));
    Ok(())
}

/// Not the same as a UID: `UID_INVALID` is nothing special, but 0 makes no sense.
fn oci_uid_gid_range(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    uid: &mut libc::uid_t,
) -> Result {
    let k = json::unsigned(v).unwrap_or_default();
    match u32::try_from(k) {
        Err(_) => refuse!(v, flags, ERANGE, "UID/GID out of range: {k}"),
        Ok(0) => refuse!(v, flags, ERANGE, "UID/GID range can't be zero."),
        Ok(u) => *uid = u,
    }
    Ok(())
}

struct MappingData {
    host_id: libc::uid_t,
    container_id: libc::uid_t,
    range: libc::uid_t,
}

fn oci_uid_gid_mappings(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    static TABLE: &[DispatchField<MappingData>] = dispatch_table! { MappingData;
        "containerID", VariantType::Unsigned, dispatch_uid_gid,  container_id, MANDATORY;
        "hostID",      VariantType::Unsigned, dispatch_uid_gid,  host_id,      MANDATORY;
        "size",        VariantType::Unsigned, oci_uid_gid_range, range,        MANDATORY;
    };
    let e = match elements(v) {
        [] => return Ok(()),
        [e] => e,
        _ => refuse!(
            v,
            flags,
            EOPNOTSUPP,
            "UID/GID mappings with more than one entry are not supported."
        ),
    };
    let mut data = MappingData {
        host_id: UID_INVALID,
        container_id: UID_INVALID,
        range: 0,
    };
    oci_dispatch(e, TABLE, flags, &mut data)?;
    debug_assert!(
        uid_is_valid(data.host_id) && uid_is_valid(data.container_id),
        "dispatch_uid_gid() refuses invalid ones"
    );

    if data.range > u32::MAX - data.host_id || data.range > u32::MAX - data.container_id {
        refuse!(
            v,
            flags,
            EINVAL,
            "UID/GID range goes beyond UID/GID validity range, refusing."
        );
    }
    if data.container_id != 0 {
        refuse!(
            v,
            flags,
            EOPNOTSUPP,
            "UID/GID mappings with a non-zero container base are not supported."
        );
    }
    if data.range < 0x10000 {
        json_log!(
            v,
            flags | DispatchFlags::WARNING,
            "UID/GID mapping with less than 65536 UID/GIDS set up, you are looking for trouble."
        );
    }
    if s.uid_range != UID_INVALID && (s.uid_shift != data.host_id || s.uid_range != data.range) {
        refuse!(
            v,
            flags,
            EOPNOTSUPP,
            "Non-matching UID and GID mappings are not supported."
        );
    }
    s.uid_shift = data.host_id;
    s.uid_range = data.range;
    Ok(())
}

fn oci_device_type(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    mode: &mut libc::mode_t,
) -> Result {
    let kind = match string(v) {
        "c" | "u" => libc::S_IFCHR,
        "b" => libc::S_IFBLK,
        "p" => libc::S_IFIFO,
        t => refuse!(v, flags, EINVAL, "Unknown device type: {t}"),
    };
    *mode = *mode & !libc::S_IFMT | kind;
    Ok(())
}

/// 12 bits for the major and 20 for the minor number.
fn oci_device_major(_name: &str, v: &Value, flags: DispatchFlags, u: &mut u32) -> Result {
    let k = json::unsigned(v).unwrap_or_default();
    if k >= 1 << 12 {
        refuse!(v, flags, ERANGE, "Device major {k} out of range.");
    }
    *u = k as u32;
    Ok(())
}

fn oci_device_minor(_name: &str, v: &Value, flags: DispatchFlags, u: &mut u32) -> Result {
    let k = json::unsigned(v).unwrap_or_default();
    if k >= 1 << 20 {
        refuse!(v, flags, ERANGE, "Device minor {k} out of range.");
    }
    *u = k as u32;
    Ok(())
}

fn oci_device_file_mode(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    mode: &mut libc::mode_t,
) -> Result {
    let k = json::unsigned(v).unwrap_or_default();
    if k & !0o7777 != 0 {
        refuse!(v, flags, ERANGE, "fileMode out of range, refusing.");
    }
    *mode = *mode & !0o7777 | k as libc::mode_t;
    Ok(())
}

/// The path of a `DeviceNode` is no `Option`.
fn oci_device_path(name: &str, v: &Value, flags: DispatchFlags, path: &mut String) -> Result {
    let mut p = None;
    dispatch_path(name, v, flags, &mut p)?;
    *path = p.unwrap_or_default();
    Ok(())
}

fn oci_devices(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    static TABLE: &[DispatchField<DeviceNode>] = dispatch_table! { DeviceNode;
        "type",     VariantType::String,   oci_device_type,      mode,  MANDATORY;
        "path",     VariantType::String,   oci_device_path,      path,  MANDATORY;
        "major",    VariantType::Unsigned, oci_device_major,     major, 0;
        "minor",    VariantType::Unsigned, oci_device_minor,     minor, 0;
        "fileMode", VariantType::Unsigned, oci_device_file_mode, mode,  0;
        "uid",      VariantType::Unsigned, dispatch_uid_gid,     uid,   0;
        "gid",      VariantType::Unsigned, dispatch_uid_gid,     gid,   0;
    };
    for e in elements(v) {
        let mut node = DeviceNode {
            path: String::new(),
            major: u32::MAX,
            minor: u32::MAX,
            mode: 0o644,
            uid: UID_INVALID,
            gid: GID_INVALID,
        };
        oci_dispatch(e, TABLE, flags, &mut node)?;

        if matches!(node.mode & libc::S_IFMT, libc::S_IFCHR | libc::S_IFBLK) {
            let (major, minor) = (node.major, node.minor);
            if major == u32::MAX || minor == u32::MAX {
                refuse!(
                    e,
                    flags,
                    EINVAL,
                    "Major/minor required when device node is device node."
                );
            }
            match devname_from_devnum(node.mode, makedev(major.into(), minor.into())) {
                Ok(path) if oci_implicit_device(&path) => {
                    json_log!(
                        e,
                        flags | DispatchFlags::DEBUG,
                        "Ignoring devices item for device '{path}', as it is implicitly created anyway."
                    );
                    continue;
                }
                Ok(_) => {}
                Err(errno) => {
                    json_log_errno!(
                        e,
                        flags | DispatchFlags::DEBUG,
                        errno,
                        "Failed to resolve device node {major}:{minor}, ignoring"
                    );
                }
            }
        }
        s.extra_nodes.push(node);
    }
    Ok(())
}

fn oci_implicit_device(path: &str) -> bool {
    [
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/random",
        "/dev/urandom",
        "/dev/tty",
        "/dev/net/tun",
        "/dev/ptmx",
        "/dev/pts/ptmx",
        "/dev/console",
    ]
    .iter()
    .any(|p| path_equal(p, path))
}

/// Only a path that stands for a slice.
fn oci_cgroups_path(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    let p = string(v);
    let log = |e: Errno, message: String| json_log_errno!(v, flags, e, "{message}");
    let slice = cg_path_get_slice(p).map_err(|e| {
        log(
            e,
            format!("Couldn't derive slice unit name from path '{p}'"),
        )
    })?;
    let backwards = cg_slice_to_path(&slice).map_err(|e| {
        log(
            e,
            format!("Couldn't convert slice unit name '{slice}' back to path"),
        )
    })?;
    if !path_equal(&backwards, p) {
        refuse!(
            v,
            flags,
            EINVAL,
            "Control group path '{p}' does not refer to slice unit, refusing."
        );
    }
    s.slice = Some(slice);
    Ok(())
}

/// Adds a property of the scope unit.
fn append_property<T: Encode>(s: &mut Settings, name: &str, value: T) -> Result {
    settings_allocate_properties(s)
        .append(&(name, Variant(value)))
        .map_err(bus_log_create_error)
}

struct DeviceData {
    allow: bool,
    r: bool,
    w: bool,
    m: bool,
    /// 0 for both.
    type_: libc::mode_t,
    /// `u32::MAX` for all.
    major: u32,
    minor: u32,
}

impl Default for DeviceData {
    fn default() -> Self {
        Self {
            allow: false,
            r: false,
            w: false,
            m: false,
            type_: 0,
            major: u32::MAX,
            minor: u32::MAX,
        }
    }
}

impl DeviceData {
    /// For DeviceAllow=
    fn pattern(&self) -> Result<String> {
        if self.minor != u32::MAX {
            return device_path_make_major_minor(
                self.type_,
                makedev(self.major.into(), self.minor.into()),
            );
        }
        let t = if self.type_ == libc::S_IFBLK {
            "block"
        } else {
            "char"
        };
        Ok(if self.major == u32::MAX {
            format!("{t}-*")
        } else {
            format!("{t}-{}", self.major)
        })
    }

    fn access(&self) -> String {
        [(self.r, 'r'), (self.w, 'w'), (self.m, 'm')]
            .iter()
            .filter(|a| a.0)
            .map(|a| a.1)
            .collect()
    }
}

fn oci_cgroup_device_type(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    mode: &mut libc::mode_t,
) -> Result {
    *mode = match string(v) {
        "c" => libc::S_IFCHR,
        "b" => libc::S_IFBLK,
        n => refuse!(v, flags, EINVAL, "Control group device type unknown: {n}"),
    };
    Ok(())
}

fn oci_cgroup_device_access(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    d: &mut DeviceData,
) -> Result {
    let s = string(v);
    if let Some(c) = s.chars().find(|c| !"rwm".contains(*c)) {
        refuse!(v, flags, EINVAL, "Unknown device access character '{c}'.");
    }
    (d.r, d.w, d.m) = (s.contains('r'), s.contains('w'), s.contains('m'));
    Ok(())
}

fn oci_cgroup_devices(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    const TABLE: &[DispatchField<DeviceData>] = &[
        whole(
            "allow",
            VariantType::Boolean,
            |n, v, f, d| json::dispatch_bool(n, v, f, &mut d.allow),
            MANDATORY,
        ),
        whole(
            "type",
            VariantType::String,
            |n, v, f, d| oci_cgroup_device_type(n, v, f, &mut d.type_),
            0,
        ),
        whole(
            "major",
            VariantType::Unsigned,
            |n, v, f, d| oci_device_major(n, v, f, &mut d.major),
            0,
        ),
        whole(
            "minor",
            VariantType::Unsigned,
            |n, v, f, d| oci_device_minor(n, v, f, &mut d.minor),
            0,
        ),
        whole("access", VariantType::String, oci_cgroup_device_access, 0),
    ];
    let mut list = Vec::new();
    let mut noop = false;
    for e in elements(v) {
        let mut data = DeviceData::default();
        oci_dispatch(e, TABLE, flags, &mut data)?;
        let all = data.r && data.w && data.m;

        if !data.allow {
            // Our list is empty at the beginning, and allow and deny are about adding to it and removing
            // from it, so there is nothing to remove. The rule that takes the default of the kernel away
            // is usual, all others are worth a message.
            if !all || data.type_ != 0 || data.major != u32::MAX || data.minor != u32::MAX {
                json_log!(
                    v,
                    flags | DispatchFlags::WARNING,
                    "Devices cgroup allow list with arbitrary 'allow' entries not supported, ignoring."
                );
            }
            continue;
        }

        if !data.r && !data.w && !data.m {
            json_log!(
                v,
                flags | DispatchFlags::LOG,
                "Device cgroup allow list entry with no effect found, ignoring."
            );
            continue;
        }
        if data.minor != u32::MAX && data.major == u32::MAX {
            refuse!(
                v,
                flags,
                EOPNOTSUPP,
                "Device cgroup allow list entries with minors but no majors not supported."
            );
        }
        if data.major != u32::MAX && data.type_ == 0 {
            refuse!(
                v,
                flags,
                EOPNOTSUPP,
                "Device cgroup allow list entries with majors but no device node type not supported."
            );
        }
        if data.type_ == 0 {
            if !all {
                refuse!(
                    v,
                    flags,
                    EOPNOTSUPP,
                    "Device cgroup allow list entries with no type not supported."
                );
            }
            // Everything is allowed.
            noop = true;
        }
        list.push(data);
    }
    if noop {
        return Ok(());
    }

    let patterns = list
        .iter()
        .map(|d| Ok((d.pattern()?, d.access())))
        .collect::<Result<Vec<_>>>()?;
    append_property(s, "DeviceAllow", patterns)
}

/// `u64::MAX` for no limit, which is a negative number in the file.
fn oci_cgroup_memory_limit(_name: &str, v: &Value, flags: DispatchFlags, m: &mut u64) -> Result {
    if is_negative(v) {
        *m = u64::MAX;
        return Ok(());
    }
    let Some(k) = json::unsigned(v) else {
        refuse!(v, flags, EINVAL, "Memory limit is not an unsigned integer.");
    };
    if k == u64::MAX {
        refuse!(v, flags, ERANGE, "Memory limit too large: {k}");
    }
    *m = k;
    Ok(())
}

struct MemoryData {
    limit: u64,
    reservation: u64,
    swap: u64,
}

fn oci_cgroup_memory(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    use VariantType as V;
    const TABLE: &[DispatchField<MemoryData>] = &[
        whole(
            "limit",
            V::Number,
            |n, v, f, d| oci_cgroup_memory_limit(n, v, f, &mut d.limit),
            0,
        ),
        whole(
            "reservation",
            V::Number,
            |n, v, f, d| oci_cgroup_memory_limit(n, v, f, &mut d.reservation),
            0,
        ),
        whole(
            "swap",
            V::Number,
            |n, v, f, d| oci_cgroup_memory_limit(n, v, f, &mut d.swap),
            0,
        ),
        whole("kernel", V::Number, oci_unsupported, PERMISSIVE),
        whole("kernelTCP", V::Number, oci_unsupported, PERMISSIVE),
        // Misspelt, for compatibility.
        whole("swapiness", V::Number, oci_unsupported, PERMISSIVE),
        whole("swappiness", V::Number, oci_unsupported, PERMISSIVE),
        whole("disableOOMKiller", V::Boolean, oci_unsupported, PERMISSIVE),
    ];
    let mut data = MemoryData {
        limit: u64::MAX,
        reservation: u64::MAX,
        swap: u64::MAX,
    };
    oci_dispatch(v, TABLE, flags, &mut data)?;

    if data.swap != u64::MAX {
        // Their limit is for memory and swap together, ours for swap alone.
        let ignored = |why: &str| json_log!(v, flags | DispatchFlags::LOG, "{why}, ignoring.");
        if data.limit == u64::MAX {
            ignored("swap limit without memory limit is not supported");
        } else if data.swap < data.limit {
            ignored("swap limit is below memory limit");
        } else {
            append_property(s, "MemorySwapMax", data.swap - data.limit)?;
        }
    }
    if data.limit != u64::MAX {
        append_property(s, "MemoryMax", data.limit)?;
    }
    if data.reservation != u64::MAX {
        append_property(s, "MemoryLow", data.reservation)?;
    }
    Ok(())
}

/// From the scale of cgroup v1 to that of v2.
fn to_cgroup_weight(value: u64, default: u64) -> u64 {
    (value * CGROUP_WEIGHT_DEFAULT / default).clamp(CGROUP_WEIGHT_MIN, CGROUP_WEIGHT_MAX)
}

struct CpuData {
    weight: u64,
    quota: u64,
    period: u64,
    cpu_set: CpuSet,
}

fn oci_cgroup_cpu_shares(_name: &str, v: &Value, flags: DispatchFlags, u: &mut u64) -> Result {
    let k = json::unsigned(v).unwrap_or_default();
    if !CGROUP_CPU_SHARES.contains(&k) {
        refuse!(v, flags, ERANGE, "shares value out of range.");
    }
    *u = to_cgroup_weight(k, CGROUP_CPU_SHARES_DEFAULT);
    Ok(())
}

fn oci_cgroup_cpu_quota(_name: &str, v: &Value, flags: DispatchFlags, u: &mut u64) -> Result {
    let k = json::unsigned(v).unwrap_or_default();
    if k == 0 || k == u64::MAX {
        refuse!(v, flags, ERANGE, "period/quota value out of range.");
    }
    *u = k;
    Ok(())
}

fn oci_cgroup_cpu_cpus(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    cpu_set: &mut CpuSet,
) -> Result {
    let n = string(v);
    *cpu_set = parse_cpu_set(n).map_err(|e| {
        json_log_errno_field!(v, flags, e, "Failed to parse CPU set specification: {n}")
    })?;
    Ok(())
}

fn oci_cgroup_cpu(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    use VariantType as V;
    const TABLE: &[DispatchField<CpuData>] = &[
        whole(
            "shares",
            V::Unsigned,
            |n, v, f, d| oci_cgroup_cpu_shares(n, v, f, &mut d.weight),
            0,
        ),
        whole(
            "quota",
            V::Unsigned,
            |n, v, f, d| oci_cgroup_cpu_quota(n, v, f, &mut d.quota),
            0,
        ),
        whole(
            "period",
            V::Unsigned,
            |n, v, f, d| oci_cgroup_cpu_quota(n, v, f, &mut d.period),
            0,
        ),
        whole("realtimeRuntime", V::Unsigned, oci_unsupported, 0),
        whole("realtimePeriod", V::Unsigned, oci_unsupported, 0),
        whole(
            "cpus",
            V::String,
            |n, v, f, d| oci_cgroup_cpu_cpus(n, v, f, &mut d.cpu_set),
            0,
        ),
        whole("mems", V::String, oci_unsupported, 0),
    ];
    let mut data = CpuData {
        weight: u64::MAX,
        quota: u64::MAX,
        period: u64::MAX,
        cpu_set: CpuSet::default(),
    };
    oci_dispatch(v, TABLE, flags, &mut data)?;

    s.cpu_set = data.cpu_set;
    if data.weight != u64::MAX {
        append_property(s, "CPUWeight", data.weight)?;
    }
    match (data.quota != u64::MAX, data.period != u64::MAX) {
        (true, true) => {
            append_property(
                s,
                "CPUQuotaPerSecUSec",
                data.quota.wrapping_mul(USEC_PER_SEC) / data.period,
            )?;
            append_property(s, "CPUQuotaPeriodUSec", data.period)?;
        }
        (false, false) => {}
        _ => refuse!(v, flags, EINVAL, "CPU quota and period not used together."),
    }
    Ok(())
}

fn oci_cgroup_block_io_weight(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Settings,
) -> Result {
    let k = json::unsigned(v).unwrap_or_default();
    if !CGROUP_BLKIO_WEIGHT.contains(&k) {
        refuse!(v, flags, ERANGE, "Block I/O weight out of range.");
    }
    append_property(
        s,
        "IOWeight",
        to_cgroup_weight(k, CGROUP_BLKIO_WEIGHT_DEFAULT),
    )
}

/// A number for a block device.
struct BlockDeviceData {
    major: u32,
    minor: u32,
    value: u64,
}

impl BlockDeviceData {
    fn dispatch(
        v: &Value,
        table: &[DispatchField<Self>],
        flags: DispatchFlags,
        value: u64,
    ) -> Result<Self> {
        let mut data = Self {
            major: u32::MAX,
            minor: u32::MAX,
            value,
        };
        oci_dispatch(v, table, flags, &mut data)?;
        Ok(data)
    }

    fn path(&self, v: &Value, flags: DispatchFlags) -> Result<String> {
        device_path_make_major_minor(libc::S_IFBLK, makedev(self.major.into(), self.minor.into()))
            .map_err(|e| json_log_errno!(v, flags, e, "Failed to build device path"))
    }
}

fn oci_cgroup_block_io_weight_device(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Settings,
) -> Result {
    use VariantType as V;
    const TABLE: &[DispatchField<BlockDeviceData>] = &[
        whole(
            "major",
            V::Unsigned,
            |n, v, f, d| oci_device_major(n, v, f, &mut d.major),
            MANDATORY,
        ),
        whole(
            "minor",
            V::Unsigned,
            |n, v, f, d| oci_device_minor(n, v, f, &mut d.minor),
            MANDATORY,
        ),
        whole(
            "weight",
            V::Unsigned,
            |n, v, f, d| json::dispatch_uint64(n, v, f, &mut d.value),
            0,
        ),
        whole("leafWeight", V::Integer, oci_unsupported, PERMISSIVE),
    ];
    for e in elements(v) {
        let data = BlockDeviceData::dispatch(e, TABLE, flags, u64::MAX)?;
        if data.value == u64::MAX {
            continue;
        }
        if !CGROUP_BLKIO_WEIGHT.contains(&data.value) {
            refuse!(v, flags, ERANGE, "Block I/O device weight out of range.");
        }
        let weight = to_cgroup_weight(data.value, CGROUP_BLKIO_WEIGHT_DEFAULT);
        append_property(s, "IODeviceWeight", [(data.path(v, flags)?, weight)])?;
    }
    Ok(())
}

fn oci_cgroup_block_io_throttle(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Settings,
) -> Result {
    use VariantType as V;
    const TABLE: &[DispatchField<BlockDeviceData>] = &[
        whole(
            "major",
            V::Unsigned,
            |n, v, f, d| oci_device_major(n, v, f, &mut d.major),
            MANDATORY,
        ),
        whole(
            "minor",
            V::Unsigned,
            |n, v, f, d| oci_device_minor(n, v, f, &mut d.minor),
            MANDATORY,
        ),
        whole(
            "rate",
            V::Unsigned,
            |n, v, f, d| json::dispatch_uint64(n, v, f, &mut d.value),
            MANDATORY,
        ),
    ];
    let pname = match name {
        "throttleReadBpsDevice" => "IOReadBandwidthMax",
        "throttleWriteBpsDevice" => "IOWriteBandwidthMax",
        "throttleReadIOPSDevice" => "IOReadIOPSMax",
        _ => "IOWriteIOPSMax",
    };
    for e in elements(v) {
        let data = BlockDeviceData::dispatch(e, TABLE, flags, 0)?;
        if data.value == u64::MAX {
            refuse!(v, flags, ERANGE, "Block I/O device rate out of range.");
        }
        append_property(s, pname, [(data.path(v, flags)?, data.value)])?;
    }
    Ok(())
}

fn oci_cgroup_block_io(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    use VariantType as V;
    const TABLE: &[DispatchField<Settings>] = &[
        whole("weight", V::Unsigned, oci_cgroup_block_io_weight, 0),
        whole("leafWeight", V::Unsigned, oci_unsupported, PERMISSIVE),
        whole(
            "weightDevice",
            V::Array,
            oci_cgroup_block_io_weight_device,
            0,
        ),
        whole(
            "throttleReadBpsDevice",
            V::Array,
            oci_cgroup_block_io_throttle,
            0,
        ),
        whole(
            "throttleWriteBpsDevice",
            V::Array,
            oci_cgroup_block_io_throttle,
            0,
        ),
        whole(
            "throttleReadIOPSDevice",
            V::Array,
            oci_cgroup_block_io_throttle,
            0,
        ),
        whole(
            "throttleWriteIOPSDevice",
            V::Array,
            oci_cgroup_block_io_throttle,
            0,
        ),
    ];
    oci_dispatch(v, TABLE, flags, s)
}

fn oci_pids_limit(_name: &str, v: &Value, flags: DispatchFlags, m: &mut u64) -> Result {
    *m = if is_negative(v) {
        u64::MAX
    } else if let Some(m) = json::unsigned(v) {
        m
    } else {
        refuse!(
            v,
            flags,
            EINVAL,
            "pids limit not unsigned integer, refusing."
        );
    };
    Ok(())
}

fn oci_cgroup_pids(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    const TABLE: &[DispatchField<u64>] = &[whole(
        "limit",
        VariantType::Number,
        oci_pids_limit,
        MANDATORY,
    )];
    let mut m = u64::MAX;
    oci_dispatch(v, TABLE, flags, &mut m)?;
    append_property(s, "TasksMax", m)
}

fn oci_resources(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    use VariantType as V;
    const TABLE: &[DispatchField<Settings>] = &[
        whole("devices", V::Array, oci_cgroup_devices, 0),
        whole("memory", V::Object, oci_cgroup_memory, 0),
        whole("cpu", V::Object, oci_cgroup_cpu, 0),
        whole("blockIO", V::Object, oci_cgroup_block_io, 0),
        whole("hugepageLimits", V::Array, oci_unsupported, 0),
        whole("network", V::Object, oci_unsupported, 0),
        whole("pids", V::Object, oci_cgroup_pids, 0),
        whole("rdma", V::Object, oci_unsupported, 0),
    ];
    oci_dispatch(v, TABLE, flags, s)
}

/// Stricter than systemd-sysctl, which inherited from the old tool that slashes and dots may be swapped.
fn sysctl_key_valid(s: &str) -> bool {
    s.bytes().all(|b| b > b' ' && b < 127 && b != b'/') && s.split('.').all(|part| !part.is_empty())
}

fn oci_sysctl(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    for (k, w) in v.as_object().into_iter().flatten() {
        let Some(m) = w.as_str() else {
            refuse!(
                v,
                flags,
                EINVAL,
                "sysctl parameter is not a string, refusing."
            );
        };
        if !sysctl_key_valid(k) {
            refuse!(v, flags, EINVAL, "sysctl key invalid, refusing: {k}");
        }
        s.sysctl.extend([k.clone(), m.to_string()]);
    }
    Ok(())
}

fn oci_seccomp_action_from_string(name: &str) -> Option<u32> {
    const SCMP_ACT_TRAP: u32 = 0x0003_0000;
    Some(match name {
        "SCMP_ACT_ALLOW" => SCMP_ACT_ALLOW,
        // Which error is not documented, but this one is apparently expected.
        "SCMP_ACT_ERRNO" => scmp_act_errno(libc::EPERM),
        "SCMP_ACT_KILL" | "SCMP_ACT_KILL_THREAD" => SCMP_ACT_KILL_THREAD,
        "SCMP_ACT_KILL_PROCESS" => SCMP_ACT_KILL_PROCESS,
        "SCMP_ACT_LOG" => SCMP_ACT_LOG,
        "SCMP_ACT_TRAP" => SCMP_ACT_TRAP,
        // SCMP_ACT_TRACE needs somebody who traces.
        _ => return None,
    })
}

fn oci_seccomp_arch_from_string(name: &str) -> Option<u32> {
    use sd_basic::syscall_list::*;
    Some(match name {
        "SCMP_ARCH_AARCH64" => SCMP_ARCH_AARCH64,
        "SCMP_ARCH_ARM" => SCMP_ARCH_ARM,
        "SCMP_ARCH_LOONGARCH64" => SCMP_ARCH_LOONGARCH64,
        "SCMP_ARCH_MIPS" => SCMP_ARCH_MIPS,
        "SCMP_ARCH_MIPS64" => SCMP_ARCH_MIPS64,
        "SCMP_ARCH_MIPS64N32" => SCMP_ARCH_MIPS64N32,
        "SCMP_ARCH_MIPSEL" => SCMP_ARCH_MIPSEL,
        "SCMP_ARCH_MIPSEL64" => SCMP_ARCH_MIPSEL64,
        "SCMP_ARCH_MIPSEL64N32" => SCMP_ARCH_MIPSEL64N32,
        "SCMP_ARCH_NATIVE" => NATIVE_ARCH,
        "SCMP_ARCH_PARISC" => SCMP_ARCH_PARISC,
        "SCMP_ARCH_PARISC64" => SCMP_ARCH_PARISC64,
        "SCMP_ARCH_PPC" => SCMP_ARCH_PPC,
        "SCMP_ARCH_PPC64" => SCMP_ARCH_PPC64,
        "SCMP_ARCH_PPC64LE" => SCMP_ARCH_PPC64LE,
        "SCMP_ARCH_RISCV64" => SCMP_ARCH_RISCV64,
        "SCMP_ARCH_S390" => SCMP_ARCH_S390,
        "SCMP_ARCH_S390X" => SCMP_ARCH_S390X,
        "SCMP_ARCH_X32" => SCMP_ARCH_X32,
        "SCMP_ARCH_X86" => SCMP_ARCH_X86,
        "SCMP_ARCH_X86_64" => SCMP_ARCH_X86_64,
        _ => return None,
    })
}

type CompareFn = fn(u64, u64) -> Compare;

fn oci_seccomp_compare_from_string(name: &str) -> Option<CompareFn> {
    Some(match name {
        "SCMP_CMP_NE" => |a, _| Compare::Ne(a),
        "SCMP_CMP_LT" => |a, _| Compare::Lt(a),
        "SCMP_CMP_LE" => |a, _| Compare::Le(a),
        "SCMP_CMP_EQ" => |a, _| Compare::Eq(a),
        "SCMP_CMP_GE" => |a, _| Compare::Ge(a),
        "SCMP_CMP_GT" => |a, _| Compare::Gt(a),
        "SCMP_CMP_MASKED_EQ" => Compare::MaskedEq,
        _ => return None,
    })
}

fn oci_seccomp_archs(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    sc: &mut SeccompFilter,
) -> Result {
    for e in elements(v) {
        let Some(name) = e.as_str() else {
            refuse!(e, flags, EINVAL, "Architecture entry is not a string.");
        };
        let Some(a) = oci_seccomp_arch_from_string(name) else {
            let e = json_log_errno_field!(e, flags, Errno::EINVAL, "Unknown architecture: {name}");
            return Err(e);
        };
        sc.add_arch(a);
    }
    Ok(())
}

#[derive(Default)]
struct SyscallRule {
    names: Vec<String>,
    action: u32,
    arguments: Vec<Condition>,
}

fn oci_seccomp_action(_name: &str, v: &Value, flags: DispatchFlags, action: &mut u32) -> Result {
    let s = string(v);
    let Some(a) = oci_seccomp_action_from_string(s) else {
        let what = "Unknown system call action";
        return Err(json_log_errno!(v, flags, Errno::EINVAL, "{what} '{s}'"));
    };
    *action = a;
    Ok(())
}

#[derive(Default)]
struct ArgCmp {
    arg: u32,
    datum_a: u64,
    datum_b: Option<u64>,
    op: Option<CompareFn>,
}

fn oci_seccomp_op(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    op: &mut Option<CompareFn>,
) -> Result {
    let s = string(v);
    *op = oci_seccomp_compare_from_string(s);
    if op.is_none() {
        let what = "Unknown seccomp operator";
        return Err(json_log_errno!(v, flags, Errno::EINVAL, "{what} '{s}'"));
    }
    Ok(())
}

fn oci_seccomp_args(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    arguments: &mut Vec<Condition>,
) -> Result {
    use VariantType as V;
    const TABLE: &[DispatchField<ArgCmp>] = &[
        whole(
            "index",
            V::Unsigned,
            |n, v, f, a| json::dispatch_uint32(n, v, f, &mut a.arg),
            MANDATORY,
        ),
        whole(
            "value",
            V::Unsigned,
            |n, v, f, a| json::dispatch_uint64(n, v, f, &mut a.datum_a),
            MANDATORY,
        ),
        whole(
            "valueTwo",
            V::Unsigned,
            |n, v, f, a| json::dispatch_uint64(n, v, f, a.datum_b.get_or_insert_default()),
            0,
        ),
        whole(
            "op",
            V::String,
            |n, v, f, a| oci_seccomp_op(n, v, f, &mut a.op),
            MANDATORY,
        ),
    ];
    for e in elements(v) {
        let mut p = ArgCmp::default();
        oci_dispatch(e, TABLE, flags, &mut p)?;
        let Some(op) = p.op else { continue };
        let compare = op(p.datum_a, p.datum_b.unwrap_or_default());
        // Not an error: buildah for example gives only one value where there should be two.
        if matches!(compare, Compare::MaskedEq(..)) != p.datum_b.is_some() {
            json_log!(
                e,
                flags | DispatchFlags::WARNING,
                "Wrong number of system call arguments for JSON data, ignoring."
            );
        }
        arguments.push((p.arg as usize, compare));
    }
    Ok(())
}

fn oci_seccomp_syscalls(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    sc: &mut SeccompFilter,
) -> Result {
    static TABLE: &[DispatchField<SyscallRule>] = dispatch_table! { SyscallRule;
        "names",  VariantType::Array,  dispatch_strv,      names,     MANDATORY;
        "action", VariantType::String, oci_seccomp_action, action,    MANDATORY;
        "args",   VariantType::Array,  oci_seccomp_args,   arguments, 0;
    };
    for e in elements(v) {
        let mut rule = SyscallRule::default();
        oci_dispatch(e, TABLE, flags, &mut rule)?;
        if rule.names.is_empty() {
            refuse!(e, flags, EINVAL, "System call name list is empty.");
        }
        for i in &rule.names {
            let Some(nr) = seccomp_syscall_resolve_name(i) else {
                log_full!(LOG_DEBUG, "Unknown syscall {i}, skipping.");
                continue;
            };
            sc.rule_add(rule.action, nr, &rule.arguments)?;
        }
    }
    Ok(())
}

fn oci_seccomp(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    seccomp: &mut Option<SeccompFilter>,
) -> Result {
    const TABLE: &[DispatchField<SeccompFilter>] = &[
        DispatchField {
            name: "defaultAction",
            field_type: Some(VariantType::String),
            callback: None,
            flags: DispatchFlags::MANDATORY,
        },
        whole("architectures", VariantType::Array, oci_seccomp_archs, 0),
        whole("syscalls", VariantType::Array, oci_seccomp_syscalls, 0),
    ];
    let Some(def) = v.get("defaultAction") else {
        refuse!(v, flags, EINVAL, "defaultAction element missing.");
    };
    let Some(s) = def.as_str() else {
        refuse!(def, flags, EINVAL, "defaultAction is not a string.");
    };
    let Some(d) = oci_seccomp_action_from_string(s) else {
        let e = json_log_errno_field!(def, flags, Errno::EINVAL, "Unknown default action: {s}");
        return Err(e);
    };

    // What seccomp_init() makes.
    let mut sc = SeccompFilter::new(d, SCMP_ACT_KILL_THREAD);
    sc.add_arch(NATIVE_ARCH);
    oci_dispatch(v, TABLE, flags, &mut sc)?;
    *seccomp = Some(sc);
    Ok(())
}

fn oci_rootfs_propagation(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    _: &mut Settings,
) -> Result {
    let s = string(v);
    if s != "shared" {
        json_log!(
            v,
            flags | DispatchFlags::DEBUG,
            "Ignoring rootfsPropagation setting '{s}'."
        );
    }
    Ok(())
}

/// The absolute paths in the list, without the ones that are up to us.
fn paths_of(v: &Value, flags: DispatchFlags) -> Result<Vec<&str>> {
    let mut paths = Vec::new();
    for e in elements(v) {
        let Some(p) = e.as_str() else {
            refuse!(v, flags, EINVAL, "Path is not a string, refusing.");
        };
        if !path_is_absolute(p) {
            refuse!(v, flags, EINVAL, "Path is not absolute, refusing: {p}");
        }
        if !oci_exclude_mount(p) {
            paths.push(p);
        }
    }
    Ok(paths)
}

fn oci_masked_paths(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    mounts: &mut Vec<CustomMount>,
) -> Result {
    // Other implementations accept paths that do not exist, although the specification does not say so.
    mounts.extend(paths_of(v, flags)?.into_iter().map(|p| CustomMount {
        graceful: true,
        ..CustomMount::new(CustomMountType::Inaccessible, p.to_string())
    }));
    Ok(())
}

fn oci_readonly_paths(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    mounts: &mut Vec<CustomMount>,
) -> Result {
    mounts.extend(paths_of(v, flags)?.into_iter().map(|p| CustomMount {
        source: Some(format!("+{p}")),
        read_only: true,
        ..CustomMount::new(CustomMountType::Bind, p.to_string())
    }));
    Ok(())
}

fn oci_linux(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    use VariantType as V;
    const TABLE: &[DispatchField<Settings>] = &[
        whole("namespaces", V::Array, oci_namespaces, 0),
        whole("uidMappings", V::Array, oci_uid_gid_mappings, 0),
        whole("gidMappings", V::Array, oci_uid_gid_mappings, 0),
        whole("devices", V::Array, oci_devices, 0),
        whole("cgroupsPath", V::String, oci_cgroups_path, 0),
        whole("resources", V::Object, oci_resources, 0),
        whole("intelRdt", V::Object, oci_unsupported, PERMISSIVE),
        whole("sysctl", V::Object, oci_sysctl, 0),
        whole(
            "seccomp",
            V::Object,
            |n, v, f, s| oci_seccomp(n, v, f, &mut s.seccomp),
            0,
        ),
        whole("rootfsPropagation", V::String, oci_rootfs_propagation, 0),
        whole(
            "maskedPaths",
            V::Array,
            |n, v, f, s| oci_masked_paths(n, v, f, &mut s.custom_mounts),
            0,
        ),
        whole(
            "readonlyPaths",
            V::Array,
            |n, v, f, s| oci_readonly_paths(n, v, f, &mut s.custom_mounts),
            0,
        ),
        whole("mountLabel", V::String, oci_unsupported, PERMISSIVE),
    ];
    oci_dispatch(v, TABLE, flags, s)
}

fn oci_hook_timeout(_name: &str, v: &Value, flags: DispatchFlags, u: &mut Usec) -> Result {
    let k = json::unsigned(v).unwrap_or_default();
    if k == 0 || k > (u64::MAX - 1) / USEC_PER_SEC {
        refuse!(v, flags, ERANGE, "Hook timeout value out of range.");
    }
    *u = k * USEC_PER_SEC;
    Ok(())
}

/// Like upstream this reads the hooks, but nobody calls them.
fn oci_hooks_array(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    array: &mut Vec<OciHook>,
) -> Result {
    static TABLE: &[DispatchField<OciHook>] = dispatch_table! { OciHook;
        "path",    VariantType::String,   oci_device_path,           path,    MANDATORY;
        "args",    VariantType::Array,    oci_args,                  args,    0;
        "env",     VariantType::Array,    dispatch_strv_environment, env,     0;
        "timeout", VariantType::Unsigned, oci_hook_timeout,          timeout, 0;
    };
    for e in elements(v) {
        let mut hook = OciHook {
            timeout: USEC_INFINITY,
            ..OciHook::default()
        };
        oci_dispatch(e, TABLE, flags, &mut hook)?;
        array.push(hook);
    }
    Ok(())
}

fn oci_hooks(_name: &str, v: &Value, flags: DispatchFlags, s: &mut Settings) -> Result {
    static TABLE: &[DispatchField<Settings>] = dispatch_table! { Settings;
        "prestart",  VariantType::Array, oci_hooks_array, oci_hooks_prestart,  0;
        "poststart", VariantType::Array, oci_hooks_array, oci_hooks_poststart, 0;
        "poststop",  VariantType::Array, oci_hooks_array, oci_hooks_poststop,  0;
    };
    oci_dispatch(v, TABLE, flags, s)
}

fn oci_annotations(_name: &str, v: &Value, flags: DispatchFlags, _: &mut Settings) -> Result {
    for (k, w) in v.as_object().into_iter().flatten() {
        if k.is_empty() {
            refuse!(v, flags, EINVAL, "Annotation with empty key, refusing.");
        }
        let Some(value) = w.as_str() else {
            refuse!(
                w,
                flags,
                EINVAL,
                "Annotation has non-string value, refusing."
            );
        };
        json_log!(
            w,
            flags | DispatchFlags::DEBUG,
            "Ignoring annotation '{k}' with value '{value}'."
        );
    }
    Ok(())
}

/// Reads config.json in the directory `bundle`, or `text` instead.
pub fn oci_load(text: Option<&str>, bundle: &str) -> Result<Settings> {
    use VariantType as V;
    const TABLE: &[DispatchField<Settings>] = &[
        DispatchField {
            name: "ociVersion",
            field_type: Some(V::String),
            callback: None,
            flags: DispatchFlags::MANDATORY,
        },
        whole("process", V::Object, oci_process, 0),
        whole("root", V::Object, oci_root, 0),
        whole(
            "hostname",
            V::String,
            |n, v, f, s| oci_hostname(n, v, f, &mut s.hostname),
            0,
        ),
        whole("mounts", V::Array, oci_mounts, 0),
        whole("linux", V::Object, oci_linux, 0),
        whole("hooks", V::Object, oci_hooks, 0),
        whole("annotations", V::Object, oci_annotations, 0),
    ];

    let path = format!("{bundle}/config.json");
    let oci = match text {
        Some(text) => json::parse_with_source(text, &path, ParseFlags::empty()),
        None => {
            let mut f = std::fs::File::open(&path)
                .map_err(|e| log_error_errno!(e, "Failed to parse '{path}'"))?;
            json::parse_file(&mut f, Some(&path), ParseFlags::empty())
        }
    }
    .map_err(|e| {
        log_error_errno!(
            e.errno,
            "Failed to parse '{path}' at {}:{}",
            e.line,
            e.column
        )
    })?;

    let Some(version) = oci.get("ociVersion") else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "JSON file '{path}' is not an OCI bundle configuration file. Refusing."
        ));
    };
    if version.as_str() != Some("1.0.0") {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "OCI bundle version not supported: {}",
            version.as_str().unwrap_or("n/a")
        ));
    }

    let mut s = Settings {
        start_mode: Some(StartMode::Pid1),
        resolv_conf: Some(ResolvConfMode::Off),
        link_journal: Some(LinkJournal::No),
        timezone: Some(TimezoneMode::Off),
        bundle: Some(bundle.to_string()),
        ..Settings::new()
    };
    oci_dispatch(&oci, TABLE, DispatchFlags::empty(), &mut s).map_err(|e| {
        log_error_errno!(e, "Failed to parse OCI bundle configuration file '{path}'")
    })?;
    if let Some(properties) = &mut s.properties {
        properties
            .seal(0, 0)
            .map_err(|e| log_error_errno!(e, "Cannot seal properties bus message"))?;
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_basic::json::json;

    fn load(v: Value) -> Result<Settings> {
        oci_load(Some(&v.to_string()), "/bundle")
    }

    fn load_linux(v: Value) -> Result<Settings> {
        load(json!({"ociVersion": "1.0.0", "linux": v}))
    }

    /// The names of the unit properties.
    fn properties(s: &Settings) -> Vec<String> {
        let m = s.properties.as_ref().unwrap();
        let mut names = Vec::new();
        while let Some((name, _)) = m.read_next::<(&str, sd_bus::Value)>().unwrap() {
            names.push(name.to_string());
        }
        names
    }

    #[test]
    fn versions_and_unknown_elements_are_refused() {
        assert!(load(json!({"ociVersion": "1.0.0"})).is_ok());
        for bad in [
            json!({}),
            json!({"ociVersion": "2.0.0"}),
            json!({"ociVersion": "1.0.0", "foo": 1}),
        ] {
            assert_eq!(load(bad).err(), Some(Errno::EINVAL));
        }
        assert_eq!(oci_load(Some("{"), "/bundle").err(), Some(Errno::EINVAL));
    }

    #[test]
    fn the_process() {
        let s = load(json!({
            "ociVersion": "1.0.0",
            "hostname": "foo",
            "root": {"path": "rootfs", "readonly": true},
            "process": {
                "terminal": false,
                "consoleSize": {"height": 25, "width": 80},
                "user": {"uid": 1, "gid": 2, "additionalGids": [5, 6]},
                "args": ["sh", "-c", "true"], "env": ["A=b"], "cwd": "/x",
                "capabilities": {"bounding": ["CAP_KILL"], "ambient": ["CAP_KILL"]},
                "rlimits": [{"type": "RLIMIT_CORE", "hard": -1, "soft": 7}],
                "noNewPrivileges": true, "oomScoreAdj": 20, "apparmorProfile": "x", "selinuxLabel": "y",
            },
        }))
        .unwrap();
        assert_eq!(s.root.as_deref(), Some("/bundle/rootfs"));
        assert_eq!(
            (s.read_only, s.no_new_privileges, s.oom_score_adjust),
            (Some(true), Some(true), Some(20))
        );
        assert_eq!(
            (s.uid, s.gid, &s.supplementary_gids[..]),
            (1, 2, &[5, 6][..])
        );
        assert_eq!(
            (s.console_width, s.console_height, s.console_mode),
            (80, 25, Some(ConsoleMode::Pipe))
        );
        assert_eq!(s.parameters, ["sh", "-c", "true"]);
        assert_eq!(
            (s.capability, s.full_capabilities.effective),
            (1 << 5, CAP_MASK_UNSET)
        );
        let limit = s.rlimit[libc::RLIMIT_CORE as usize].unwrap();
        assert_eq!((limit.rlim_cur, limit.rlim_max), (7, libc::RLIM_INFINITY));
    }

    #[test]
    fn mounts_of_our_own_are_left_out() {
        let s = load(json!({
            "ociVersion": "1.0.0",
            "mounts": [
                {"destination": "/proc", "type": "proc", "source": "proc"},
                {"destination": "/sys/fs/cgroup/foo", "type": "cgroup"},
                {"destination": "/a", "source": "b", "options": ["ro", "x"]},
                {"destination": "/c", "type": "tmpfs", "source": "tmpfs"},
            ],
            "linux": {
                "namespaces": [{"type": "mount"}, {"type": "network", "path": "/run/netns/x"}, {"type": "pid"}],
                "maskedPaths": ["/proc/kcore", "/m"], "readonlyPaths": ["/r"],
            },
        }))
        .unwrap();
        let shown: Vec<_> = s
            .custom_mounts
            .iter()
            .map(|m| {
                (
                    m.type_,
                    m.destination.as_str(),
                    m.source.as_deref(),
                    m.options.as_deref(),
                )
            })
            .collect();
        use CustomMountType as T;
        assert_eq!(
            shown,
            [
                (T::Bind, "/a", Some("/bundle/b"), Some("ro,x")),
                (T::Arbitrary, "/c", Some("tmpfs"), None),
                (T::Inaccessible, "/m", None, None),
                (T::Bind, "/r", Some("+/r"), None),
            ]
        );
        assert_eq!(s.network_namespace_path.as_deref(), Some("/run/netns/x"));
        assert_eq!(
            (s.clone_ns_flags, s.use_cgns),
            (Some(libc::CLONE_NEWPID), Some(false))
        );
    }

    #[test]
    fn resources_become_unit_properties() {
        let s = load_linux(json!({"resources": {
            "devices": [
                {"allow": false, "access": "rwm"},
                {"allow": true, "type": "c", "major": 10, "minor": 229, "access": "rw"},
                {"allow": true, "type": "b", "access": "m"},
            ],
            "memory": {"limit": 1000, "swap": 3000, "reservation": -1, "swappiness": 0},
            "cpu": {"shares": 1024, "quota": 1000, "period": 2000, "cpus": "0-3"},
            "blockIO": {
                "weight": 500, "weightDevice": [{"major": 8, "minor": 0, "weight": 100, "leafWeight": 1}],
                "throttleReadBpsDevice": [{"major": 8, "minor": 0, "rate": 1}],
            },
            "pids": {"limit": -1},
        }}))
        .unwrap();
        assert_eq!(
            properties(&s),
            [
                "DeviceAllow",
                "MemorySwapMax",
                "MemoryMax",
                "CPUWeight",
                "CPUQuotaPerSecUSec",
                "CPUQuotaPeriodUSec",
                "IOWeight",
                "IODeviceWeight",
                "IOReadBandwidthMax",
                "TasksMax",
            ]
        );
        assert!(s.cpu_set.contains(3));
        assert_eq!(to_cgroup_weight(500, CGROUP_BLKIO_WEIGHT_DEFAULT), 100);

        for (bad, e) in [
            (json!({"cpu": {"quota": 1}}), Errno::EINVAL),
            (json!({"cpu": {"mems": "0"}}), Errno::EOPNOTSUPP),
            (
                json!({"devices": [{"allow": true, "major": 1, "access": "r"}]}),
                Errno::EOPNOTSUPP,
            ),
            (
                json!({"devices": [{"allow": true, "access": "x"}]}),
                Errno::EINVAL,
            ),
            (json!({"pids": {}}), Errno::ENXIO),
        ] {
            assert_eq!(load_linux(json!({"resources": bad})).err(), Some(e));
        }
    }

    #[test]
    fn user_mappings() {
        let map = |c, h, s| json!([{"containerID": c, "hostID": h, "size": s}]);
        let s = load_linux(
            json!({"uidMappings": map(0, 65536, 65536), "gidMappings": map(0, 65536, 65536)}),
        );
        let s = s.unwrap();
        assert_eq!((s.uid_shift, s.uid_range), (65536, 65536));
        for (bad, e) in [
            (
                json!({"uidMappings": map(0, 1, 65536), "gidMappings": map(0, 2, 65536)}),
                Errno::EOPNOTSUPP,
            ),
            (json!({"uidMappings": map(1, 1, 65536)}), Errno::EOPNOTSUPP),
            (json!({"uidMappings": map(0, 1, 0)}), Errno::ERANGE),
            (
                json!({"uidMappings": map(0, 65536, 4294967295u64)}),
                Errno::EINVAL,
            ),
        ] {
            assert_eq!(load_linux(bad).err(), Some(e));
        }
    }

    #[test]
    fn seccomp_and_sysctl() {
        let s = load_linux(json!({
            "seccomp": {
                "defaultAction": "SCMP_ACT_ERRNO",
                "architectures": ["SCMP_ARCH_X86_64", "SCMP_ARCH_X86"],
                "syscalls": [
                    {"names": ["getcwd", "nonsense"], "action": "SCMP_ACT_ALLOW"},
                    {"names": ["socket"], "action": "SCMP_ACT_ALLOW",
                     "args": [{"index": 0, "value": 1, "op": "SCMP_CMP_EQ"}]},
                ],
            },
            "sysctl": {"net.ipv4.ip_forward": "1"},
        }))
        .unwrap();
        assert!(s.seccomp.unwrap().compile().len() > 10);
        assert_eq!(s.sysctl, ["net.ipv4.ip_forward", "1"]);

        assert!(load_linux(json!({"seccomp": {"defaultAction": "SCMP_ACT_TRACE"}})).is_err());
        for bad in ["", ".a", "a.", "a..b", "a/b", "a b"] {
            assert!(!sysctl_key_valid(bad), "{bad}");
        }
    }

    #[test]
    #[ignore = "needs $FUZZ_CORPUS"]
    fn fuzz_nspawn_oci() {
        sd_basic::log::fuzz_setup_logging();
        fuzz_harness::Target::new("fuzz-nspawn-oci").run(|data| {
            let _ = oci_load(Some(&fuzz_harness::text(data)), "/dev/null");
        });
    }

    /// fuzz-nspawn-oci.c with upstream's files. None is accepted, not by C either.
    #[test]
    fn fuzzer_input() {
        let files = [
            include_str!("tests/fuzz-nspawn-oci/basic"),
            include_str!("tests/fuzz-nspawn-oci/double-free"),
            include_str!("tests/fuzz-nspawn-oci/invalid-read-magic-string"),
            include_str!("tests/fuzz-nspawn-oci/invalid-read-magic-string2"),
            include_str!("tests/fuzz-nspawn-oci/no-mount-source"),
        ];
        let loaded: Vec<bool> = files
            .iter()
            .map(|f| oci_load(Some(f), "/dev/null").is_ok())
            .collect();
        assert_eq!(loaded, [false; 5]);
    }
}
