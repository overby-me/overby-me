//! `src/core/varlink-execute.c`

use nix::mount::MsFlags;
use sd_basic::capability_util::capability_set_to_strv;
use sd_basic::errno::errno_to_name;
use sd_basic::gpt::PartitionDesignator;
use sd_basic::image_policy::{IMAGE_POLICY_SERVICE, ImagePolicy, image_policy_to_string};
use sd_basic::ioprio_util::{ioprio_class_to_string_alloc, ioprio_prio_class, ioprio_prio_data};
use sd_basic::mount_options::MountOptions;
use sd_basic::mountpoint_util::mount_propagation_flag_to_string;
use sd_basic::nsflags::namespace_flags_to_strv;
use sd_basic::numa_util::{Mpol, numa_policy_get_type, numa_to_cpu_set};
use sd_basic::process_util::{personality_to_string, sched_policy_to_string_alloc};
use sd_basic::securebits_util::secure_bits_to_strv;
use sd_basic::string_util::yes_no;
use sd_basic::syslog_util::{log_facility_unshifted_to_string_alloc, log_level_to_string_alloc};
use sd_basic::unit_def::ExecDirectoryType;
use sd_basic::{Errno, Result, log_debug_errno};
use sd_varlink::json::{Builder, Value};

use crate::execute::{
    ExecContext, ExecDirectory, exec_context_fdname, exec_context_get_address_families,
    exec_context_get_coredump_filter, exec_context_get_cpu_affinity_from_numa,
    exec_context_get_cpu_sched_policy, exec_context_get_cpu_sched_priority,
    exec_context_get_effective_bind_log_sockets, exec_context_get_effective_ioprio,
    exec_context_get_effective_mount_apivfs, exec_context_get_nice,
    exec_context_get_oom_score_adjust, exec_context_get_restrict_filesystems,
    exec_context_get_syscall_archs, exec_context_get_syscall_filter, exec_context_get_syscall_log,
    exec_context_get_timer_slack_nsec, exec_log_level_max,
};
use crate::manager::Manager;
use crate::namespace::{
    bpf_delegate_attachments_to_string, bpf_delegate_commands_to_string,
    bpf_delegate_maps_to_string, bpf_delegate_programs_to_string,
};
use crate::unit::UnitIdx;
use crate::varlink_common::{cpuset_build_json, list_build_json, rlimit_table_build_json};

fn working_directory_build_json(c: &ExecContext) -> Value {
    let wd = if c.working_directory_home {
        Some("~")
    } else {
        c.working_directory.as_deref()
    };
    if wd.is_none() {
        return Value::NULL;
    }
    Builder::new()
        .string("path", wd)
        .boolean("missingOK", c.working_directory_missing_ok)
        .build()
}

fn mount_options_build_json(options: Option<&MountOptions>) -> Value {
    let Some(options) = options else {
        return Value::NULL;
    };
    let set = PartitionDesignator::ALL
        .iter()
        .filter_map(|d| Some((d, options.get(*d).filter(|o| !o.is_empty())?)));
    list_build_json(set, |(d, o)| {
        Builder::new()
            .string("partitionDesignator", d.as_str())
            .string("options", o)
            .build()
    })
}

fn image_policy_build_json(policy: Option<&ImagePolicy>) -> String {
    image_policy_to_string(Some(policy.unwrap_or(&IMAGE_POLICY_SERVICE)), true)
}

fn bind_paths_build_json(c: &ExecContext, ro: bool) -> Value {
    list_build_json(c.bind_mounts.iter().filter(|i| i.read_only == ro), |i| {
        Builder::new()
            .string("source", i.source.as_str())
            .string("destination", i.destination.as_str())
            .boolean("ignoreEnoent", i.ignore_enoent)
            .strv("options", [if i.recursive { "rbind" } else { "norbind" }])
            .build()
    })
}

