//! `src/core/dbus-execute.c`

use std::fmt::Write;

use nix::mount::MsFlags;
use sd_basic::af_list::af_from_name;
use sd_basic::capability_util::capability_set_to_string;
use sd_basic::cpu_set_util::{
    CpuSet, cpu_set_add_set, cpu_set_from_dbus, cpu_set_to_dbus, cpu_set_to_string,
};
use sd_basic::creds_util::{credential_glob_valid, credential_name_valid};
use sd_basic::env_util::{
    ENVIRONMENT_ASSIGNMENTS_MAX, strv_env_merge, strv_env_name_is_valid,
    strv_env_name_or_assignment_is_valid,
};
use sd_basic::escape::{shell_escape, xescape};
use sd_basic::exec_util::{exec_command_flags_from_strv, exec_command_flags_to_strv};
use sd_basic::fd_util::fdname_is_valid;
use sd_basic::hexdecoct::{base64mem, hexmem};
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::image_policy::{
    IMAGE_POLICY_SERVICE, ImagePolicy, image_policy_from_string, image_policy_to_string,
};
use sd_basic::ioprio_util::{
    ioprio_class_is_valid, ioprio_class_to_string_alloc, ioprio_normalize, ioprio_prio_class,
    ioprio_prio_data, ioprio_prio_value, ioprio_priority_is_valid,
};
use sd_basic::log::SyntaxLocation;
use sd_basic::mount_options::MountOptions;
use sd_basic::mountpoint_util::{
    mount_propagation_flag_is_valid, mount_propagation_flag_to_string,
};
use sd_basic::nsflags::namespace_flags_to_string;
use sd_basic::numa_util::{Mpol, numa_policy_get_type, numa_to_cpu_set};
use sd_basic::parse_util::{nice_is_valid, oom_score_adjust_is_valid, parse_boolean};
use sd_basic::path_util::{
    filename_or_absolute_path_is_valid, path_is_absolute, path_is_normalized, path_is_valid,
    path_simplify, path_startswith,
};
use sd_basic::pcre2_util::{PatternCompileCase, pattern_compile_and_log};
use sd_basic::percent_util::uint32_scale_to_percent;
use sd_basic::process_util::{
    personality_from_string, personality_to_string, sched_get_priority_max_safe,
    sched_get_priority_min_safe, sched_policy_is_valid, sched_policy_to_string_alloc,
};
use sd_basic::rlimit_util::{rlimit_format, rlimit_from_string};
use sd_basic::seccomp_util::{
    SeccompParseFlags, SyscallFilter, parse_syscall_and_errno, parse_syscall_archs,
    seccomp_errno_or_action_is_valid, seccomp_parse_syscall_filter,
};
use sd_basic::securebits_util::{secure_bits_is_valid, secure_bits_to_string};
use sd_basic::specifier::specifier_escape;
use sd_basic::string_util::{empty_to_null, strextend_with_separator, yes_no};
use sd_basic::strv::{strv_extend_strv, strv_join};
use sd_basic::syslog_util::{
    journal_field_valid, log_facility_unshifted_is_valid, log_level_is_valid,
    log_namespace_name_valid,
};
use sd_basic::unit_def::ExecDirectoryType;
use sd_basic::user_util::{ValidUserFlags, valid_user_group_name};
use sd_basic::utf8::utf8_is_valid;
use sd_basic::{Errno, string_table};
use sd_bus::bus_objects::{SD_BUS_VTABLE_HIDDEN as HIDDEN, SD_BUS_VTABLE_PROPERTY_CONST as CONST};
use sd_bus::names::{SD_BUS_ERROR_INVALID_ARGS, SD_BUS_ERROR_LIMITS_EXCEEDED};
use sd_bus::{BusResult, Error, Message};

use crate::dbus_util::{
    BusVtable, bus_property_get_rlimit, bus_read_mount_options, bus_set_transient,
    bus_set_transient_bool, bus_set_transient_is_valid, bus_set_transient_mode_t,
    bus_set_transient_parse, bus_set_transient_parse_ptr, bus_set_transient_path,
    bus_set_transient_string, bus_set_transient_to_string, bus_set_transient_to_string_alloc,
    bus_set_transient_tristate, bus_set_transient_unsigned, bus_set_transient_usec,
    bus_set_transient_user_relaxed, unit_property,
};
use crate::exec_credential::{
    exec_context_put_import_credential, exec_context_put_load_credential,
};
use crate::execute::{
    EXEC_STDIN_DATA_MAX, ExecCommand, ExecCommandFlags, ExecContext, ExecDirectory,
    ExecDirectoryFlags, ExecInput, ExecKeyringMode, ExecMemoryThp, ExecOutput, ExecPreserveMode,
    ExecQuotaLimit, ExecUtmpMode, exec_context_apply_environment,
    exec_context_apply_set_credential, exec_context_fdname, exec_context_get_address_families,
    exec_context_get_coredump_filter, exec_context_get_cpu_affinity_from_numa,
    exec_context_get_cpu_sched_policy, exec_context_get_cpu_sched_priority,
    exec_context_get_effective_bind_log_sockets, exec_context_get_effective_ioprio,
    exec_context_get_effective_mount_apivfs, exec_context_get_nice,
    exec_context_get_oom_score_adjust, exec_context_get_restrict_filesystems,
    exec_context_get_set_login_environment, exec_context_get_syscall_archs,
    exec_context_get_syscall_filter, exec_context_get_syscall_log,
    exec_context_get_timer_slack_nsec, exec_directory_add, exec_directory_sort,
};
use crate::load_fragment::bpf_restrict_fs_parse_filesystem;
use crate::manager::Manager;
use crate::namespace::{
    BindMount, MountImage, MountImageType, PrivateBPF, PrivatePIDs, PrivateTmp, PrivateUsers,
    ProcSubset, ProtectControlGroups, ProtectHome, ProtectHostname, ProtectProc, ProtectSystem,
    bpf_delegate_attachments_from_string, bpf_delegate_attachments_to_string,
    bpf_delegate_commands_from_string, bpf_delegate_commands_to_string,
    bpf_delegate_maps_from_string, bpf_delegate_maps_to_string, bpf_delegate_programs_from_string,
    bpf_delegate_programs_to_string, temporary_filesystem_add,
};
use crate::unit::{
    LOG_EXTRA_FIELDS_MAX, Unit, UnitIdx, UnitWriteFlags, unit_concat_strv, unit_escape_setting,
    unit_get_exec_quota_stats, unit_write_setting,
};

const RUNTIME: usize = ExecDirectoryType::Runtime as usize;
const STATE: usize = ExecDirectoryType::State as usize;
const CACHE: usize = ExecDirectoryType::Cache as usize;
const LOGS: usize = ExecDirectoryType::Logs as usize;
const CONFIGURATION: usize = ExecDirectoryType::Configuration as usize;

const STDIN: usize = libc::STDIN_FILENO as usize;
const STDOUT: usize = libc::STDOUT_FILENO as usize;
const STDERR: usize = libc::STDERR_FILENO as usize;

/// The flags clients may use, `_EXEC_DIRECTORY_FLAGS_PUBLIC`.
const EXEC_DIRECTORY_FLAGS_PUBLIC: ExecDirectoryFlags = ExecDirectoryFlags::READ_ONLY;

const LOG_FACMASK: i32 = libc::LOG_FACMASK;
const LOG_PRIMASK: i32 = libc::LOG_PRIMASK;

/// Properties are given with signature, name and value; the value is evaluated with the ExecContext
/// of the unit at hand and can fail with `?`.
macro_rules! exec_property {
    ($name:literal, $signature:literal, |$c:ident| $value:expr) => {
        exec_property!($name, $signature, |$c| $value, CONST)
    };
    ($name:literal, $signature:literal, |$c:ident| $value:expr, $flags:expr) => {
        unit_property!(
            $name,
            $signature,
            |m, u| {
                let $c: &ExecContext = m[u].exec();
                $value
            },
            $flags
        )
    };
}

macro_rules! rlimit_property {
    ($name:literal, $resource:ident, $is_soft:literal) => {
        unit_property!(
            $name,
            "t",
            |m, u, reply| bus_property_get_rlimit(
                reply,
                m[u].exec().rlimit[libc::$resource as usize].as_ref(),
                libc::$resource,
                $is_soft
            ),
            CONST
        )
    };
}

// Values of properties, by signature.

/// `a(sb)`: paths, and whether it is fine if there is no such file.
fn property_get_environment_files(c: &ExecContext) -> Vec<(&str, bool)> {
    let files = c.environment_files.iter();
    files
        .map(|s| {
            s.strip_prefix('-')
                .map_or((s.as_str(), false), |s| (s, true))
        })
        .collect()
}

fn property_get_cpu_affinity(c: &ExecContext) -> sd_basic::Result<Vec<u8>> {
    Ok(if c.cpu_affinity_from_numa {
        cpu_set_to_dbus(&numa_to_cpu_set(&c.numa_policy)?)
    } else {
        cpu_set_to_dbus(&c.cpu_set)
    })
}

fn property_get_working_directory(c: &ExecContext) -> String {
    let wd = if c.working_directory_home {
        "~"
    } else {
        c.working_directory.as_deref().unwrap_or("")
    };
    format!(
        "{}{wd}",
        if c.working_directory_missing_ok {
            "!"
        } else {
            ""
        }
    )
}

/// `a(ssbt)`
fn property_get_bind_paths(c: &ExecContext, read_only: bool) -> Vec<(&str, &str, bool, u64)> {
    c.bind_mounts
        .iter()
        .filter(|i| i.read_only == read_only)
        .map(|i| {
            let flags = if i.recursive { libc::MS_REC } else { 0 };
            (
                i.source.as_str(),
                i.destination.as_str(),
                i.ignore_enoent,
                flags,
            )
        })
        .collect()
}

/// `a(bs)`
fn property_get_log_filter_patterns(c: &ExecContext) -> Vec<(bool, &str)> {
    let allowed = c
        .log_filter_allowed_patterns
        .iter()
        .map(|p| (true, p.as_str()));
    let denied = c
        .log_filter_denied_patterns
        .iter()
        .map(|p| (false, p.as_str()));
    allowed.chain(denied).collect()
}

/// `a(say)`
fn property_get_set_credential(c: &ExecContext, encrypted: bool) -> Vec<(&str, &[u8])> {
    let credentials = c
        .set_credentials
        .values()
        .filter(|sc| sc.encrypted == encrypted);
    credentials
        .map(|sc| (sc.id.as_str(), sc.data.as_slice()))
        .collect()
}

/// `a(ss)`
fn property_get_load_credential(c: &ExecContext, encrypted: bool) -> Vec<(&str, &str)> {
    let credentials = c
        .load_credentials
        .values()
        .filter(|lc| lc.encrypted == encrypted);
    credentials
        .map(|lc| (lc.id.as_str(), lc.path.as_str()))
        .collect()
}

/// Partitions and their mount options, `a(ss)`.
type MountOptionPairs<'a> = Vec<(&'static str, &'a str)>;

fn mount_options_to_pairs(options: Option<&MountOptions>) -> MountOptionPairs<'_> {
    let options = options.into_iter().flat_map(|o| o.iter());
    options
        .filter(|(_, o)| !o.is_empty())
        .map(|(designator, o)| (designator.as_str(), o))
        .collect()
}

/// `a(ssba(ss))`
fn property_get_mount_images(
    c: &ExecContext,
) -> Vec<(&str, Option<&str>, bool, MountOptionPairs<'_>)> {
    c.mount_images
        .iter()
        .map(|i| {
            let options = mount_options_to_pairs(i.mount_options.as_ref());
            (
                i.source.as_str(),
                i.destination.as_deref(),
                i.ignore_enoent,
                options,
            )
        })
        .collect()
}

/// `a(sba(ss))`
fn property_get_extension_images(c: &ExecContext) -> Vec<(&str, bool, MountOptionPairs<'_>)> {
    c.extension_images
        .iter()
        .map(|i| {
            (
                i.source.as_str(),
                i.ignore_enoent,
                mount_options_to_pairs(i.mount_options.as_ref()),
            )
        })
        .collect()
}

/// `as`
fn property_get_exec_dir(d: &ExecDirectory) -> Vec<&str> {
    d.items.iter().map(|i| i.path.as_str()).collect()
}

/// `a(sst)`. The plain property has no place for flags, so directories without symlinks are listed
/// here with an empty destination.
fn property_get_exec_dir_symlink(d: &ExecDirectory) -> Vec<(&str, &str, u64)> {
    let mut l = Vec::new();
    for i in &d.items {
        let flags = u64::from((i.flags & EXEC_DIRECTORY_FLAGS_PUBLIC).bits());
        if i.symlinks.is_empty() {
            l.push((i.path.as_str(), "", flags));
        }
        l.extend(
            i.symlinks
                .iter()
                .map(|dst| (i.path.as_str(), dst.as_str(), flags)),
        );
    }
    l
}

/// `(tus)`
fn property_get_exec_quota(q: &ExecQuotaLimit) -> (u64, u32, &'static str) {
    (q.quota_absolute, q.quota_scale, yes_no(q.quota_enforce))
}

fn property_get_image_policy(p: Option<&ImagePolicy>) -> String {
    image_policy_to_string(Some(p.unwrap_or(&IMAGE_POLICY_SERVICE)), true)
}

/// Saturates, which "not set" relies on.
fn unsigned_as_uint16(value: u32) -> u16 {
    value.try_into().unwrap_or(u16::MAX)
}

pub static BUS_EXEC_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        exec_property!("Environment", "as", |c| &c.environment),
        exec_property!("EnvironmentFiles", "a(sb)", |c| {
            property_get_environment_files(c)
        }),
        exec_property!("PassEnvironment", "as", |c| &c.pass_environment),
        exec_property!("UnsetEnvironment", "as", |c| &c.unset_environment),
        exec_property!("UMask", "u", |c| c.umask),
        rlimit_property!("LimitCPU", RLIMIT_CPU, false),
        rlimit_property!("LimitCPUSoft", RLIMIT_CPU, true),
        rlimit_property!("LimitFSIZE", RLIMIT_FSIZE, false),
        rlimit_property!("LimitFSIZESoft", RLIMIT_FSIZE, true),
        rlimit_property!("LimitDATA", RLIMIT_DATA, false),
        rlimit_property!("LimitDATASoft", RLIMIT_DATA, true),
        rlimit_property!("LimitSTACK", RLIMIT_STACK, false),
        rlimit_property!("LimitSTACKSoft", RLIMIT_STACK, true),
        rlimit_property!("LimitCORE", RLIMIT_CORE, false),
        rlimit_property!("LimitCORESoft", RLIMIT_CORE, true),
        rlimit_property!("LimitRSS", RLIMIT_RSS, false),
        rlimit_property!("LimitRSSSoft", RLIMIT_RSS, true),
        rlimit_property!("LimitNOFILE", RLIMIT_NOFILE, false),
        rlimit_property!("LimitNOFILESoft", RLIMIT_NOFILE, true),
        rlimit_property!("LimitAS", RLIMIT_AS, false),
        rlimit_property!("LimitASSoft", RLIMIT_AS, true),
        rlimit_property!("LimitNPROC", RLIMIT_NPROC, false),
        rlimit_property!("LimitNPROCSoft", RLIMIT_NPROC, true),
        rlimit_property!("LimitMEMLOCK", RLIMIT_MEMLOCK, false),
        rlimit_property!("LimitMEMLOCKSoft", RLIMIT_MEMLOCK, true),
        rlimit_property!("LimitLOCKS", RLIMIT_LOCKS, false),
        rlimit_property!("LimitLOCKSSoft", RLIMIT_LOCKS, true),
        rlimit_property!("LimitSIGPENDING", RLIMIT_SIGPENDING, false),
        rlimit_property!("LimitSIGPENDINGSoft", RLIMIT_SIGPENDING, true),
        rlimit_property!("LimitMSGQUEUE", RLIMIT_MSGQUEUE, false),
        rlimit_property!("LimitMSGQUEUESoft", RLIMIT_MSGQUEUE, true),
        rlimit_property!("LimitNICE", RLIMIT_NICE, false),
        rlimit_property!("LimitNICESoft", RLIMIT_NICE, true),
        rlimit_property!("LimitRTPRIO", RLIMIT_RTPRIO, false),
        rlimit_property!("LimitRTPRIOSoft", RLIMIT_RTPRIO, true),
        rlimit_property!("LimitRTTIME", RLIMIT_RTTIME, false),
        rlimit_property!("LimitRTTIMESoft", RLIMIT_RTTIME, true),
        exec_property!("WorkingDirectory", "s", |c| property_get_working_directory(
            c
        )),
        exec_property!("RootDirectory", "s", |c| &c.root_directory),
        exec_property!("RootImage", "s", |c| &c.root_image),
        exec_property!("RootImageOptions", "a(ss)", |c| mount_options_to_pairs(
            c.root_image_options.as_deref()
        )),
        exec_property!("RootHash", "ay", |c| &c.root_hash),
        exec_property!("RootHashPath", "s", |c| &c.root_hash_path),
        exec_property!("RootHashSignature", "ay", |c| &c.root_hash_sig),
        exec_property!("RootHashSignaturePath", "s", |c| &c.root_hash_sig_path),
        exec_property!("RootVerity", "s", |c| &c.root_verity),
        exec_property!("RootEphemeral", "b", |c| c.root_ephemeral),
        exec_property!("RootMStack", "s", |c| &c.root_mstack),
        exec_property!("ExtensionDirectories", "as", |c| &c.extension_directories),
        exec_property!("ExtensionImages", "a(sba(ss))", |c| {
            property_get_extension_images(c)
        }),
        exec_property!("MountImages", "a(ssba(ss))", |c| property_get_mount_images(
            c
        )),
        exec_property!(
            "OOMScoreAdjust",
            "i",
            |c| exec_context_get_oom_score_adjust(c)
        ),
        exec_property!("CoredumpFilter", "t", |c| exec_context_get_coredump_filter(
            c
        )),
        exec_property!("Nice", "i", |c| exec_context_get_nice(c)),
        exec_property!("IOSchedulingClass", "i", |c| ioprio_prio_class(
            exec_context_get_effective_ioprio(c)
        )),
        exec_property!("IOSchedulingPriority", "i", |c| ioprio_prio_data(
            exec_context_get_effective_ioprio(c)
        )),
        exec_property!("CPUSchedulingPolicy", "i", |c| {
            exec_context_get_cpu_sched_policy(c)
        }),
        exec_property!("CPUSchedulingPriority", "i", |c| {
            exec_context_get_cpu_sched_priority(c)
        }),
        exec_property!("CPUAffinity", "ay", |c| property_get_cpu_affinity(c)?),
        exec_property!("CPUAffinityFromNUMA", "b", |c| {
            exec_context_get_cpu_affinity_from_numa(c)
        }),
        exec_property!("NUMAPolicy", "i", |c| numa_policy_get_type(&c.numa_policy)
            .map_or(-1, |t| t as i32)),
        exec_property!("NUMAMask", "ay", |c| cpu_set_to_dbus(&c.numa_policy.nodes)),
        exec_property!(
            "TimerSlackNSec",
            "t",
            |c| exec_context_get_timer_slack_nsec(c)
        ),
        exec_property!("CPUSchedulingResetOnFork", "b", |c| c
            .cpu_sched_reset_on_fork),
        exec_property!("NonBlocking", "b", |c| c.non_blocking),
        exec_property!("StandardInput", "s", |c| c.std_input.as_str()),
        exec_property!("StandardInputFileDescriptorName", "s", |c| {
            exec_context_fdname(c, STDIN)
        }),
        exec_property!("StandardInputData", "ay", |c| &c.stdin_data),
        exec_property!("StandardOutput", "s", |c| c.std_output.as_str()),
        exec_property!("StandardOutputFileDescriptorName", "s", |c| {
            exec_context_fdname(c, STDOUT)
        }),
        exec_property!("StandardError", "s", |c| c.std_error.as_str()),
        exec_property!("StandardErrorFileDescriptorName", "s", |c| {
            exec_context_fdname(c, STDERR)
        }),
        exec_property!("TTYPath", "s", |c| &c.tty_path),
        exec_property!("TTYReset", "b", |c| c.tty_reset),
        exec_property!("TTYVHangup", "b", |c| c.tty_vhangup),
        exec_property!("TTYVTDisallocate", "b", |c| c.tty_vt_disallocate),
        exec_property!("TTYRows", "q", |c| unsigned_as_uint16(c.tty_rows)),
        exec_property!("TTYColumns", "q", |c| unsigned_as_uint16(c.tty_cols)),
        exec_property!("SyslogPriority", "i", |c| c.syslog_priority),
        exec_property!("SyslogIdentifier", "s", |c| &c.syslog_identifier),
        exec_property!("SyslogLevelPrefix", "b", |c| c.syslog_level_prefix),
        exec_property!("SyslogLevel", "i", |c| c.syslog_priority & LOG_PRIMASK),
        exec_property!("SyslogFacility", "i", |c| (c.syslog_priority & LOG_FACMASK)
            >> 3),
        exec_property!("LogLevelMax", "i", |c| c.log_level_max.unwrap_or(-1)),
        exec_property!("LogRateLimitIntervalUSec", "t", |c| c
            .log_ratelimit
            .interval),
        exec_property!("LogRateLimitBurst", "u", |c| c.log_ratelimit.burst),
        exec_property!("LogExtraFields", "aay", |c| &c.log_extra_fields),
        exec_property!("LogFilterPatterns", "a(bs)", |c| {
            property_get_log_filter_patterns(c)
        }),
        exec_property!("LogNamespace", "s", |c| &c.log_namespace),
        exec_property!("SecureBits", "i", |c| c.secure_bits),
        exec_property!("CapabilityBoundingSet", "t", |c| c.capability_bounding_set),
        exec_property!("AmbientCapabilities", "t", |c| c.capability_ambient_set),
        exec_property!("User", "s", |c| &c.user),
        exec_property!("Group", "s", |c| &c.group),
        exec_property!("DynamicUser", "b", |c| c.dynamic_user),
        exec_property!("SetLoginEnvironment", "b", |c| {
            exec_context_get_set_login_environment(c)
        }),
        exec_property!("RemoveIPC", "b", |c| c.remove_ipc),
        exec_property!("SetCredential", "a(say)", |c| property_get_set_credential(
            c, false
        )),
        exec_property!("SetCredentialEncrypted", "a(say)", |c| {
            property_get_set_credential(c, true)
        }),
        exec_property!("LoadCredential", "a(ss)", |c| property_get_load_credential(
            c, false
        )),
        exec_property!("LoadCredentialEncrypted", "a(ss)", |c| {
            property_get_load_credential(c, true)
        }),
        exec_property!("ImportCredential", "as", |c| c
            .import_credentials
            .iter()
            .map(|ic| &ic.glob)
            .collect::<Vec<_>>()),
        exec_property!("ImportCredentialEx", "a(ss)", |c| c
            .import_credentials
            .iter()
            .map(|ic| (&ic.glob, &ic.rename))
            .collect::<Vec<_>>()),
        exec_property!("SupplementaryGroups", "as", |c| &c.supplementary_groups),
        exec_property!("PAMName", "s", |c| &c.pam_name),
        exec_property!("ReadWritePaths", "as", |c| &c.read_write_paths),
        exec_property!("ReadOnlyPaths", "as", |c| &c.read_only_paths),
        exec_property!("InaccessiblePaths", "as", |c| &c.inaccessible_paths),
        exec_property!("ExecPaths", "as", |c| &c.exec_paths),
        exec_property!("NoExecPaths", "as", |c| &c.no_exec_paths),
        exec_property!("ExecSearchPath", "as", |c| &c.exec_search_path),
        exec_property!("MountFlags", "t", |c| c.mount_propagation_flag),
        exec_property!("PrivateTmp", "b", |c| c.private_tmp != PrivateTmp::No),
        exec_property!("PrivateTmpEx", "s", |c| c.private_tmp.as_str()),
        exec_property!("PrivateDevices", "b", |c| c.private_devices),
        exec_property!("ProtectClock", "b", |c| c.protect_clock),
        exec_property!("ProtectKernelTunables", "b", |c| c.protect_kernel_tunables),
        exec_property!("ProtectKernelModules", "b", |c| c.protect_kernel_modules),
        exec_property!("ProtectKernelLogs", "b", |c| c.protect_kernel_logs),
        exec_property!("ProtectControlGroups", "b", |c| c.protect_control_groups
            != ProtectControlGroups::No),
        exec_property!("ProtectControlGroupsEx", "s", |c| c
            .protect_control_groups
            .as_str()),
        exec_property!("PrivateNetwork", "b", |c| c.private_network),
        exec_property!("PrivateUsers", "b", |c| c.private_users != PrivateUsers::No),
        exec_property!("PrivateUsersEx", "s", |c| c.private_users.as_str()),
        exec_property!("PrivateMounts", "b", |c| c.private_mounts == Some(true)),
        exec_property!("PrivateIPC", "b", |c| c.private_ipc),
        exec_property!("PrivatePIDs", "s", |c| c.private_pids.as_str()),
        exec_property!("ProtectHome", "s", |c| c.protect_home.as_str()),
        exec_property!("ProtectSystem", "s", |c| c.protect_system.as_str()),
        exec_property!("SameProcessGroup", "b", |c| c.same_pgrp),
        exec_property!("UtmpIdentifier", "s", |c| &c.utmp_id),
        exec_property!("UtmpMode", "s", |c| c.utmp_mode.as_str()),
        exec_property!("SELinuxContext", "(bs)", |c| (
            c.selinux_context_ignore,
            &c.selinux_context
        )),
        exec_property!("AppArmorProfile", "(bs)", |c| (
            c.apparmor_profile_ignore,
            &c.apparmor_profile
        )),
        exec_property!("SmackProcessLabel", "(bs)", |c| (
            c.smack_process_label_ignore,
            &c.smack_process_label
        )),
        exec_property!("IgnoreSIGPIPE", "b", |c| c.ignore_sigpipe),
        exec_property!("NoNewPrivileges", "b", |c| c.no_new_privileges),
        exec_property!("SystemCallFilter", "(bas)", |c| (
            c.syscall_allow_list,
            exec_context_get_syscall_filter(c)
        )),
        exec_property!("SystemCallArchitectures", "as", |c| {
            exec_context_get_syscall_archs(c)
        }),
        exec_property!("SystemCallErrorNumber", "i", |c| c.syscall_errno),
        exec_property!("SystemCallLog", "(bas)", |c| (
            c.syscall_log_allow_list,
            exec_context_get_syscall_log(c)
        )),
        exec_property!("Personality", "s", |c| personality_to_string(c.personality)),
        exec_property!("LockPersonality", "b", |c| c.lock_personality),
        exec_property!("RestrictAddressFamilies", "(bas)", |c| (
            c.address_families_allow_list,
            exec_context_get_address_families(c)
        )),
        exec_property!("RuntimeDirectorySymlink", "a(sst)", |c| {
            property_get_exec_dir_symlink(&c.directories[RUNTIME])
        }),
        exec_property!("RuntimeDirectoryPreserve", "s", |c| c
            .runtime_directory_preserve_mode
            .as_str()),
        exec_property!("RuntimeDirectoryMode", "u", |c| c.directories[RUNTIME].mode),
        exec_property!("RuntimeDirectory", "as", |c| property_get_exec_dir(
            &c.directories[RUNTIME]
        )),
        exec_property!("StateDirectorySymlink", "a(sst)", |c| {
            property_get_exec_dir_symlink(&c.directories[STATE])
        }),
        exec_property!("StateDirectoryMode", "u", |c| c.directories[STATE].mode),
        exec_property!("StateDirectoryAccounting", "b", |c| c.directories[STATE]
            .exec_quota
            .quota_accounting),
        exec_property!("StateDirectoryQuota", "(tus)", |c| property_get_exec_quota(
            &c.directories[STATE].exec_quota
        )),
        exec_property!("StateDirectory", "as", |c| property_get_exec_dir(
            &c.directories[STATE]
        )),
        exec_property!("CacheDirectorySymlink", "a(sst)", |c| {
            property_get_exec_dir_symlink(&c.directories[CACHE])
        }),
        exec_property!("CacheDirectoryMode", "u", |c| c.directories[CACHE].mode),
        exec_property!("CacheDirectoryAccounting", "b", |c| c.directories[CACHE]
            .exec_quota
            .quota_accounting),
        exec_property!("CacheDirectoryQuota", "(tus)", |c| property_get_exec_quota(
            &c.directories[CACHE].exec_quota
        )),
        exec_property!("CacheDirectory", "as", |c| property_get_exec_dir(
            &c.directories[CACHE]
        )),
        exec_property!("LogsDirectorySymlink", "a(sst)", |c| {
            property_get_exec_dir_symlink(&c.directories[LOGS])
        }),
        exec_property!("LogsDirectoryMode", "u", |c| c.directories[LOGS].mode),
        exec_property!("LogsDirectoryAccounting", "b", |c| c.directories[LOGS]
            .exec_quota
            .quota_accounting),
        exec_property!("LogsDirectoryQuota", "(tus)", |c| property_get_exec_quota(
            &c.directories[LOGS].exec_quota
        )),
        exec_property!("LogsDirectory", "as", |c| property_get_exec_dir(
            &c.directories[LOGS]
        )),
        exec_property!("ConfigurationDirectoryMode", "u", |c| c.directories
            [CONFIGURATION]
            .mode),
        exec_property!("ConfigurationDirectory", "as", |c| property_get_exec_dir(
            &c.directories[CONFIGURATION]
        )),
        exec_property!("TimeoutCleanUSec", "t", |c| c.timeout_clean_usec),
        exec_property!("MemoryDenyWriteExecute", "b", |c| c
            .memory_deny_write_execute),
        exec_property!("RestrictRealtime", "b", |c| c.restrict_realtime),
        exec_property!("RestrictSUIDSGID", "b", |c| c.restrict_suid_sgid),
        exec_property!("RestrictNamespaces", "t", |c| c.restrict_namespaces),
        exec_property!("DelegateNamespaces", "t", |c| c.delegate_namespaces),
        exec_property!("RestrictFileSystems", "(bas)", |c| (
            c.restrict_filesystems_allow_list,
            exec_context_get_restrict_filesystems(c)
        )),
        exec_property!("BindPaths", "a(ssbt)", |c| property_get_bind_paths(
            c, false
        )),
        exec_property!("BindReadOnlyPaths", "a(ssbt)", |c| property_get_bind_paths(
            c, true
        )),
        exec_property!("TemporaryFileSystem", "a(ss)", |c| c
            .temporary_filesystems
            .iter()
            .map(|t| (&t.path, &t.options))
            .collect::<Vec<_>>()),
        exec_property!("MountAPIVFS", "b", |c| {
            exec_context_get_effective_mount_apivfs(c)
        }),
        exec_property!("BindLogSockets", "b", |c| {
            exec_context_get_effective_bind_log_sockets(c)
        }),
        exec_property!("KeyringMode", "s", |c| c.keyring_mode.as_str()),
        exec_property!("ProtectProc", "s", |c| c.protect_proc.as_str()),
        exec_property!("ProcSubset", "s", |c| c.proc_subset.as_str()),
        exec_property!("ProtectHostname", "b", |c| c.protect_hostname
            != ProtectHostname::No),
        exec_property!("ProtectHostnameEx", "(ss)", |c| (
            c.protect_hostname.as_str(),
            &c.private_hostname
        )),
        exec_property!("PrivateBPF", "s", |c| c.private_bpf.as_str()),
        exec_property!("BPFDelegateCommands", "s", |c| {
            bpf_delegate_commands_to_string(c.bpf_delegate_commands)
        }),
        exec_property!("BPFDelegateMaps", "s", |c| bpf_delegate_maps_to_string(
            c.bpf_delegate_maps
        )),
        exec_property!("BPFDelegatePrograms", "s", |c| {
            bpf_delegate_programs_to_string(c.bpf_delegate_programs)
        }),
        exec_property!("BPFDelegateAttachments", "s", |c| {
            bpf_delegate_attachments_to_string(c.bpf_delegate_attachments)
        }),
        exec_property!("MemoryKSM", "b", |c| c.memory_ksm == Some(true)),
        exec_property!("MemoryTHP", "s", |c| c.memory_thp.as_str()),
        exec_property!("UserNamespacePath", "s", |c| &c.user_namespace_path),
        exec_property!("NetworkNamespacePath", "s", |c| &c.network_namespace_path),
        exec_property!("IPCNamespacePath", "s", |c| &c.ipc_namespace_path),
        exec_property!("RootImagePolicy", "s", |c| property_get_image_policy(
            c.root_image_policy.as_ref()
        )),
        exec_property!("MountImagePolicy", "s", |c| property_get_image_policy(
            c.mount_image_policy.as_ref()
        )),
        exec_property!("ExtensionImagePolicy", "s", |c| property_get_image_policy(
            c.extension_image_policy.as_ref()
        )),
        // Obsolete or redundant
        exec_property!("Capabilities", "s", |_c| "", CONST | HIDDEN),
        exec_property!(
            "ReadWriteDirectories",
            "as",
            |c| &c.read_write_paths,
            CONST | HIDDEN
        ),
        exec_property!(
            "ReadOnlyDirectories",
            "as",
            |c| &c.read_only_paths,
            CONST | HIDDEN
        ),
        exec_property!(
            "InaccessibleDirectories",
            "as",
            |c| &c.inaccessible_paths,
            CONST | HIDDEN
        ),
        exec_property!(
            "IOScheduling",
            "i",
            |c| exec_context_get_effective_ioprio(c),
            CONST | HIDDEN
        ),
    ],
);