fn mount_images_build_json(c: &ExecContext) -> Value {
    list_build_json(&c.mount_images, |i| {
        Builder::new()
            .string("source", i.source.as_str())
            .string("destination", i.destination.as_deref())
            .boolean("ignoreEnoent", i.ignore_enoent)
            .pair(
                "mountOptions",
                mount_options_build_json(i.mount_options.as_ref()),
            )
            .build()
    })
}

fn extension_images_build_json(c: &ExecContext) -> Value {
    list_build_json(&c.extension_images, |i| {
        Builder::new()
            .string("source", i.source.as_str())
            .boolean("ignoreEnoent", i.ignore_enoent)
            .pair(
                "mountOptions",
                mount_options_build_json(i.mount_options.as_ref()),
            )
            .build()
    })
}

/// A label for a security module, with what to do if that is not available.
fn label_build_json(name: &str, label: Option<&str>, ignore: bool) -> Value {
    match label {
        Some(label) => Builder::new()
            .boolean("ignore", ignore)
            .string(name, label)
            .build(),
        None => Value::NULL,
    }
}

fn cpu_affinity_build_json(c: &ExecContext) -> Result<Value> {
    let from_numa = exec_context_get_cpu_affinity_from_numa(c);
    let v = if from_numa {
        let s = numa_to_cpu_set(&c.numa_policy)
            .map_err(|e| log_debug_errno!(e, "Failed to convert numa policy to cpu set"))?;
        cpuset_build_json(&s)
    } else {
        cpuset_build_json(&c.cpu_set)
    };
    if v.is_null() {
        return Ok(v);
    }
    Ok(Builder::new()
        .pair("affinity", v)
        .boolean("fromNUMA", from_numa)
        .build())
}

fn exec_dir_build_json(exec_dir: &ExecDirectory) -> Value {
    if exec_dir.items.is_empty() {
        return Value::NULL;
    }
    let paths = list_build_json(&exec_dir.items, |dir| {
        Builder::new()
            .string("path", dir.path.as_str())
            .strv_non_empty("symlinks", &dir.symlinks)
            .build()
    });
    let quota = &exec_dir.exec_quota;
    Builder::new()
        .pair("paths", paths)
        .unsigned("mode", exec_dir.mode)
        .pair(
            "quota",
            Builder::new()
                .boolean("accounting", quota.quota_accounting)
                .boolean("enforce", quota.quota_enforce)
                .unsigned("quotaAbsolute", quota.quota_absolute)
                .unsigned("quotaScale", quota.quota_scale),
        )
        .build()
}

/// A list of things that are allowed, or of those that are not.
fn filter_build_json(is_allow_list: bool, name: &str, l: &[String]) -> Value {
    if l.is_empty() {
        return Value::NULL;
    }
    Builder::new()
        .boolean("isAllowList", is_allow_list)
        .strv(name, l)
        .build()
}

/// The number for what is no errno, such as the default, which is to kill the process.
fn syscall_error_number_build_json(c: &ExecContext) -> Value {
    match (c.syscall_errno, errno_to_name(c.syscall_errno)) {
        (0, _) => Value::NULL,
        (_, Some(name)) => Value::from(name),
        (errno, None) => Value::from(errno.to_string()),
    }
}

fn environment_files_build_json(files: &[String]) -> Value {
    list_build_json(files.iter().filter(|f| !f.is_empty()), |f| {
        let path = f.strip_prefix('-');
        Builder::new()
            .string("path", path.unwrap_or(f))
            .boolean("graceful", path.is_some())
            .build()
    })
}

fn log_level_build_json(log_level: i32) -> Result<Value> {
    if log_level < 0 {
        return Ok(Value::NULL);
    }
    log_level_to_string_alloc(log_level)
        .map(Value::from)
        .map_err(|e| log_debug_errno!(e, "Failed to convert log level to string"))
}

/// Fails for what JSON has no strings for, with the errno of `sd_json_variant_new_stringn()`.
fn log_extra_fields_build_json(c: &ExecContext) -> Result<Value> {
    let mut fields = Vec::new();
    for f in &c.log_extra_fields {
        if f.contains(&0) {
            return Err(Errno::EINVAL);
        }
        let Ok(f) = std::str::from_utf8(f) else {
            return Err(Errno::EUCLEAN);
        };
        fields.push(f);
    }
    Ok(list_build_json(fields, Value::from))
}

fn log_filter_patterns_build_json(c: &ExecContext) -> Value {
    let allowed = c.log_filter_allowed_patterns.iter().map(|p| (true, p));
    let denied = c.log_filter_denied_patterns.iter().map(|p| (false, p));
    list_build_json(allowed.chain(denied), |(is_allow_list, pattern)| {
        Builder::new()
            .boolean("isAllowList", is_allow_list)
            .string("pattern", pattern.as_str())
            .build()
    })
}

fn load_credential_build_json(c: &ExecContext, encrypted: bool) -> Value {
    list_build_json(
        c.load_credentials
            .values()
            .filter(|lc| lc.encrypted == encrypted),
        |lc| {
            Builder::new()
                .string("id", lc.id.as_str())
                .string("path", lc.path.as_str())
                .build()
        },
    )
}

fn set_credential_build_json(c: &ExecContext, encrypted: bool) -> Value {
    list_build_json(
        c.set_credentials
            .values()
            .filter(|sc| sc.encrypted == encrypted),
        |sc| {
            Builder::new()
                .string("id", sc.id.as_str())
                .base64("value", &sc.data)
                .build()
        },
    )
}