/// `(tt)`: usage and limit, `u64::MAX` for what is not enabled.
fn property_get_quota_usage(
    m: &Manager,
    u: UnitIdx,
    dt: ExecDirectoryType,
) -> sd_basic::Result<(u64, u64)> {
    let q = &m[u].exec().directories[dt as usize].exec_quota;
    let (mut usage, mut limit) = (u64::MAX, u64::MAX);
    if q.quota_enforce || q.quota_accounting {
        (usage, limit) = unit_get_exec_quota_stats(m, u, dt)?;
    }
    if !q.quota_enforce {
        limit = u64::MAX;
    }
    if !q.quota_accounting {
        usage = u64::MAX;
    }
    Ok((usage, limit))
}

pub static BUS_UNIT_EXEC_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        unit_property!(
            "StateDirectoryQuotaUsage",
            "(tt)",
            |m, u| property_get_quota_usage(m, u, ExecDirectoryType::State)?,
            0
        ),
        unit_property!(
            "CacheDirectoryQuotaUsage",
            "(tt)",
            |m, u| property_get_quota_usage(m, u, ExecDirectoryType::Cache)?,
            0
        ),
        unit_property!(
            "LogsDirectoryQuotaUsage",
            "(tt)",
            |m, u| property_get_quota_usage(m, u, ExecDirectoryType::Logs)?,
            0
        ),
    ],
);

/// Of a command as in `a(sasbttttuii)`.
type ExecCommandEntry<'a> = (
    &'a str,
    &'a [String],
    bool,
    u64,
    u64,
    u64,
    u64,
    u32,
    i32,
    i32,
);
/// Of a command as in `a(sasasttttuii)`.
type ExecExCommandEntry<'a> = (
    &'a str,
    &'a [String],
    Vec<String>,
    u64,
    u64,
    u64,
    u64,
    u32,
    i32,
    i32,
);

fn append_exec_command(c: &ExecCommand) -> ExecCommandEntry<'_> {
    let s = &c.exec_status;
    (
        &c.path,
        &c.argv,
        c.flags.contains(ExecCommandFlags::IGNORE_FAILURE),
        s.start_timestamp.realtime,
        s.start_timestamp.monotonic,
        s.exit_timestamp.realtime,
        s.exit_timestamp.monotonic,
        s.pid as u32,
        s.code,
        s.status,
    )
}

fn append_exec_ex_command(c: &ExecCommand) -> sd_basic::Result<ExecExCommandEntry<'_>> {
    let s = &c.exec_status;
    Ok((
        &c.path,
        &c.argv,
        exec_command_flags_to_strv(c.flags)?,
        s.start_timestamp.realtime,
        s.start_timestamp.monotonic,
        s.exit_timestamp.realtime,
        s.exit_timestamp.monotonic,
        s.pid as u32,
        s.code,
        s.status,
    ))
}

/// `a(sasbttttuii)` for a type that has only one command, empty if it is not set.
pub fn bus_property_get_exec_command(reply: &mut Message, command: &ExecCommand) -> BusResult {
    bus_property_get_exec_command_list(reply, std::slice::from_ref(command))
}

/// `a(sasbttttuii)`
pub fn bus_property_get_exec_command_list(
    reply: &mut Message,
    commands: &[ExecCommand],
) -> BusResult {
    let commands = commands.iter().filter(|c| !c.path.is_empty());
    Ok(reply.append(&commands.map(append_exec_command).collect::<Vec<_>>())?)
}

/// `a(sasasttttuii)`
pub fn bus_property_get_exec_ex_command_list(
    reply: &mut Message,
    commands: &[ExecCommand],
) -> BusResult {
    let commands = commands.iter().filter(|c| !c.path.is_empty());
    Ok(reply.append(
        &commands
            .map(append_exec_ex_command)
            .collect::<sd_basic::Result<Vec<_>>>()?,
    )?)
}

fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

fn write_setting(m: &mut Manager, u: UnitIdx, flags: UnitWriteFlags, name: &str, setting: &str) {
    // Failures have been logged, and the unit works without its file.
    let _ = unit_write_setting(m, u, flags, name, setting);
}

fn exec_command_flags_to_exec_chars(flags: ExecCommandFlags) -> String {
    let chars = [
        (ExecCommandFlags::IGNORE_FAILURE, '-'),
        (ExecCommandFlags::NO_ENV_EXPAND, ':'),
        (ExecCommandFlags::FULLY_PRIVILEGED, '+'),
        (ExecCommandFlags::NO_SETUID, '!'),
        (ExecCommandFlags::VIA_SHELL, '|'),
    ];
    chars
        .iter()
        .filter(|(flag, _)| flags.contains(*flag))
        .map(|(_, c)| *c)
        .collect()
}

/// The setting for a list of commands. It resets the list first, since it is written as a whole each
/// time.
fn exec_command_list_to_setting(name: &str, commands: &[ExecCommand]) -> String {
    let mut s = format!("{name}=\n");
    for c in commands {
        let esc_flags = UnitWriteFlags::ESCAPE_SPECIFIERS
            | if c.flags.contains(ExecCommandFlags::NO_ENV_EXPAND) {
                UnitWriteFlags::ESCAPE_EXEC_SYNTAX
            } else {
                UnitWriteFlags::ESCAPE_EXEC_SYNTAX_ENV
            };
        let via_shell = c.flags.contains(ExecCommandFlags::VIA_SHELL);
        let exec_chars = exec_command_flags_to_exec_chars(c.flags);
        let args = unit_concat_strv(if via_shell { &c.argv[1..] } else { &c.argv }, esc_flags);

        let _ = if via_shell || c.path == c.argv[0] {
            let login = if via_shell && c.argv[0].starts_with('-') {
                "@"
            } else {
                ""
            };
            writeln!(s, "{name}={exec_chars}{login}{args}")
        } else {
            writeln!(
                s,
                "{name}={exec_chars}@{} {args}",
                unit_escape_setting(&c.path, esc_flags)
            )
        };
    }
    s
}

/// Sets `ExecStart=` and the like from `a(sasb)`, or from `a(sasas)` if the name ends in `Ex`.
pub fn bus_set_transient_exec_command(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: impl Fn(&mut Unit) -> &mut Vec<ExecCommand>,
) -> BusResult<bool> {
    // The setting is ExecStart=, not ExecStartEx=.
    let ex_prop = name.strip_suffix("Ex");
    let written_name = ex_prop.unwrap_or(name);

    let entries: Vec<(&str, Vec<String>, sd_basic::Result<ExecCommandFlags>)> = if ex_prop.is_some()
    {
        let entries: Vec<(&str, Vec<String>, Vec<&str>)> = message.read()?;
        entries
            .into_iter()
            .map(|(p, argv, opts)| (p, argv, exec_command_flags_from_strv(&opts)))
            .collect()
    } else {
        let entries: Vec<(&str, Vec<String>, bool)> = message.read()?;
        let flags = |ignore| {
            if ignore {
                ExecCommandFlags::IGNORE_FAILURE
            } else {
                ExecCommandFlags::empty()
            }
        };
        entries
            .into_iter()
            .map(|(p, argv, ignore)| (p, argv, Ok(flags(ignore))))
            .collect()
    };

    let mut commands = Vec::with_capacity(entries.len());
    for (mut path, mut argv, command_flags) in entries {
        let command_flags = command_flags?;
        if !command_flags.contains(ExecCommandFlags::VIA_SHELL) {
            if !filename_or_absolute_path_is_valid(path) {
                return Err(invalid_args(format!(
                    "\"{path}\" is neither a valid executable name nor an absolute path"
                )));
            }
            if argv.is_empty() {
                return Err(invalid_args(format!("\"{name}\" argv cannot be empty")));
            }
        } else {
            // Whatever the client says, it is the shell.
            path = "/bin/sh";
            match argv.first_mut() {
                None => argv.push("sh".into()),
                Some(argv0) => *argv0 = if argv0.starts_with('-') { "-sh" } else { "sh" }.into(),
            }
        }
        commands.push(ExecCommand {
            path: path_simplify(path),
            argv,
            flags: command_flags,
            ..ExecCommand::default()
        });
    }

    if !flags.is_noop() {
        let list = field(&mut m[u]);
        if commands.is_empty() {
            list.clear();
        } else {
            list.append(&mut commands);
        }
        let setting = exec_command_list_to_setting(written_name, list);
        write_setting(m, u, flags, written_name, &setting);
    }
    Ok(true)
}

pub fn bus_set_transient_exec_preserve_mode(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    set: impl FnOnce(&mut Unit, ExecPreserveMode),
) -> BusResult<bool> {
    let parse = |s: &str| ExecPreserveMode::from_string_with_boolean(s, ExecPreserveMode::Yes);
    bus_set_transient_parse(m, u, name, message, flags, parse, set)
}

string_table! {
    /// Lists of paths that may begin with `-` and `+`, and are written as one line.
    enum PathList {
        ReadWriteDirectories = "ReadWriteDirectories",
        ReadOnlyDirectories = "ReadOnlyDirectories",
        InaccessibleDirectories = "InaccessibleDirectories",
        ReadWritePaths = "ReadWritePaths",
        ReadOnlyPaths = "ReadOnlyPaths",
        InaccessiblePaths = "InaccessiblePaths",
        ExecPaths = "ExecPaths",
        NoExecPaths = "NoExecPaths",
        ExtensionDirectories = "ExtensionDirectories",
    }
}

impl PathList {
    fn field(self, c: &mut ExecContext) -> &mut Vec<String> {
        match self {
            Self::ReadWriteDirectories | Self::ReadWritePaths => &mut c.read_write_paths,
            Self::ReadOnlyDirectories | Self::ReadOnlyPaths => &mut c.read_only_paths,
            Self::InaccessibleDirectories | Self::InaccessiblePaths => &mut c.inaccessible_paths,
            Self::ExecPaths => &mut c.exec_paths,
            Self::NoExecPaths => &mut c.no_exec_paths,
            Self::ExtensionDirectories => &mut c.extension_directories,
        }
    }
}

fn set_transient_path_list(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    list: PathList,
) -> BusResult<bool> {
    let mut l: Vec<String> = message.read()?;
    for p in &mut l {
        let path = p.strip_prefix('-').unwrap_or(p);
        let path = path.strip_prefix('+').unwrap_or(path);
        if !path_is_absolute(path) {
            return Err(invalid_args(format!("Invalid {name}")));
        }
        let simplified = format!("{}{}", &p[..p.len() - path.len()], path_simplify(path));
        *p = simplified;
    }

    if !flags.is_noop() {
        let dirs = list.field(m[u].exec_mut());
        if l.is_empty() {
            dirs.clear();
        } else {
            strv_extend_strv(dirs, &l, true);
        }
        let setting = format!(
            "{name}={}",
            unit_concat_strv(&l, UnitWriteFlags::ESCAPE_SPECIFIERS)
        );
        write_setting(m, u, flags, name, &setting);
    }
    Ok(true)
}

fn set_transient_root_image_options(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let mut format_str = String::new();
    let options = bus_read_mount_options(message, Some((&mut format_str, " ")))?;

    if !flags.is_noop() {
        let c = m[u].exec_mut();
        if let Some(options) = options {
            match &mut c.root_image_options {
                None => c.root_image_options = Some(Box::new(options)),
                Some(current) => {
                    // An empty string unsets.
                    for (current, new) in current.options.iter_mut().zip(options.options) {
                        if let Some(new) = new {
                            *current = Some(new).filter(|s| !s.is_empty());
                        }
                    }
                }
            }
            let setting = format!("{name}={format_str}");
            write_setting(
                m,
                u,
                flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
                name,
                &setting,
            );
        } else {
            c.root_image_options = None;
            write_setting(m, u, flags, name, &format!("{name}="));
        }
    }
    Ok(true)
}

/// `RootHash` and `RootHashSignature`, which replace the path the same could have been read from.
fn set_transient_root_hash(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    encode: fn(&[u8]) -> String,
    field: fn(&mut ExecContext) -> (&mut Vec<u8>, &mut Option<String>),
) -> BusResult<bool> {
    let decoded: &[u8] = message.read()?;
    if !flags.is_noop() {
        let (data, path) = field(m[u].exec_mut());
        *data = decoded.into();
        *path = None;
        let encoded = if decoded.is_empty() {
            String::new()
        } else {
            encode(decoded)
        };
        write_setting(m, u, flags, name, &format!("{name}={encoded}"));
    }
    Ok(true)
}

fn set_transient_log_filter_patterns(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let (mut allow_list, mut deny_list) = (Vec::new(), Vec::new());
    for (is_allowlist, pattern) in message.read::<Vec<(bool, &str)>>()? {
        if pattern.is_empty() {
            continue;
        }
        pattern_compile_and_log(pattern, PatternCompileCase::Auto)?;
        if is_allowlist {
            &mut allow_list
        } else {
            &mut deny_list
        }
        .push(pattern);
    }

    if !flags.is_noop() {
        let c = m[u].exec_mut();
        if allow_list.is_empty() && deny_list.is_empty() {
            c.log_filter_allowed_patterns.clear();
            c.log_filter_denied_patterns.clear();
            write_setting(m, u, flags, name, &format!("{name}="));
        } else {
            c.log_filter_allowed_patterns
                .extend(allow_list.iter().map(|p| (*p).to_owned()));
            c.log_filter_denied_patterns
                .extend(deny_list.iter().map(|p| (*p).to_owned()));
            for p in allow_list {
                write_setting(m, u, flags, name, &format!("{name}={p}"));
            }
            for p in deny_list {
                write_setting(m, u, flags, name, &format!("{name}=~{p}"));
            }
        }
    }
    Ok(true)
}

fn set_transient_protect_hostname_ex(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let (s, h): (&str, &str) = message.read()?;
    if !h.is_empty() && !hostname_is_valid(h, ValidHostnameFlags::empty()) {
        return Err(invalid_args(format!(
            "Invalid hostname in {name} setting: {h}"
        )));
    }
    let t = ProtectHostname::from_string_with_boolean(s, ProtectHostname::Yes)
        .filter(|t| *t != ProtectHostname::No || h.is_empty())
        .ok_or_else(|| invalid_args(format!("Invalid {name} setting: {s}")))?;

    if !flags.is_noop() {
        let c = m[u].exec_mut();
        c.protect_hostname = t;
        c.private_hostname = empty_to_null(Some(h)).map(Into::into);
        let setting = format!(
            "ProtectHostname={t}{}{h}",
            if h.is_empty() { "" } else { ":" }
        );
        write_setting(m, u, flags, name, &setting);
    }
    Ok(true)
}

fn set_transient_restrict_file_systems(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let (allow_list, l): (bool, Vec<&str>) = message.read()?;
    if flags.is_noop() {
        return Ok(true);
    }

    if l.is_empty() {
        let c = m[u].exec_mut();
        c.restrict_filesystems_allow_list = false;
        c.restrict_filesystems.clear();
        c.restrict_filesystems_set = false;
        write_setting(m, u, flags, name, "RestrictFileSystems=");
        return Ok(true);
    }

    let id = m[u].id.clone();
    let c = m[u].exec_mut();
    if !c.restrict_filesystems_set {
        c.restrict_filesystems_allow_list = allow_list;
    }
    for s in &l {
        bpf_restrict_fs_parse_filesystem(transient_location(&id), s, c, !allow_list, true);
    }

    let setting = format!(
        "{name}={}{}",
        if allow_list { "" } else { "~" },
        strv_join(&l, " ")
    );
    write_setting(m, u, flags, name, &setting);
    Ok(true)
}

/// For messages about the value of a property, which has no place in a file.
fn transient_location(unit: &str) -> SyntaxLocation<'_> {
    SyntaxLocation {
        unit: Some(unit),
        config_file: None,
        config_line: 0,
    }
}

fn set_transient_supplementary_groups(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    const VALID: ValidUserFlags = ValidUserFlags::ALLOW_NUMERIC
        .union(ValidUserFlags::RELAX)
        .union(ValidUserFlags::WARN);

    let l: Vec<&str> = message.read()?;
    if l.iter()
        .any(|p| !p.is_empty() && !valid_user_group_name(p, VALID))
    {
        return Err(invalid_args("Invalid supplementary group names"));
    }

    if !flags.is_noop() {
        let groups = &mut m[u].exec_mut().supplementary_groups;
        if l.is_empty() {
            groups.clear();
            write_setting(m, u, flags, name, &format!("{name}="));
        } else {
            strv_extend_strv(groups, &l, true);
            let setting = format!("{name}={}", strv_join(groups, " "));
            write_setting(
                m,
                u,
                flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
                name,
                &setting,
            );
        }
    }
    Ok(true)
}

fn set_transient_set_credential(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let encrypted = name.ends_with("Encrypted");
    let credentials: Vec<(&str, &[u8])> = message.read()?;
    for (id, data) in &credentials {
        exec_context_apply_set_credential(m, u, id, data, encrypted, flags).map_err(
            |(e, text)| match e {
                Errno::EINVAL => invalid_args(format!("{}: {id}", text.unwrap_or(""))),
                e => e.into(),
            },
        )?;
    }

    if !flags.is_noop() && credentials.is_empty() {
        m[u].exec_mut().set_credentials.clear();
        write_setting(m, u, flags, name, &format!("{name}="));
    }
    Ok(true)
}

fn set_transient_load_credential(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let encrypted = name.ends_with("Encrypted");
    let credentials: Vec<(&str, &str)> = message.read()?;
    for (id, source) in &credentials {
        if !credential_name_valid(id) {
            return Err(invalid_args(format!("Credential ID is invalid: {id}")));
        }
        if !(if path_is_absolute(source) {
            path_is_normalized(source)
        } else {
            credential_name_valid(source)
        }) {
            return Err(invalid_args(format!(
                "Credential source is invalid: {source}"
            )));
        }
        if !flags.is_noop() {
            exec_context_put_load_credential(m[u].exec_mut(), id, source, encrypted)?;
            let setting = format!("{name}={id}:{source}");
            write_setting(
                m,
                u,
                flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
                name,
                &setting,
            );
        }
    }

    if !flags.is_noop() && credentials.is_empty() {
        m[u].exec_mut().load_credentials.clear();
        write_setting(m, u, flags, name, &format!("{name}="));
    }
    Ok(true)
}