/// Null for units that do not run programs.
#[expect(
    clippy::too_many_lines,
    reason = "mirrors unit_exec_context_build_json(), an entry per setting"
)]
pub fn unit_exec_context_build_json(m: &Manager, u: UnitIdx) -> Result<Value> {
    let Some(c) = m[u].exec_context.as_deref() else {
        return Ok(Value::NULL);
    };

    // Unlike on D-Bus the defaults of the manager count, before those of its process.
    let rlimit = std::array::from_fn(|i| c.rlimit[i].or(m.defaults.rlimit[i]));
    let cpu_sched_class = sched_policy_to_string_alloc(exec_context_get_cpu_sched_policy(c))
        .map_err(|e| log_debug_errno!(e, "Failed to convert sched policy to string"))?;
    let ioprio = exec_context_get_effective_ioprio(c);
    let ioprio_class = ioprio_class_to_string_alloc(ioprio_prio_class(ioprio))
        .map_err(|e| log_debug_errno!(e, "Failed to convert IO priority class to string"))?;
    let syslog_facility =
        log_facility_unshifted_to_string_alloc((c.syslog_priority & libc::LOG_FACMASK) >> 3)
            .map_err(|e| log_debug_errno!(e, "Failed to convert log facility to string"))?;
    let numa_policy = numa_policy_get_type(&c.numa_policy);
    let mount_flags =
        mount_propagation_flag_to_string(MsFlags::from_bits_retain(c.mount_propagation_flag));
    let directory = |t: ExecDirectoryType| exec_dir_build_json(&c.directories[t as usize]);
    let has_tty = c.tty_path.is_some();

    let mut b = Builder::new()
        // Paths
        .strv_non_empty("ExecSearchPath", &c.exec_search_path)
        .non_null("WorkingDirectory", working_directory_build_json(c))
        .string_non_empty("RootDirectory", c.root_directory.as_deref())
        .string_non_empty("RootImage", c.root_image.as_deref())
        .string_non_empty("RootMStack", c.root_mstack.as_deref())
        .non_null(
            "RootImageOptions",
            mount_options_build_json(c.root_image_options.as_deref()),
        )
        .boolean("RootEphemeral", c.root_ephemeral)
        .base64_non_empty("RootHash", &c.root_hash)
        .string_non_empty("RootHashPath", c.root_hash_path.as_deref())
        .base64_non_empty("RootHashSignature", &c.root_hash_sig)
        .string_non_empty("RootHashSignaturePath", c.root_hash_sig_path.as_deref())
        .string_non_empty("RootVerity", c.root_verity.as_deref())
        .pair(
            "RootImagePolicy",
            image_policy_build_json(c.root_image_policy.as_ref()),
        )
        .pair(
            "MountImagePolicy",
            image_policy_build_json(c.mount_image_policy.as_ref()),
        )
        .pair(
            "ExtensionImagePolicy",
            image_policy_build_json(c.extension_image_policy.as_ref()),
        )
        .string(
            "MountAPIVFS",
            yes_no(exec_context_get_effective_mount_apivfs(c)),
        )
        .boolean(
            "BindLogSockets",
            exec_context_get_effective_bind_log_sockets(c),
        )
        .enumeration("ProtectProc", c.protect_proc.as_str())
        .enumeration("ProcSubset", c.proc_subset.as_str())
        .non_null("BindPaths", bind_paths_build_json(c, false))
        .non_null("BindReadOnlyPaths", bind_paths_build_json(c, true))
        .non_null("MountImages", mount_images_build_json(c))
        .non_null("ExtensionImages", extension_images_build_json(c))
        .strv_non_empty("ExtensionDirectories", &c.extension_directories)
        // User and group
        .string_non_empty("User", c.user.as_deref())
        .string_non_empty("Group", c.group.as_deref())
        .boolean("DynamicUser", c.dynamic_user)
        .strv_non_empty("SupplementaryGroups", &c.supplementary_groups)
        .tristate_non_null("SetLoginEnvironment", c.set_login_environment)
        .string_non_empty("PAMName", c.pam_name.as_deref())
        // Capabilities
        .strv_non_empty(
            "CapabilityBoundingSet",
            capability_set_to_strv(c.capability_bounding_set),
        )
        .strv_non_empty(
            "AmbientCapabilities",
            capability_set_to_strv(c.capability_ambient_set),
        )
        // Security
        .boolean("NoNewPrivileges", c.no_new_privileges)
        .strv_non_empty("SecureBits", secure_bits_to_strv(c.secure_bits))
        .non_null(
            "SELinuxContext",
            label_build_json(
                "context",
                c.selinux_context.as_deref(),
                c.selinux_context_ignore,
            ),
        )
        .non_null(
            "AppArmorProfile",
            label_build_json(
                "profile",
                c.apparmor_profile.as_deref(),
                c.apparmor_profile_ignore,
            ),
        )
        .non_null(
            "SmackProcessLabel",
            label_build_json(
                "label",
                c.smack_process_label.as_deref(),
                c.smack_process_label_ignore,
            ),
        )
        // Process properties
        .pair("Limits", rlimit_table_build_json(&rlimit))
        .unsigned_non_zero("UMask", c.umask)
        .unsigned_non_zero("CoredumpFilter", exec_context_get_coredump_filter(c))
        .enumeration("KeyringMode", c.keyring_mode.as_str())
        .integer_non_zero("OOMScoreAdjust", exec_context_get_oom_score_adjust(c))
        .unsigned_not_equal(
            "TimerSlackNSec",
            exec_context_get_timer_slack_nsec(c),
            u64::MAX,
        )
        .string_non_empty("Personality", personality_to_string(c.personality))
        .boolean("IgnoreSIGPIPE", c.ignore_sigpipe)
        // Scheduling
        .integer("Nice", exec_context_get_nice(c))
        .enumeration("CPUSchedulingPolicy", cpu_sched_class.as_str())
        .integer(
            "CPUSchedulingPriority",
            exec_context_get_cpu_sched_priority(c),
        )
        .boolean("CPUSchedulingResetOnFork", c.cpu_sched_reset_on_fork)
        .non_null("CPUAffinity", cpu_affinity_build_json(c)?)
        .enumeration_non_empty("NUMAPolicy", numa_policy.map(Mpol::as_str))
        .non_null(
            "NUMAMask",
            numa_policy.map_or(Value::NULL, |_| cpuset_build_json(&c.numa_policy.nodes)),
        )
        .enumeration("IOSchedulingClass", ioprio_class.as_str())
        .integer("IOSchedulingPriority", ioprio_prio_data(ioprio))
        .tristate_non_null("MemoryKSM", c.memory_ksm)
        .enumeration("MemoryTHP", c.memory_thp.as_str())
        // Sandboxing
        .enumeration("ProtectSystem", c.protect_system.as_str())
        .enumeration("ProtectHome", c.protect_home.as_str());
    for t in ExecDirectoryType::ALL {
        b = b.non_null(t.as_str(), directory(*t));
    }
    b = b
        .enumeration(
            "RuntimeDirectoryPreserve",
            c.runtime_directory_preserve_mode.as_str(),
        )
        .finite_usec("TimeoutCleanUSec", c.timeout_clean_usec)
        .strv_non_empty("ReadWritePaths", &c.read_write_paths)
        .strv_non_empty("ReadOnlyPaths", &c.read_only_paths)
        .strv_non_empty("InaccessiblePaths", &c.inaccessible_paths)
        .strv_non_empty("ExecPaths", &c.exec_paths)
        .strv_non_empty("NoExecPaths", &c.no_exec_paths)
        .non_null(
            "TemporaryFileSystem",
            list_build_json(&c.temporary_filesystems, |t| {
                Builder::new()
                    .string("path", t.path.as_str())
                    .string_non_empty("options", t.options.as_deref())
                    .build()
            }),
        )
        .enumeration("PrivateTmp", c.private_tmp.as_str())
        .string("PrivateDevices", yes_no(c.private_devices))
        .string("PrivateNetwork", yes_no(c.private_network))
        .string_non_empty("NetworkNamespacePath", c.network_namespace_path.as_deref())
        .string("PrivateIPC", yes_no(c.private_ipc))
        .string_non_empty("IPCNamespacePath", c.ipc_namespace_path.as_deref())
        .enumeration("PrivatePIDs", c.private_pids.as_str())
        .enumeration("PrivateUsers", c.private_users.as_str())
        .string_non_empty("UserNamespacePath", c.user_namespace_path.as_deref())
        .enumeration("ProtectHostname", c.protect_hostname.as_str())
        .string("ProtectClock", yes_no(c.protect_clock))
        .string("ProtectKernelTunables", yes_no(c.protect_kernel_tunables))
        .string("ProtectKernelModules", yes_no(c.protect_kernel_modules))
        .string("ProtectKernelLogs", yes_no(c.protect_kernel_logs))
        .enumeration("ProtectControlGroups", c.protect_control_groups.as_str())
        .non_null(
            "RestrictAddressFamilies",
            filter_build_json(
                c.address_families_allow_list,
                "addressFamilies",
                &exec_context_get_address_families(c),
            ),
        )
        .non_null(
            "RestrictFileSystems",
            filter_build_json(
                c.restrict_filesystems_allow_list,
                "filesystems",
                &exec_context_get_restrict_filesystems(c),
            ),
        )
        .strv_non_empty(
            "RestrictNamespaces",
            namespace_flags_to_strv(c.restrict_namespaces),
        )
        .strv_non_empty(
            "DelegateNamespaces",
            namespace_flags_to_strv(c.delegate_namespaces),
        )
        // Upstream's spelling, which clients have to use.
        .enumeration("PrivatePBF", c.private_bpf.as_str())
        .pair(
            "BPFDelegateCommands",
            bpf_delegate_commands_to_string(c.bpf_delegate_commands),
        )
        .pair(
            "BPFDelegateMaps",
            bpf_delegate_maps_to_string(c.bpf_delegate_maps),
        )
        .pair(
            "BPFDelegatePrograms",
            bpf_delegate_programs_to_string(c.bpf_delegate_programs),
        )
        .pair(
            "BPFDelegateAttachments",
            bpf_delegate_attachments_to_string(c.bpf_delegate_attachments),
        )
        .boolean("LockPersonality", c.lock_personality)
        .boolean("MemoryDenyWriteExecute", c.memory_deny_write_execute)
        .boolean("RestrictRealtime", c.restrict_realtime)
        .boolean("RestrictSUIDSGID", c.restrict_suid_sgid)
        .boolean("RemoveIPC", c.remove_ipc)
        .tristate_non_null("PrivateMounts", c.private_mounts)
        .enumeration_non_empty("MountFlags", mount_flags)
        // System calls
        .non_null(
            "SystemCallFilter",
            filter_build_json(
                c.syscall_allow_list,
                "systemCalls",
                &exec_context_get_syscall_filter(c),
            ),
        )
        .non_null("SystemCallErrorNumber", syscall_error_number_build_json(c))
        .strv_non_empty("SystemCallArchitectures", exec_context_get_syscall_archs(c))
        // With the kind of list the filter is, which looks like a mistake of upstream's.
        .non_null(
            "SystemCallLog",
            filter_build_json(
                c.syscall_allow_list,
                "systemCalls",
                &exec_context_get_syscall_log(c),
            ),
        )
        // Environment
        .strv_non_empty("Environment", &c.environment)
        .non_null(
            "EnvironmentFiles",
            environment_files_build_json(&c.environment_files),
        )
        .strv_non_empty("PassEnvironment", &c.pass_environment)
        .strv_non_empty("UnsetEnvironment", &c.unset_environment)
        // Logging, and standard input and output
        .enumeration("StandardInput", c.std_input.as_str())
        .enumeration("StandardOutput", c.std_output.as_str())
        .enumeration("StandardError", c.std_error.as_str())
        .string_non_empty("StandardInputFileDescriptorName", exec_context_fdname(c, 0))
        .string_non_empty(
            "StandardOutputFileDescriptorName",
            exec_context_fdname(c, 1),
        )
        .string_non_empty("StandardErrorFileDescriptorName", exec_context_fdname(c, 2))
        .base64_non_empty("StandardInputData", &c.stdin_data)
        .non_null("LogLevelMax", log_level_build_json(exec_log_level_max(c))?)
        .non_null("LogExtraFields", log_extra_fields_build_json(c)?)
        .ratelimit_enabled("LogRateLimit", &c.log_ratelimit)
        .non_null("LogFilterPatterns", log_filter_patterns_build_json(c))
        .string_non_empty("LogNamespace", c.log_namespace.as_deref())
        .string_non_empty("SyslogIdentifier", c.syslog_identifier.as_deref())
        .pair("SyslogFacility", syslog_facility)
        .non_null(
            "SyslogLevel",
            log_level_build_json(c.syslog_priority & libc::LOG_PRIMASK)?,
        )
        .boolean("SyslogLevelPrefix", c.syslog_level_prefix)
        .string_non_empty("TTYPath", c.tty_path.as_deref())
        .pair_condition(has_tty, "TTYReset", c.tty_reset)
        .pair_condition(has_tty, "TTYVHangup", c.tty_vhangup)
        .pair_condition(has_tty, "TTYRows", c.tty_rows)
        .pair_condition(has_tty, "TTYColumns", c.tty_cols)
        .pair_condition(has_tty, "TTYVTDisallocate", c.tty_vt_disallocate)
        // Credentials
        .non_null("LoadCredential", load_credential_build_json(c, false))
        .non_null(
            "LoadCredentialEncrypted",
            load_credential_build_json(c, true),
        )
        .non_null(
            "ImportCredential",
            list_build_json(&c.import_credentials, |ic| {
                Builder::new()
                    .string("glob", ic.glob.as_str())
                    .string_non_empty("rename", ic.rename.as_deref())
                    .build()
            }),
        )
        .non_null("SetCredential", set_credential_build_json(c, false))
        .non_null("SetCredentialEncrypted", set_credential_build_json(c, true))
        // System V compatibility
        .string_non_empty("UtmpIdentifier", c.utmp_id.as_deref())
        .enumeration("UtmpMode", c.utmp_mode.as_str());
    Ok(b.build())
}