fn set_transient_import_credential(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let credentials: Vec<(&str, &str)> = if name == "ImportCredentialEx" {
        message.read()?
    } else {
        message
            .read::<Vec<&str>>()?
            .into_iter()
            .map(|glob| (glob, ""))
            .collect()
    };
    for (glob, rename) in &credentials {
        if !credential_glob_valid(glob) {
            return Err(invalid_args(format!(
                "Credential name or glob is invalid: {glob}"
            )));
        }
        let rename = empty_to_null(Some(rename));
        if let Some(rename) = rename
            && !credential_name_valid(rename)
        {
            return Err(invalid_args(format!(
                "Credential name is invalid: {rename}"
            )));
        }
        if !flags.is_noop() {
            exec_context_put_import_credential(m[u].exec_mut(), glob, rename)?;
            let rename = rename.map_or_else(String::new, |r| format!(":{r}"));
            let setting = format!("ImportCredential={glob}{rename}");
            write_setting(
                m,
                u,
                flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
                name,
                &setting,
            );
        }
    }

    if !flags.is_noop() && credentials.is_empty() {
        m[u].exec_mut().import_credentials.clear();
        write_setting(m, u, flags, name, &format!("{name}="));
    }
    Ok(true)
}

fn set_transient_log_extra_fields(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    // The type is an array of bytes and not a string because that is what fields of the journal are.
    // Binary data makes little sense for units though, and is refused until there is a use for it.
    let fields: Vec<&[u8]> = message.read()?;
    for p in &fields {
        if p.contains(&0) {
            return Err(invalid_args("Journal field contains zero byte"));
        }
        let eq = p.iter().position(|b| *b == b'=');
        let eq = eq.ok_or_else(|| invalid_args("Journal field contains no '=' character"))?;
        if !std::str::from_utf8(&p[..eq]).is_ok_and(|field| journal_field_valid(field, false)) {
            return Err(invalid_args("Journal field invalid"));
        }
        // Unlike str::from_utf8() this refuses non-characters, too.
        if !utf8_is_valid(p) {
            return Err(invalid_args("Journal field is not valid UTF-8"));
        }

        if !flags.is_noop() {
            let log_extra_fields = &mut m[u].exec_mut().log_extra_fields;
            if log_extra_fields.len() >= LOG_EXTRA_FIELDS_MAX {
                return Err(invalid_args("Too many extra log fields."));
            }
            log_extra_fields.push(p.to_vec());
            let flags = flags | UnitWriteFlags::ESCAPE_SPECIFIERS | UnitWriteFlags::ESCAPE_C;
            write_setting(
                m,
                u,
                flags,
                name,
                &format!("LogExtraFields={}", String::from_utf8_lossy(p)),
            );
        }
    }

    if !flags.is_noop() && fields.is_empty() {
        m[u].exec_mut().log_extra_fields.clear();
        write_setting(m, u, flags, name, "LogExtraFields=");
    }
    Ok(true)
}

fn syscall_parse_flags(invert: bool, allow_list: bool) -> SeccompParseFlags {
    let mut flags = SeccompParseFlags::LOG | SeccompParseFlags::PERMISSIVE;
    flags.set(SeccompParseFlags::INVERT, invert);
    flags.set(SeccompParseFlags::ALLOW_LIST, allow_list);
    flags
}

fn set_transient_syscall_filter(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let (allow_list, l): (bool, Vec<&str>) = message.read()?;
    if flags.is_noop() {
        return Ok(true);
    }

    let id = m[u].id.clone();
    let c = m[u].exec_mut();
    if l.is_empty() {
        c.syscall_allow_list = false;
        c.syscall_filter.clear();
        c.syscall_filter_set = false;
        write_setting(m, u, flags, name, "SystemCallFilter=");
        return Ok(true);
    }

    if !c.syscall_filter_set {
        c.syscall_filter_set = true;
        c.syscall_allow_list = allow_list;
        if allow_list {
            let flags = SeccompParseFlags::PERMISSIVE | SeccompParseFlags::ALLOW_LIST;
            seccomp_parse_syscall_filter(
                "@default",
                -1,
                &mut c.syscall_filter,
                flags,
                transient_location(&id),
            )?;
        }
    }

    let parse_flags = syscall_parse_flags(!allow_list, c.syscall_allow_list);
    for s in &l {
        let (n, e) = parse_syscall_and_errno(s)?;
        if allow_list && e >= 0 {
            return Err(Errno::EINVAL.into());
        }
        seccomp_parse_syscall_filter(
            &n,
            e,
            &mut c.syscall_filter,
            parse_flags,
            transient_location(&id),
        )?;
    }

    let setting = format!(
        "SystemCallFilter={}{}",
        if allow_list { "" } else { "~" },
        strv_join(&l, " ")
    );
    write_setting(m, u, flags, name, &setting);
    Ok(true)
}

fn set_transient_syscall_log(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let (allow_list, l): (bool, Vec<&str>) = message.read()?;
    if flags.is_noop() {
        return Ok(true);
    }

    let id = m[u].id.clone();
    let c = m[u].exec_mut();
    if l.is_empty() {
        c.syscall_log_allow_list = false;
        c.syscall_log.clear();
        c.syscall_log_set = false;
        write_setting(m, u, flags, name, "SystemCallLog=");
        return Ok(true);
    }

    if !c.syscall_log_set {
        c.syscall_log_set = true;
        c.syscall_log_allow_list = allow_list;
    }

    let parse_flags = syscall_parse_flags(!allow_list, c.syscall_log_allow_list);
    let filter: &mut SyscallFilter = &mut c.syscall_log;
    for s in &l {
        seccomp_parse_syscall_filter(s, -1, filter, parse_flags, transient_location(&id))?;
    }

    let setting = format!(
        "SystemCallLog={}{}",
        if allow_list { "" } else { "~" },
        strv_join(&l, " ")
    );
    write_setting(m, u, flags, name, &setting);
    Ok(true)
}

fn set_transient_syscall_archs(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let l: Vec<&str> = message.read()?;
    if !flags.is_noop() {
        let archs = &mut m[u].exec_mut().syscall_archs;
        if l.is_empty() {
            archs.clear();
        } else {
            parse_syscall_archs(&l, archs)?;
        }
        write_setting(m, u, flags, name, &format!("{name}={}", strv_join(&l, " ")));
    }
    Ok(true)
}

fn set_transient_address_families(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let (allow_list, l): (bool, Vec<&str>) = message.read()?;
    if flags.is_noop() {
        return Ok(true);
    }

    let c = m[u].exec_mut();
    if l.is_empty() {
        c.address_families_allow_list = allow_list;
        c.address_families.clear();
        let setting = format!(
            "RestrictAddressFamilies={}",
            if allow_list { "none" } else { "" }
        );
        write_setting(m, u, flags, name, &setting);
        return Ok(true);
    }

    if c.address_families.is_empty() {
        c.address_families_allow_list = allow_list;
    }
    for s in &l {
        let af = af_from_name(s)?;
        if allow_list == c.address_families_allow_list {
            c.address_families.insert(af);
        } else {
            c.address_families.shift_remove(&af);
        }
    }

    let setting = format!(
        "RestrictAddressFamilies={}{}",
        if allow_list { "" } else { "~" },
        strv_join(&l, " ")
    );
    write_setting(m, u, flags, name, &setting);
    Ok(true)
}

fn set_transient_cpu_set(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut ExecContext) -> &mut CpuSet,
) -> BusResult<bool> {
    let a: &[u8] = message.read()?;
    let set = cpu_set_from_dbus(a)?;
    if !flags.is_noop() {
        let cpuset = field(m[u].exec_mut());
        if a.is_empty() {
            *cpuset = CpuSet::default();
        } else {
            cpu_set_add_set(cpuset, &set)?;
        }
        write_setting(
            m,
            u,
            flags,
            name,
            &format!("{name}={}", cpu_set_to_string(&set)),
        );
    }
    Ok(true)
}

fn set_transient_working_directory(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let s: &str = message.read()?;
    let (missing_ok, s) = s.strip_prefix('-').map_or((false, s), |s| (true, s));
    let is_home = s == "~";
    let mut simplified = None;

    // A lone dash is refused, only the empty string is not looked at.
    if !is_home && (missing_ok || !s.is_empty()) {
        if !path_is_absolute(s) {
            return Err(invalid_args(
                "WorkingDirectory= expects an absolute path or '~'",
            ));
        }
        let path = path_simplify(s);
        if !path_is_normalized(&path) {
            return Err(invalid_args(
                "WorkingDirectory= expects a normalized path or '~'",
            ));
        }
        simplified = Some(path);
    }

    if !flags.is_noop() {
        let wd = if is_home {
            "~"
        } else {
            simplified.as_deref().unwrap_or("")
        };
        let setting = format!("WorkingDirectory={}{wd}", if missing_ok { "-" } else { "" });
        let c = m[u].exec_mut();
        c.working_directory = simplified;
        c.working_directory_home = is_home;
        c.working_directory_missing_ok = missing_ok;
        write_setting(
            m,
            u,
            flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
            name,
            &setting,
        );
    }
    Ok(true)
}

fn set_transient_stdio_fdname(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    fileno: usize,
) -> BusResult<bool> {
    let s: &str = message.read()?;
    if !s.is_empty() && !fdname_is_valid(s) {
        return Err(invalid_args("Invalid file descriptor name"));
    }

    if !flags.is_noop() {
        let c = m[u].exec_mut();
        c.stdio_fdname[fileno] = empty_to_null(Some(s)).map(Into::into);
        let setting = match fileno {
            STDIN => {
                c.std_input = ExecInput::NamedFd;
                "StandardInput"
            }
            STDOUT => {
                c.std_output = ExecOutput::NamedFd;
                "StandardOutput"
            }
            _ => {
                c.std_error = ExecOutput::NamedFd;
                "StandardError"
            }
        };
        let setting = format!(
            "{setting}=fd:{}",
            exec_context_fdname(c, fileno).unwrap_or("")
        );
        write_setting(
            m,
            u,
            flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
            name,
            &setting,
        );
    }
    Ok(true)
}

/// `set` stores the kind of input or output and returns how the setting begins.
fn set_transient_stdio_file(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    fileno: usize,
    set: fn(&mut ExecContext) -> &'static str,
) -> BusResult<bool> {
    let s: &str = message.read()?;
    if !path_is_absolute(s) {
        return Err(invalid_args(format!("Path {s} is not absolute")));
    }
    if !path_is_normalized(s) {
        return Err(invalid_args(format!("Path {s} is not normalized")));
    }

    if !flags.is_noop() {
        let c = m[u].exec_mut();
        c.stdio_file[fileno] = Some(s.into());
        let setting = format!("{}:{s}", set(c));
        write_setting(
            m,
            u,
            flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
            name,
            &setting,
        );
    }
    Ok(true)
}

fn set_transient_environment_files(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let mut l = Vec::new();
    for (path, optional) in message.read::<Vec<(&str, bool)>>()? {
        if !path_is_absolute(path) {
            return Err(invalid_args(format!("Path {path} is not absolute.")));
        }
        l.push(format!("{}{path}", if optional { "-" } else { "" }));
    }

    if !flags.is_noop() {
        let files = &mut m[u].exec_mut().environment_files;
        if l.is_empty() {
            files.clear();
            write_setting(m, u, flags, name, "EnvironmentFile=");
        } else {
            let mut joined = String::from("EnvironmentFile=\n");
            for i in files.iter().chain(&l) {
                let _ = writeln!(joined, "EnvironmentFile={}", specifier_escape(i));
            }
            strv_extend_strv(files, &l, true);
            write_setting(m, u, flags, name, &joined);
        }
    }
    Ok(true)
}

fn set_transient_pass_environment(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let l: Vec<String> = message.read()?;
    if l.len() > ENVIRONMENT_ASSIGNMENTS_MAX {
        return Err(Error::new(
            SD_BUS_ERROR_LIMITS_EXCEEDED,
            "Too many environment variable names.",
        ));
    }
    if !strv_env_name_is_valid(&l) {
        return Err(invalid_args("Invalid PassEnvironment= block."));
    }

    if !flags.is_noop() {
        let pass_environment = &mut m[u].exec_mut().pass_environment;
        if l.is_empty() {
            pass_environment.clear();
        } else {
            strv_extend_strv(pass_environment, &l, true);
        }
        let setting = format!(
            "PassEnvironment={}",
            unit_concat_strv(&l, UnitWriteFlags::ESCAPE_SPECIFIERS)
        );
        write_setting(m, u, flags, name, &setting);
    }
    Ok(true)
}

fn set_transient_unset_environment(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let l: Vec<String> = message.read()?;
    if l.len() > ENVIRONMENT_ASSIGNMENTS_MAX {
        return Err(Error::new(
            SD_BUS_ERROR_LIMITS_EXCEEDED,
            "Too many environment variable names or assignments.",
        ));
    }
    if !strv_env_name_or_assignment_is_valid(&l) {
        return Err(invalid_args("Invalid UnsetEnvironment= list."));
    }

    if !flags.is_noop() {
        let unset_environment = &mut m[u].exec_mut().unset_environment;
        if l.is_empty() {
            unset_environment.clear();
        } else {
            *unset_environment = strv_env_merge(&[unset_environment.as_slice(), &l]);
        }
        let joined = unit_concat_strv(
            &l,
            UnitWriteFlags::ESCAPE_SPECIFIERS | UnitWriteFlags::ESCAPE_C,
        );
        write_setting(m, u, flags, name, &format!("UnsetEnvironment={joined}"));
    }
    Ok(true)
}

fn set_transient_exec_search_path(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let l: Vec<&str> = message.read()?;
    if l.iter()
        .any(|p| !path_is_absolute(p) || !path_is_normalized(p) || p.contains(':'))
    {
        return Err(invalid_args(format!("Invalid {name}")));
    }

    if !flags.is_noop() {
        let exec_search_path = &mut m[u].exec_mut().exec_search_path;
        if l.is_empty() {
            exec_search_path.clear();
        } else {
            strv_extend_strv(exec_search_path, &l, true);
        }
        let setting = format!("ExecSearchPath={}", strv_join(exec_search_path, ":"));
        write_setting(
            m,
            u,
            flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
            name,
            &setting,
        );
    }
    Ok(true)
}

fn set_transient_exec_dir(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    dt: ExecDirectoryType,
) -> BusResult<bool> {
    let l: Vec<String> = message.read()?;
    for p in &l {
        if !path_is_normalized(p) {
            return Err(invalid_args(format!("{name}= path is not normalized: {p}")));
        }
        if path_is_absolute(p) {
            return Err(invalid_args(format!("{name}= path is absolute: {p}")));
        }
        if path_startswith(p, "private").is_some() {
            return Err(invalid_args(format!(
                "{name}= path can't be 'private': {p}"
            )));
        }
    }

    if !flags.is_noop() {
        let d = &mut m[u].exec_mut().directories[dt as usize];
        if l.is_empty() {
            // exec_directory_done() resets the mode, but not the quota.
            d.items.clear();
            d.mode = 0o755;
        } else {
            for source in &l {
                exec_directory_add(d, source, None, ExecDirectoryFlags::empty())?;
            }
            exec_directory_sort(d);
        }
        let setting = format!(
            "{name}={}",
            unit_concat_strv(&l, UnitWriteFlags::ESCAPE_SPECIFIERS)
        );
        write_setting(m, u, flags, name, &setting);
    }
    Ok(true)
}

fn set_transient_exec_dir_symlink(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
    flags: UnitWriteFlags,
    dt: ExecDirectoryType,
) -> BusResult<bool> {
    for (source, destination, symlink_flags) in message.read::<Vec<(&str, &str, u64)>>()? {
        let public = u32::try_from(symlink_flags)
            .ok()
            .and_then(ExecDirectoryFlags::from_bits);
        let public = public
            .filter(|f| EXEC_DIRECTORY_FLAGS_PUBLIC.contains(*f))
            .ok_or_else(|| invalid_args(format!("Invalid 'flags' parameter '{symlink_flags}'")))?;
        if !path_is_valid(source) {
            return Err(invalid_args(format!("Source path {source} is not valid.")));
        }
        if path_is_absolute(source) {
            return Err(invalid_args(format!("Source path {source} is absolute.")));
        }
        if !path_is_normalized(source) {
            return Err(invalid_args(format!(
                "Source path {source} is not normalized."
            )));
        }
        let destination = empty_to_null(Some(destination));
        if let Some(destination) = destination {
            if !path_is_valid(destination) {
                return Err(invalid_args(format!(
                    "Destination path {destination} is not valid."
                )));
            }
            if path_is_absolute(destination) {
                return Err(invalid_args(format!(
                    "Destination path {destination} is absolute."
                )));
            }
            if !path_is_normalized(destination) {
                return Err(invalid_args(format!(
                    "Destination path {destination} is not normalized."
                )));
            }
        }

        if !flags.is_noop() {
            exec_directory_add(
                &mut m[u].exec_mut().directories[dt as usize],
                source,
                destination,
                public,
            )?;

            let read_only = public.contains(ExecDirectoryFlags::READ_ONLY);
            // With the escapes, so that it can be parsed again. For a directory without a symlink but with
            // flags upstream prints a null pointer here.
            let setting = format!(
                "{dt}={}{}{}{}",
                xescape(source, ":"),
                if destination.is_some() || read_only {
                    ":"
                } else {
                    ""
                },
                destination.map_or_else(String::new, |d| xescape(d, ":")),
                if read_only { ":ro" } else { "" },
            );
            write_setting(
                m,
                u,
                flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
                dt.as_str(),
                &setting,
            );
        }
    }

    exec_directory_sort(&mut m[u].exec_mut().directories[dt as usize]);
    Ok(true)
}

fn set_transient_exec_quota(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    dt: ExecDirectoryType,
) -> BusResult<bool> {
    let (quota_absolute, quota_scale, enforce_flag): (u64, u32, &str) = message.read()?;
    let quota_enforce = parse_boolean(enforce_flag)?;

    if !flags.is_noop() {
        let q = &mut m[u].exec_mut().directories[dt as usize].exec_quota;
        let mut value = String::new();
        if quota_enforce {
            q.quota_absolute = quota_absolute;
            q.quota_scale = quota_scale;
            value = if quota_absolute != u64::MAX {
                quota_absolute.to_string()
            } else {
                format!("{}%", uint32_scale_to_percent(quota_scale))
            };
        }
        q.quota_enforce = quota_enforce;
        write_setting(m, u, flags, name, &format!("{name}={value}"));
    }
    Ok(true)
}

/// `AppArmorProfile` and `SmackProcessLabel`
fn set_transient_label(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut ExecContext) -> (&mut Option<String>, &mut bool),
) -> BusResult<bool> {
    let (ignore, s): (bool, &str) = message.read()?;
    if !flags.is_noop() {
        let (label, label_ignore) = field(m[u].exec_mut());
        *label = empty_to_null(Some(s)).map(Into::into);
        *label_ignore = ignore && !s.is_empty();
        let setting = format!("{name}={}{s}", if ignore { "-" } else { "" });
        write_setting(
            m,
            u,
            flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
            name,
            &setting,
        );
    }
    Ok(true)
}

fn set_transient_bind_paths(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let paths: Vec<(&str, &str, bool, u64)> = message.read()?;
    for (source, destination, ignore_enoent, mount_flags) in &paths {
        if !path_is_absolute(source) {
            return Err(invalid_args(format!(
                "Source path {source} is not absolute."
            )));
        }
        if !path_is_absolute(destination) {
            return Err(invalid_args(format!(
                "Destination path {destination} is not absolute."
            )));
        }
        let recursive = match *mount_flags {
            0 => false,
            libc::MS_REC => true,
            _ => return Err(invalid_args("Unknown mount flags.")),
        };

        if !flags.is_noop() {
            let bind_mount = BindMount {
                source: (*source).into(),
                destination: (*destination).into(),
                read_only: name.contains("ReadOnly"),
                recursive,
                ignore_enoent: *ignore_enoent,
                ..BindMount::default()
            };
            m[u].exec_mut().bind_mounts.push(bind_mount);

            let setting = format!(
                "{name}={}{source}:{destination}:{}",
                if *ignore_enoent { "-" } else { "" },
                if recursive { "rbind" } else { "norbind" }
            );
            write_setting(
                m,
                u,
                flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
                name,
                &setting,
            );
        }
    }

    // This resets the paths of both properties.
    if !flags.is_noop() && paths.is_empty() {
        m[u].exec_mut().bind_mounts.clear();
        write_setting(m, u, flags, name, &format!("{name}="));
    }
    Ok(true)
}

fn set_transient_temporary_file_system(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let file_systems: Vec<(&str, &str)> = message.read()?;
    for (path, options) in &file_systems {
        if !path_is_absolute(path) {
            return Err(invalid_args(format!("Mount point {path} is not absolute.")));
        }
        if !flags.is_noop() {
            temporary_filesystem_add(
                &mut m[u].exec_mut().temporary_filesystems,
                path,
                Some(options),
            );
            let setting = format!("{name}={path}:{options}");
            write_setting(
                m,
                u,
                flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
                name,
                &setting,
            );
        }
    }

    if !flags.is_noop() && file_systems.is_empty() {
        m[u].exec_mut().temporary_filesystems.clear();
        write_setting(m, u, flags, name, &format!("{name}="));
    }
    Ok(true)
}

/// Returns false if there is no such resource.
fn set_transient_rlimit(
    m: &mut Manager,
    u: UnitIdx,
    suffix: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let (resource, suffix, is_soft) =
        match (rlimit_from_string(suffix), suffix.strip_suffix("Soft")) {
            (Some(ri), _) => (ri, suffix, false),
            (None, Some(n)) => match rlimit_from_string(n) {
                Some(ri) => (ri, n, true),
                None => return Ok(false),
            },
            (None, None) => return Ok(false),
        };
    let name = format!("Limit{suffix}");

    // RLIM_INFINITY and UINT64_MAX are the same.
    let x: u64 = message.read()?;

    if !flags.is_noop() {
        let rlimit = &mut m[u].exec_mut().rlimit[resource as usize];
        // If the limit is not there yet both halves get the value.
        let mut nl = rlimit.unwrap_or(libc::rlimit {
            rlim_cur: x,
            rlim_max: x,
        });
        if is_soft {
            nl.rlim_cur = x;
        } else {
            nl.rlim_max = x;
        }
        *rlimit = Some(nl);
        write_setting(
            m,
            u,
            flags,
            &name,
            &format!("{name}={}", rlimit_format(&nl)),
        );
    }
    Ok(true)
}

/// Reads the rest of an image, `a(ss)`, and appends all of it to `format_str`.
fn read_mount_image(
    message: &Message,
    paths: &str,
    ignore_enoent: bool,
    format_str: &mut String,
) -> BusResult<Option<MountOptions>> {
    strextend_with_separator(
        format_str,
        " ",
        &format!("{}{paths}", if ignore_enoent { "-" } else { "" }),
    );
    bus_read_mount_options(message, Some((format_str, ":")))
}

fn set_transient_images(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    flags: UnitWriteFlags,
    mut images: Vec<MountImage>,
    format_str: &str,
    field: fn(&mut ExecContext) -> &mut Vec<MountImage>,
) {
    if !flags.is_noop() {
        let list = field(m[u].exec_mut());
        if images.is_empty() {
            list.clear();
            write_setting(m, u, flags, name, &format!("{name}="));
        } else {
            list.append(&mut images);
            let flags = flags | UnitWriteFlags::ESCAPE_C | UnitWriteFlags::ESCAPE_SPECIFIERS;
            write_setting(m, u, flags, name, &format!("{name}={format_str}"));
        }
    }
}

fn set_transient_mount_images(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let mut format_str = String::new();
    let mut images = Vec::new();

    enter_container(message, b'a', "(ssba(ss))")?;
    while !message.at_end(false)? {
        enter_container(message, b'r', "ssba(ss)")?;
        let (source, destination, permissive): (&str, &str, bool) = message.read_args()?;

        if !path_is_absolute(source) {
            return Err(invalid_args(format!(
                "Source path {source} is not absolute."
            )));
        }
        if !path_is_normalized(source) {
            return Err(invalid_args(format!(
                "Source path {source} is not normalized."
            )));
        }
        if !path_is_absolute(destination) {
            return Err(invalid_args(format!(
                "Destination path {destination} is not absolute."
            )));
        }
        if !path_is_normalized(destination) {
            return Err(invalid_args(format!(
                "Destination path {destination} is not normalized."
            )));
        }

        // With the escapes, so that it can be parsed again.
        let paths = format!(
            "{}:{}",
            shell_escape(source, ":"),
            shell_escape(destination, ":")
        );
        let mount_options = read_mount_image(message, &paths, permissive, &mut format_str)?;
        message.exit_container()?;

        let image = MountImage {
            source: source.into(),
            destination: Some(destination.into()),
            mount_options,
            ignore_enoent: permissive,
            kind: MountImageType::Discrete,
        };
        images.push(image);
    }
    message.exit_container()?;

    set_transient_images(m, u, name, flags, images, &format_str, |c| {
        &mut c.mount_images
    });
    Ok(true)
}

fn set_transient_extension_images(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let mut format_str = String::new();
    let mut images = Vec::new();

    enter_container(message, b'a', "(sba(ss))")?;
    while !message.at_end(false)? {
        enter_container(message, b'r', "sba(ss)")?;
        let (source, permissive): (&str, bool) = message.read_args()?;

        if !path_is_absolute(source) {
            return Err(invalid_args(format!(
                "Source path {source} is not absolute."
            )));
        }
        if !path_is_normalized(source) {
            return Err(invalid_args(format!(
                "Source path {source} is not normalized."
            )));
        }

        let mount_options = read_mount_image(
            message,
            &shell_escape(source, ":"),
            permissive,
            &mut format_str,
        )?;
        message.exit_container()?;

        let image = MountImage {
            source: source.into(),
            destination: None,
            mount_options,
            ignore_enoent: permissive,
            kind: MountImageType::Extension,
        };
        images.push(image);
    }
    message.exit_container()?;

    set_transient_images(m, u, name, flags, images, &format_str, |c| {
        &mut c.extension_images
    });
    Ok(true)
}

fn enter_container(message: &Message, type_: u8, contents: &str) -> sd_basic::Result {
    if message.enter_container(type_, Some(contents))? {
        Ok(())
    } else {
        Err(Errno::ENXIO)
    }
}

fn set_transient_image_policy(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut ExecContext) -> &mut Option<ImagePolicy>,
) -> BusResult<bool> {
    let s: &str = message.read()?;
    let Ok(p) = image_policy_from_string(s, true) else {
        return Err(invalid_args(format!(
            "Failed to parse image policy string: {s}"
        )));
    };
    if !flags.is_noop() {
        let setting = format!("{name}={}", image_policy_to_string(Some(&p), true));
        *field(m[u].exec_mut()) = Some(p);
        write_setting(m, u, flags, name, &setting);
    }
    Ok(true)
}

fn set_transient_stdin_data(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let p: &[u8] = message.read()?;
    if !flags.is_noop() {
        let stdin_data = &mut m[u].exec_mut().stdin_data;
        if p.is_empty() {
            stdin_data.clear();
            write_setting(m, u, flags, name, "StandardInputData=");
        } else {
            if stdin_data.len().saturating_add(p.len()) > EXEC_STDIN_DATA_MAX {
                return Err(Errno::E2BIG.into());
            }
            stdin_data.extend_from_slice(p);
            write_setting(
                m,
                u,
                flags,
                name,
                &format!("StandardInputData={}", base64mem(p)),
            );
        }
    }
    Ok(true)
}

/// The integers that are checked and then written in some form, where setting them involves more than
/// one field.
fn set_transient_scheduling(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let q: i32 = message.read()?;
    let (valid, what) = match name {
        "SyslogLevel" => (log_level_is_valid(q), "Log level value out of range"),
        "SyslogFacility" => (
            log_facility_unshifted_is_valid(q),
            "Log facility value out of range",
        ),
        "OOMScoreAdjust" => (
            oom_score_adjust_is_valid(q),
            "OOM score adjust value out of range",
        ),
        "NUMAPolicy" => (
            Mpol::ALL.iter().any(|p| *p as i32 == q),
            "Invalid NUMAPolicy value",
        ),
        "Nice" => (nice_is_valid(q), "Invalid Nice value"),
        "CPUSchedulingPolicy" => (sched_policy_is_valid(q), "Invalid CPU scheduling policy"),
        // RR and FIFO range from 1 to 99, for the others it has to be 0. The policy might be set later,
        // so check the outer bounds only.
        "CPUSchedulingPriority" => ((0..=99).contains(&q), "Invalid CPU scheduling priority"),
        "IOSchedulingClass" => (ioprio_class_is_valid(q), "Invalid IO scheduling class"),
        "IOSchedulingPriority" => (
            ioprio_priority_is_valid(q),
            "Invalid IO scheduling priority",
        ),
        _ => return Ok(false),
    };
    if !valid {
        let with_value = what.starts_with("Invalid");
        return Err(invalid_args(if with_value {
            format!("{what}: {q}")
        } else {
            what.into()
        }));
    }
    if flags.is_noop() {
        return Ok(true);
    }

    let c = m[u].exec_mut();
    let mut value = q.to_string();
    match name {
        "SyslogLevel" => c.syslog_priority = (c.syslog_priority & LOG_FACMASK) | q,
        "SyslogFacility" => c.syslog_priority = (q << 3) | (c.syslog_priority & LOG_PRIMASK),
        "OOMScoreAdjust" => {
            c.oom_score_adjust = q;
            c.oom_score_adjust_set = true;
        }
        "NUMAPolicy" => {
            // Not written, as upstream forgets to.
            c.numa_policy.policy_type = Mpol::ALL.iter().copied().find(|p| *p as i32 == q);
            return Ok(true);
        }
        "Nice" => {
            c.nice = q;
            c.nice_set = true;
        }
        "CPUSchedulingPolicy" => {
            value = sched_policy_to_string_alloc(q)?;
            c.cpu_sched_policy = q;
            let (min, max) = (
                sched_get_priority_min_safe(q),
                sched_get_priority_max_safe(q),
            );
            c.cpu_sched_priority = c.cpu_sched_priority.clamp(min, max);
            c.cpu_sched_set = true;
        }
        "CPUSchedulingPriority" => {
            c.cpu_sched_priority = q;
            c.cpu_sched_set = true;
        }
        "IOSchedulingClass" => {
            value = ioprio_class_to_string_alloc(q)?;
            c.ioprio = ioprio_normalize(ioprio_prio_value(q, ioprio_prio_data(c.ioprio)));
            c.ioprio_is_set = true;
        }
        _ => {
            c.ioprio = ioprio_normalize(ioprio_prio_value(ioprio_prio_class(c.ioprio), q));
            c.ioprio_is_set = true;
        }
    }
    write_setting(m, u, flags, name, &format!("{name}={value}"));
    Ok(true)
}

/// Reads the value from `message` and stores it, if there is a property of that name. All of them
/// can only be set while a transient unit is being created.
#[expect(
    clippy::too_many_lines,
    reason = "a table of all properties, upstream's function of the same name is five times as long"
)]
pub fn bus_exec_context_set_transient_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let flags = flags | UnitWriteFlags::PRIVATE;

    macro_rules! set {
        ($set:ident, $($field:tt)+) => {
            $set(m, u, name, message, flags, |u, v| u.exec_mut().$($field)+ = v)
        };
    }
    macro_rules! set_enum {
        ($type:ident, $field:ident) => {
            bus_set_transient_parse(m, u, name, message, flags, $type::from_string, |u, v| {
                u.exec_mut().$field = v
            })
        };
        // Understands booleans, `$yes` stands for true.
        ($type:ident, $field:ident, $yes:ident) => {
            bus_set_transient_parse(
                m,
                u,
                name,
                message,
                flags,
                |s| $type::from_string_with_boolean(s, $type::$yes),
                |u, v| u.exec_mut().$field = v,
            )
        };
    }
    // For properties that were booleans once.
    macro_rules! set_bool_as_enum {
        ($type:ident, $field:ident, $yes:ident) => {
            bus_set_transient_bool(m, u, name, message, flags, |u, v| {
                u.exec_mut().$field = if v { $type::$yes } else { $type::No }
            })
        };
    }
    // For the ones that took their place: the setting has the old name, and the canonical value.
    macro_rules! set_enum_ex {
        ($type:ident, $field:ident, $yes:ident, $setting:literal) => {{
            let s: &str = message.read()?;
            let t = $type::from_string_with_boolean(s, $type::$yes)
                .ok_or_else(|| invalid_args(format!("Invalid {name} setting: {s}")))?;
            if !flags.is_noop() {
                m[u].exec_mut().$field = t;
                write_setting(m, u, flags, name, &format!(concat!($setting, "={}"), t));
            }
            Ok(true)
        }};
    }
    macro_rules! set_bpf_delegate {
        ($parse:ident, $field:ident) => {
            bus_set_transient_parse_ptr(m, u, name, message, flags, $parse, |u, v| {
                u.exec_mut().$field = v
            })
        };
    }
    macro_rules! set_number_to_string {
        ($to_string:expr, $field:ident) => {
            bus_set_transient_to_string_alloc(
                m,
                u,
                name,
                message,
                flags,
                |v| $to_string(*v),
                |u, v| u.exec_mut().$field = v,
            )
        };
    }

    match name {
        "User" => set!(bus_set_transient_user_relaxed, user),
        "Group" => set!(bus_set_transient_user_relaxed, group),
        "SetLoginEnvironment" => set!(bus_set_transient_tristate, set_login_environment),
        "TTYPath" => set!(bus_set_transient_path, tty_path),
        "RootImage" => set!(bus_set_transient_path, root_image),
        "RootMStack" => set!(bus_set_transient_path, root_mstack),
        "RootImageOptions" => set_transient_root_image_options(m, u, name, message, flags),
        "RootHash" => set_transient_root_hash(
            m,
            u,
            name,
            message,
            flags,
            |p| hexmem(p),
            |c| (&mut c.root_hash, &mut c.root_hash_path),
        ),
        "RootHashPath" => {
            m[u].exec_mut().root_hash.clear();
            bus_set_transient_path(m, u, "RootHash", message, flags, |u, v| {
                u.exec_mut().root_hash_path = v
            })
        }
        "RootHashSignature" => set_transient_root_hash(
            m,
            u,
            name,
            message,
            flags,
            |p| format!("base64:{}", base64mem(p)),
            |c| (&mut c.root_hash_sig, &mut c.root_hash_sig_path),
        ),
        "RootHashSignaturePath" => {
            m[u].exec_mut().root_hash_sig.clear();
            bus_set_transient_path(m, u, "RootHashSignature", message, flags, |u, v| {
                u.exec_mut().root_hash_sig_path = v
            })
        }
        "RootVerity" => set!(bus_set_transient_path, root_verity),
        "RootDirectory" => set!(bus_set_transient_path, root_directory),
        "RootEphemeral" => set!(bus_set_transient_bool, root_ephemeral),
        "SyslogIdentifier" => set!(bus_set_transient_string, syslog_identifier),
        "LogLevelMax" => bus_set_transient_is_valid(
            m,
            u,
            name,
            message,
            flags,
            |v| log_level_is_valid(*v),
            |u, v| u.exec_mut().log_level_max = Some(v),
        ),
        "LogRateLimitIntervalUSec" => set!(bus_set_transient_usec, log_ratelimit.interval),
        "LogRateLimitBurst" => set!(bus_set_transient_unsigned, log_ratelimit.burst),
        "LogFilterPatterns" => set_transient_log_filter_patterns(m, u, name, message, flags),
        "Personality" => bus_set_transient_parse(
            m,
            u,
            name,
            message,
            flags,
            personality_from_string,
            |u, v| u.exec_mut().personality = v,
        ),
        "StandardInput" => set_enum!(ExecInput, std_input),
        "StandardOutput" => set_enum!(ExecOutput, std_output),
        "StandardError" => set_enum!(ExecOutput, std_error),
        "IgnoreSIGPIPE" => set!(bus_set_transient_bool, ignore_sigpipe),
        "TTYVHangup" => set!(bus_set_transient_bool, tty_vhangup),
        "TTYReset" => set!(bus_set_transient_bool, tty_reset),
        "TTYVTDisallocate" => set!(bus_set_transient_bool, tty_vt_disallocate),
        "TTYRows" => set!(bus_set_transient_unsigned, tty_rows),
        "TTYColumns" => set!(bus_set_transient_unsigned, tty_cols),
        "PrivateTmp" => set_bool_as_enum!(PrivateTmp, private_tmp, Connected),
        "PrivateTmpEx" => set_enum_ex!(PrivateTmp, private_tmp, Connected, "PrivateTmp"),
        "PrivateUsers" => set_bool_as_enum!(PrivateUsers, private_users, OnlySelf),
        "PrivateUsersEx" => set_enum_ex!(PrivateUsers, private_users, OnlySelf, "PrivateUsers"),
        "ProtectControlGroups" => {
            set_bool_as_enum!(ProtectControlGroups, protect_control_groups, Yes)
        }
        "ProtectControlGroupsEx" => {
            set_enum_ex!(
                ProtectControlGroups,
                protect_control_groups,
                Yes,
                "ProtectControlGroups"
            )
        }
        "PrivatePIDs" => set_enum_ex!(PrivatePIDs, private_pids, Yes, "PrivatePIDs"),
        "ProtectHostname" => set_bool_as_enum!(ProtectHostname, protect_hostname, Yes),
        "ProtectHostnameEx" => set_transient_protect_hostname_ex(m, u, name, message, flags),
        "PrivateDevices" => set!(bus_set_transient_bool, private_devices),
        "PrivateMounts" => set!(bus_set_transient_tristate, private_mounts),
        "MountAPIVFS" => set!(bus_set_transient_tristate, mount_apivfs),
        "BindLogSockets" => set!(bus_set_transient_tristate, bind_log_sockets),
        "PrivateNetwork" => set!(bus_set_transient_bool, private_network),
        "PrivateIPC" => set!(bus_set_transient_bool, private_ipc),
        "NoNewPrivileges" => set!(bus_set_transient_bool, no_new_privileges),
        "SyslogLevelPrefix" => set!(bus_set_transient_bool, syslog_level_prefix),
        "MemoryDenyWriteExecute" => set!(bus_set_transient_bool, memory_deny_write_execute),
        "RestrictRealtime" => set!(bus_set_transient_bool, restrict_realtime),
        "RestrictSUIDSGID" => set!(bus_set_transient_bool, restrict_suid_sgid),
        "DynamicUser" => set!(bus_set_transient_bool, dynamic_user),
        "RemoveIPC" => set!(bus_set_transient_bool, remove_ipc),
        "ProtectKernelTunables" => set!(bus_set_transient_bool, protect_kernel_tunables),
        "ProtectKernelModules" => set!(bus_set_transient_bool, protect_kernel_modules),
        "ProtectKernelLogs" => set!(bus_set_transient_bool, protect_kernel_logs),
        "ProtectClock" => set!(bus_set_transient_bool, protect_clock),
        "CPUSchedulingResetOnFork" => set!(bus_set_transient_bool, cpu_sched_reset_on_fork),
        "NonBlocking" => set!(bus_set_transient_bool, non_blocking),
        "LockPersonality" => set!(bus_set_transient_bool, lock_personality),
        "MemoryKSM" => set!(bus_set_transient_tristate, memory_ksm),
        "MemoryTHP" => set_enum!(ExecMemoryThp, memory_thp),
        "UtmpIdentifier" => set!(bus_set_transient_string, utmp_id),
        "UtmpMode" => set_enum!(ExecUtmpMode, utmp_mode),
        "PAMName" => set!(bus_set_transient_string, pam_name),
        "TimerSlackNSec" => {
            bus_set_transient(m, u, name, message, flags, u64::to_string, |u, v| {
                u.exec_mut().timer_slack_nsec = v
            })
        }
        "ProtectSystem" => set_enum!(ProtectSystem, protect_system, Yes),
        "ProtectHome" => set_enum!(ProtectHome, protect_home, Yes),
        "KeyringMode" => set_enum!(ExecKeyringMode, keyring_mode),
        "ProtectProc" => set_enum!(ProtectProc, protect_proc),
        "ProcSubset" => set_enum!(ProcSubset, proc_subset),
        "PrivateBPF" => set_enum!(PrivateBPF, private_bpf, Yes),
        "BPFDelegateCommands" => {
            set_bpf_delegate!(bpf_delegate_commands_from_string, bpf_delegate_commands)
        }
        "BPFDelegateMaps" => set_bpf_delegate!(bpf_delegate_maps_from_string, bpf_delegate_maps),
        "BPFDelegatePrograms" => {
            set_bpf_delegate!(bpf_delegate_programs_from_string, bpf_delegate_programs)
        }
        "BPFDelegateAttachments" => {
            set_bpf_delegate!(
                bpf_delegate_attachments_from_string,
                bpf_delegate_attachments
            )
        }
        "RuntimeDirectoryPreserve" => set!(
            bus_set_transient_exec_preserve_mode,
            runtime_directory_preserve_mode
        ),
        "UMask" => set!(bus_set_transient_mode_t, umask),
        "RuntimeDirectoryMode" => set!(bus_set_transient_mode_t, directories[RUNTIME].mode),
        "StateDirectoryAccounting" => {
            set!(
                bus_set_transient_bool,
                directories[STATE].exec_quota.quota_accounting
            )
        }
        "CacheDirectoryAccounting" => {
            set!(
                bus_set_transient_bool,
                directories[CACHE].exec_quota.quota_accounting
            )
        }
        "LogsDirectoryAccounting" => {
            set!(
                bus_set_transient_bool,
                directories[LOGS].exec_quota.quota_accounting
            )
        }
        "StateDirectoryMode" => set!(bus_set_transient_mode_t, directories[STATE].mode),
        "CacheDirectoryMode" => set!(bus_set_transient_mode_t, directories[CACHE].mode),
        "LogsDirectoryMode" => set!(bus_set_transient_mode_t, directories[LOGS].mode),
        "ConfigurationDirectoryMode" => {
            set!(bus_set_transient_mode_t, directories[CONFIGURATION].mode)
        }
        "SELinuxContext" => set!(bus_set_transient_string, selinux_context),
        "SecureBits" => set_number_to_string!(
            |v| if secure_bits_is_valid(v) {
                Ok(secure_bits_to_string(v))
            } else {
                Err(Errno::EINVAL)
            },
            secure_bits
        ),
        "CapabilityBoundingSet" => {
            set_number_to_string!(|v| Ok(capability_set_to_string(v)), capability_bounding_set)
        }
        "AmbientCapabilities" => {
            set_number_to_string!(|v| Ok(capability_set_to_string(v)), capability_ambient_set)
        }
        "RestrictNamespaces" => {
            set_number_to_string!(|v| Ok(namespace_flags_to_string(v)), restrict_namespaces)
        }
        "DelegateNamespaces" => {
            set_number_to_string!(|v| Ok(namespace_flags_to_string(v)), delegate_namespaces)
        }
        "RestrictFileSystems" => set_transient_restrict_file_systems(m, u, name, message, flags),
        "MountFlags" => bus_set_transient_to_string(
            m,
            u,
            name,
            message,
            flags,
            |v: &u64| {
                let flags = MsFlags::from_bits_retain(*v);
                mount_propagation_flag_is_valid(flags)
                    .then(|| mount_propagation_flag_to_string(flags))
                    .flatten()
            },
            |u, v| u.exec_mut().mount_propagation_flag = v,
        ),
        "NetworkNamespacePath" => set!(bus_set_transient_path, network_namespace_path),
        "UserNamespacePath" => set!(bus_set_transient_path, user_namespace_path),
        "IPCNamespacePath" => set!(bus_set_transient_path, ipc_namespace_path),
        "SupplementaryGroups" => set_transient_supplementary_groups(m, u, name, message, flags),
        "SetCredential" | "SetCredentialEncrypted" => {
            set_transient_set_credential(m, u, name, message, flags)
        }
        "LoadCredential" | "LoadCredentialEncrypted" => {
            set_transient_load_credential(m, u, name, message, flags)
        }
        "ImportCredential" | "ImportCredentialEx" => {
            set_transient_import_credential(m, u, name, message, flags)
        }

        "SyslogLevel"
        | "SyslogFacility"
        | "NUMAPolicy"
        | "Nice"
        | "CPUSchedulingPolicy"
        | "CPUSchedulingPriority"
        | "IOSchedulingClass"
        | "IOSchedulingPriority"
        | "OOMScoreAdjust" => set_transient_scheduling(m, u, name, message, flags),

        "LogNamespace" => {
            let n: &str = message.read()?;
            if !n.is_empty() && !log_namespace_name_valid(n) {
                return Err(invalid_args("Log namespace name not valid"));
            }
            if !flags.is_noop() {
                m[u].exec_mut().log_namespace = empty_to_null(Some(n)).map(Into::into);
                write_setting(m, u, flags, name, &format!("{name}={n}"));
            }
            Ok(true)
        }
        "LogExtraFields" => set_transient_log_extra_fields(m, u, name, message, flags),

        "SystemCallErrorNumber" => bus_set_transient_is_valid(
            m,
            u,
            name,
            message,
            flags,
            |v| seccomp_errno_or_action_is_valid(*v),
            |u, v| u.exec_mut().syscall_errno = v,
        ),
        "SystemCallFilter" => set_transient_syscall_filter(m, u, name, message, flags),
        "SystemCallLog" => set_transient_syscall_log(m, u, name, message, flags),
        "SystemCallArchitectures" => set_transient_syscall_archs(m, u, name, message, flags),
        "RestrictAddressFamilies" => set_transient_address_families(m, u, name, message, flags),

        "CPUAffinity" => set_transient_cpu_set(m, u, name, message, flags, |c| &mut c.cpu_set),
        "NUMAMask" => {
            set_transient_cpu_set(m, u, name, message, flags, |c| &mut c.numa_policy.nodes)
        }
        "CPUAffinityFromNUMA" => {
            let q: bool = message.read()?;
            if !flags.is_noop() {
                m[u].exec_mut().cpu_affinity_from_numa = q;
                write_setting(m, u, flags, name, "CPUAffinity=numa");
            }
            Ok(true)
        }

        "WorkingDirectory" => set_transient_working_directory(m, u, name, message, flags),
        "StandardInputFileDescriptorName" => {
            set_transient_stdio_fdname(m, u, name, message, flags, STDIN)
        }
        "StandardOutputFileDescriptorName" => {
            set_transient_stdio_fdname(m, u, name, message, flags, STDOUT)
        }
        "StandardErrorFileDescriptorName" => {
            set_transient_stdio_fdname(m, u, name, message, flags, STDERR)
        }
        "StandardInputFile" => set_transient_stdio_file(m, u, name, message, flags, STDIN, |c| {
            c.std_input = ExecInput::File;
            "StandardInput=file"
        }),
        "StandardOutputFile" => set_transient_stdio_file(m, u, name, message, flags, STDOUT, |c| {
            c.std_output = ExecOutput::File;
            "StandardOutput=file"
        }),
        "StandardOutputFileToAppend" => {
            set_transient_stdio_file(m, u, name, message, flags, STDOUT, |c| {
                c.std_output = ExecOutput::FileAppend;
                "StandardOutput=append"
            })
        }
        "StandardOutputFileToTruncate" => {
            set_transient_stdio_file(m, u, name, message, flags, STDOUT, |c| {
                c.std_output = ExecOutput::FileTruncate;
                "StandardOutput=truncate"
            })
        }
        "StandardErrorFile" => set_transient_stdio_file(m, u, name, message, flags, STDERR, |c| {
            c.std_error = ExecOutput::File;
            "StandardError=file"
        }),
        "StandardErrorFileToAppend" => {
            set_transient_stdio_file(m, u, name, message, flags, STDERR, |c| {
                c.std_error = ExecOutput::FileAppend;
                "StandardError=append"
            })
        }
        "StandardErrorFileToTruncate" => {
            set_transient_stdio_file(m, u, name, message, flags, STDERR, |c| {
                c.std_error = ExecOutput::FileTruncate;
                "StandardError=truncate"
            })
        }
        "StandardInputData" => set_transient_stdin_data(m, u, name, message, flags),

        "Environment" => {
            let l: Vec<String> = message.read()?;
            exec_context_apply_environment(m, u, &l, flags).map_err(|e| match e {
                Errno::E2BIG => Error::new(
                    SD_BUS_ERROR_LIMITS_EXCEEDED,
                    "Too many environment assignments.",
                ),
                Errno::EINVAL => invalid_args("Invalid environment block."),
                e => e.into(),
            })?;
            Ok(true)
        }
        "UnsetEnvironment" => set_transient_unset_environment(m, u, name, message, flags),
        "CoredumpFilter" => {
            let f: u64 = message.read()?;
            if !flags.is_noop() {
                let c = m[u].exec_mut();
                c.coredump_filter = f;
                c.coredump_filter_set = true;
                write_setting(m, u, flags, name, &format!("CoredumpFilter=0x{f:x}"));
            }
            Ok(true)
        }
        "EnvironmentFiles" => set_transient_environment_files(m, u, name, message, flags),
        "PassEnvironment" => set_transient_pass_environment(m, u, name, message, flags),
        "ExecSearchPath" => set_transient_exec_search_path(m, u, name, message, flags),

        "StateDirectoryQuota" => {
            set_transient_exec_quota(m, u, name, message, flags, ExecDirectoryType::State)
        }
        "CacheDirectoryQuota" => {
            set_transient_exec_quota(m, u, name, message, flags, ExecDirectoryType::Cache)
        }
        "LogsDirectoryQuota" => {
            set_transient_exec_quota(m, u, name, message, flags, ExecDirectoryType::Logs)
        }

        "AppArmorProfile" => set_transient_label(m, u, name, message, flags, |c| {
            (&mut c.apparmor_profile, &mut c.apparmor_profile_ignore)
        }),
        "SmackProcessLabel" => set_transient_label(m, u, name, message, flags, |c| {
            (
                &mut c.smack_process_label,
                &mut c.smack_process_label_ignore,
            )
        }),
        "BindPaths" | "BindReadOnlyPaths" => set_transient_bind_paths(m, u, name, message, flags),
        "TemporaryFileSystem" => set_transient_temporary_file_system(m, u, name, message, flags),
        "MountImages" => set_transient_mount_images(m, u, name, message, flags),
        "ExtensionImages" => set_transient_extension_images(m, u, name, message, flags),
        "RootImagePolicy" => {
            set_transient_image_policy(m, u, name, message, flags, |c| &mut c.root_image_policy)
        }
        "MountImagePolicy" => {
            set_transient_image_policy(m, u, name, message, flags, |c| &mut c.mount_image_policy)
        }
        "ExtensionImagePolicy" => set_transient_image_policy(m, u, name, message, flags, |c| {
            &mut c.extension_image_policy
        }),

        _ => {
            if let Some(list) = PathList::from_string(name) {
                return set_transient_path_list(m, u, name, message, flags, list);
            }
            if let Some(dt) = ExecDirectoryType::from_string(name) {
                return set_transient_exec_dir(m, u, name, message, flags, dt);
            }
            let symlink = ExecDirectoryType::ALL
                .iter()
                .find(|dt| dt.symlink_property() == name);
            if let Some(dt) = symlink.filter(|dt| **dt != ExecDirectoryType::Configuration) {
                return set_transient_exec_dir_symlink(m, u, message, flags, *dt);
            }
            if let Some(suffix) = name.strip_prefix("Limit") {
                return set_transient_rlimit(m, u, suffix, message, flags);
            }
            Ok(false)
        }
    }
}

#[cfg(test)]
#[path = "tests/dbus_props.rs"]
mod tests;
