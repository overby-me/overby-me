//! Upstream's `load-fragment-gperf.gperf.in`: all settings of unit files. The order is that of
//! upstream, `systemd --dump-configuration-items` shows it.

use std::collections::HashMap;
use std::fmt::Write;
use std::sync::LazyLock;

use sd_basic::Result;
use sd_basic::condition::ConditionType;
use sd_basic::conf_parser::{
    ConfigItem, Disabled, ParseContext, config_parse_bool, config_parse_iec_size,
    config_parse_iec_size_long, config_parse_int, config_parse_log_facility,
    config_parse_log_level, config_parse_long, config_parse_mode, config_parse_noop,
    config_parse_nsec, config_parse_personality, config_parse_rlimit, config_parse_sec,
    config_parse_sec_def_infinity, config_parse_sec_fix_0, config_parse_signal,
    config_parse_string, config_parse_tristate, config_parse_unsigned, config_parse_warn_compat,
};
use sd_basic::config::{HAVE_APPARMOR, HAVE_SELINUX};
use sd_basic::unit_def::{ExecDirectoryType, UnitDependency};

use super::cgroup::*;
use super::exec::*;
use super::generic::*;
use super::sandbox::*;
use super::service::*;
use super::socket::*;
use crate::cgroup::PressureResource;
use crate::manager::Manager;
use crate::service::ServiceExecCommand;
use crate::socket::{SocketExecCommand, SocketType};
use crate::unit::{Unit, UnitIdx};

/// What the parsers get to work with.
pub(super) struct UnitFile<'a> {
    pub m: &'a mut Manager,
    pub u: UnitIdx,
}

struct Setting {
    name: &'static str,
    parse: fn(&ParseContext<'_>, &mut UnitFile<'_>) -> Result<bool>,
    ltype: i32,
    /// The name of the function, which tells the kind of value.
    parser: &'static str,
}

/// The rows are `"Name": parser[ltype]`, followed by what the parser gets in addition to that:
/// - `=> place`: a reference to the place, and nothing else,
/// - `-> place`: the manager, the unit, and a function that returns the place, for a parser that
///   needs to look at the unit before it can write,
/// - without either the manager and the unit.
macro_rules! settings {
    ($u:ident: $($name:literal: $parser:ident $([$ltype:expr])? $(-> $field:expr)? $(=> $value:expr)?;)*) => {
        &[$(Setting {
            name: $name,
            parse: settings!(@parse $u $parser $(-> $field)? $(=> $value)?),
            ltype: settings!(@ltype $($ltype)?),
            parser: stringify!($parser),
        }),*]
    };
    (@ltype) => { 0 };
    (@ltype $ltype:expr) => { $ltype as i32 };
    (@parse $u:ident $parser:ident -> $field:expr) => {
        |c, f| $parser(c, f.m, f.u, |$u: &mut Unit| &mut $field)
    };
    (@parse $u:ident $parser:ident => $value:expr) => {
        |c, f| {
            let $u = &mut f.m[f.u];
            $parser(c, &mut $value)
        }
    };
    (@parse $u:ident config_parse_noop) => { |c, f| config_parse_noop(c, f) };
    (@parse $u:ident config_parse_warn_compat) => { |c, f| config_parse_warn_compat(c, f) };
    (@parse $u:ident $parser:ident) => { |c, f| $parser(c, f.m, f.u) };
}

/// All settings, by section. Several blocks can belong to the same section.
const SETTINGS: &[(&str, &[Setting])] = &[
    ("Unit", UNIT),
    ("Service", SERVICE),
    ("Service", EXEC_CONTEXT),
    ("Service", CGROUP_CONTEXT),
    ("Service", KILL_CONTEXT),
    ("Socket", SOCKET),
    ("Socket", EXEC_CONTEXT),
    ("Socket", CGROUP_CONTEXT),
    ("Socket", KILL_CONTEXT),
    ("Mount", MOUNT),
    ("Mount", EXEC_CONTEXT),
    ("Mount", CGROUP_CONTEXT),
    ("Mount", KILL_CONTEXT),
    ("Automount", AUTOMOUNT),
    ("Swap", SWAP),
    ("Swap", EXEC_CONTEXT),
    ("Swap", CGROUP_CONTEXT),
    ("Swap", KILL_CONTEXT),
    ("Timer", TIMER),
    ("Path", PATH),
    ("Slice", SLICE),
    ("Slice", CGROUP_CONTEXT),
    ("Scope", CGROUP_CONTEXT),
    ("Scope", KILL_CONTEXT),
    ("Scope", SCOPE),
    ("Install", INSTALL),
];

/// `load_fragment_gperf_lookup()`
pub(super) fn lookup<'a>(section: Option<&str>, name: &str) -> Option<ConfigItem<UnitFile<'a>>> {
    static BY_NAME: LazyLock<HashMap<(&str, &str), &Setting>> = LazyLock::new(|| {
        SETTINGS
            .iter()
            .flat_map(|(section, l)| l.iter().map(|s| ((*section, s.name), s)))
            .collect()
    });
    let s = BY_NAME.get(&(section?, name))?;
    Some(ConfigItem {
        parse: s.parse,
        ltype: s.ltype,
    })
}

/// What a parser expects, for the user to read.
fn value_of(parser: &str) -> &'static str {
    match parser {
        "config_parse_warn_compat" => "NOTSUPPORTED",
        "config_parse_exec_selinux_context" | "config_parse_socket_selinux_context_from_net"
            if !HAVE_SELINUX =>
        {
            "NOTSUPPORTED"
        }
        "config_parse_exec_apparmor_profile" if !HAVE_APPARMOR => "NOTSUPPORTED",
        "config_parse_exec_selinux_context" => "LABEL",
        "config_parse_socket_selinux_context_from_net" => "BOOLEAN",
        "config_parse_int" => "INTEGER",
        "config_parse_unsigned" => "UNSIGNED",
        "config_parse_iec_size" | "config_parse_iec_uint64" | "config_parse_si_uint64" => "SIZE",
        "config_parse_bool" | "config_parse_job_mode_isolate" => "BOOLEAN",
        "config_parse_string" | "config_parse_unit_string_printf" => "STRING",
        "config_parse_path"
        | "config_parse_unit_path_printf"
        | "config_parse_colon_separated_paths"
        | "config_parse_path_spec" => "PATH",
        "config_parse_strv" => "STRING [...]",
        "config_parse_exec_nice" => "NICE",
        "config_parse_exec_oom_score_adjust" => "OOMSCOREADJUST",
        "config_parse_exec_io_class" => "IOCLASS",
        "config_parse_exec_io_priority" => "IOPRIORITY",
        "config_parse_exec_cpu_sched_policy" => "CPUSCHEDPOLICY",
        "config_parse_exec_cpu_sched_prio" => "CPUSCHEDPRIO",
        "config_parse_exec_cpu_affinity" => "CPUAFFINITY",
        "config_parse_mode" | "config_parse_job_mode" => "MODE",
        "config_parse_unit_env_file" => "FILE",
        "config_parse_exec_output" => "OUTPUT",
        "config_parse_exec_input" => "INPUT",
        "config_parse_log_facility" => "FACILITY",
        "config_parse_log_level" | "config_parse_log_level_max" => "LEVEL",
        "config_parse_exec_secure_bits" => "SECUREBITS",
        "config_parse_capability_set" => "BOUNDINGSET",
        "config_parse_rlimit" | "config_parse_memory_limit" | "config_parse_io_limit" => "LIMIT",
        "config_parse_unit_deps" => "UNIT [...]",
        "config_parse_exec" => "PATH [ARGUMENT [...]]",
        "config_parse_service_type" => "SERVICETYPE",
        "config_parse_service_exit_type" => "SERVICEEXITTYPE",
        "config_parse_service_restart" => "SERVICERESTART",
        "config_parse_service_restart_mode" => "SERVICERESTARTMODE",
        "config_parse_service_timeout_failure_mode" => "TIMEOUTMODE",
        "config_parse_kill_mode" => "KILLMODE",
        "config_parse_signal" => "SIGNAL",
        "config_parse_socket_listen" => "SOCKET [...]",
        "config_parse_socket_bind" => "SOCKETBIND",
        "config_parse_socket_bindtodevice" => "NETWORKINTERFACE",
        "config_parse_sec" | "config_parse_service_timeout" => "SECONDS",
        "config_parse_nsec" => "NANOSECONDS",
        "config_parse_namespace_path_strv" | "config_parse_unit_mounts_for" => "PATH [...]",
        "config_parse_bind_paths" => "PATH[:PATH[:OPTIONS]] [...]",
        "config_parse_exec_mount_propagation_flag" => "MOUNTFLAG",
        "config_parse_trigger_unit" => "UNIT",
        "config_parse_timer" => "TIMER",
        "config_parse_notify_access" => "ACCESS",
        "config_parse_ip_tos" => "TOS",
        "config_parse_unit_condition_path" | "config_parse_unit_condition_string" => "CONDITION",
        "config_parse_unit_slice" => "SLICE",
        "config_parse_documentation" => "URL",
        "config_parse_emergency_action" => "ACTION",
        "config_parse_set_status" => "STATUS",
        "config_parse_service_sockets" => "SOCKETS",
        "config_parse_environ" => "ENVIRON",
        "config_parse_syscall_filter" | "config_parse_syscall_log" => "SYSCALLS",
        "config_parse_syscall_archs" => "ARCHS",
        "config_parse_syscall_errno" => "ERRNO",
        "config_parse_address_families" => "FAMILIES",
        "config_parse_namespace_flags" => "NAMESPACES",
        "config_parse_restrict_filesystems" => "FILESYSTEMS",
        "config_parse_cg_weight" => "WEIGHT",
        "config_parse_cg_cpu_weight" => "CPUWEIGHT",
        "config_parse_device_allow" => "DEVICE",
        "config_parse_device_policy" => "POLICY",
        "config_parse_io_device_weight" => "DEVICEWEIGHT",
        "config_parse_io_device_latency" => "DEVICELATENCY",
        "config_parse_long" => "LONG",
        "config_parse_socket_service" => "SERVICE",
        "config_parse_personality" => "PERSONALITY",
        "config_parse_log_filter_patterns" => "REGEX",
        "config_parse_mount_node" => "NODE",
        "config_parse_bpf_delegate_commands" => "BPF_DELEGATE_COMMANDS",
        "config_parse_bpf_delegate_maps" => "BPF_DELEGATE_MAPS",
        "config_parse_bpf_delegate_programs" => "BPF_DELEGATE_PROGRAMS",
        "config_parse_bpf_delegate_attachments" => "BPF_DELEGATE_ATTACHMENTS",
        _ => "OTHER",
    }
}

/// All settings and sections, for `systemd --dump-configuration-items`. Legacy ones are left out.
pub fn unit_dump_config_items(f: &mut String) {
    let mut previous = None;
    for (section, settings) in SETTINGS {
        let shown = |s: &&Setting| {
            s.parser != "config_parse_warn_compat" || s.ltype != Disabled::Legacy as i32
        };
        for s in settings.iter().filter(shown) {
            if previous != Some(section) {
                let separator = if previous.is_some() { "\n" } else { "" };
                let _ = writeln!(f, "{separator}[{section}]");
                previous = Some(section);
            }
            let _ = writeln!(f, "{}={}", s.name, value_of(s.parser));
        }
    }
}

const UNIT: &[Setting] = settings! { u:
    "Description": config_parse_unit_string_printf -> u.description;
    "Documentation": config_parse_documentation;
    "SourcePath": config_parse_unit_path_printf -> u.source_path;
    "Requires": config_parse_unit_deps[UnitDependency::Requires];
    "Requisite": config_parse_unit_deps[UnitDependency::Requisite];
    "Wants": config_parse_unit_deps[UnitDependency::Wants];
    "BindsTo": config_parse_unit_deps[UnitDependency::BindsTo];
    "BindTo": config_parse_unit_deps[UnitDependency::BindsTo];
    "Upholds": config_parse_unit_deps[UnitDependency::Upholds];
    "Conflicts": config_parse_unit_deps[UnitDependency::Conflicts];
    "Before": config_parse_unit_deps[UnitDependency::Before];
    "After": config_parse_unit_deps[UnitDependency::After];
    "OnSuccess": config_parse_unit_deps[UnitDependency::OnSuccess];
    "OnFailure": config_parse_unit_deps[UnitDependency::OnFailure];
    "PropagatesReloadTo": config_parse_unit_deps[UnitDependency::PropagatesReloadTo];
    "PropagateReloadTo": config_parse_unit_deps[UnitDependency::PropagatesReloadTo];
    "ReloadPropagatedFrom": config_parse_unit_deps[UnitDependency::ReloadPropagatedFrom];
    "PropagateReloadFrom": config_parse_unit_deps[UnitDependency::ReloadPropagatedFrom];
    "PropagatesStopTo": config_parse_unit_deps[UnitDependency::PropagatesStopTo];
    "StopPropagatedFrom": config_parse_unit_deps[UnitDependency::StopPropagatedFrom];
    "PartOf": config_parse_unit_deps[UnitDependency::PartOf];
    "JoinsNamespaceOf": config_parse_unit_deps[UnitDependency::JoinsNamespaceOf];
    "RequiresOverridable": config_parse_obsolete_unit_deps[UnitDependency::Requires];
    "RequisiteOverridable": config_parse_obsolete_unit_deps[UnitDependency::Requisite];
    "RequiresMountsFor": config_parse_unit_mounts_for;
    "WantsMountsFor": config_parse_unit_mounts_for;
    "StopWhenUnneeded": config_parse_bool => u.stop_when_unneeded;
    "RefuseManualStart": config_parse_bool => u.refuse_manual_start;
    "RefuseManualStop": config_parse_bool => u.refuse_manual_stop;
    "AllowIsolate": config_parse_bool => u.allow_isolate;
    "DefaultDependencies": config_parse_bool => u.default_dependencies;
    "SurviveFinalKillSignal": config_parse_bool => u.survive_final_kill_signal;
    "OnSuccessJobMode": config_parse_job_mode => u.on_success_job_mode;
    "OnFailureJobMode": config_parse_job_mode => u.on_failure_job_mode;
    "OnFailureIsolate": config_parse_job_mode_isolate => u.on_failure_job_mode;
    "IgnoreOnIsolate": config_parse_bool => u.ignore_on_isolate;
    "IgnoreOnSnapshot": config_parse_warn_compat[Disabled::Legacy];
    "JobTimeoutSec": config_parse_job_timeout_sec;
    "JobRunningTimeoutSec": config_parse_job_running_timeout_sec;
    "JobTimeoutAction": config_parse_emergency_action -> u.job_timeout_action;
    "JobTimeoutRebootArgument": config_parse_reboot_parameter -> u.job_timeout_reboot_arg;
    "StartLimitIntervalSec": config_parse_sec => u.start_ratelimit.interval;
    "StartLimitInterval": config_parse_sec => u.start_ratelimit.interval;
    "StartLimitBurst": config_parse_unsigned => u.start_ratelimit.burst;
    "StartLimitAction": config_parse_emergency_action -> u.start_limit_action;
    "FailureAction": config_parse_emergency_action -> u.failure_action;
    "SuccessAction": config_parse_emergency_action -> u.success_action;
    "FailureActionExitStatus": config_parse_exit_status => u.failure_action_exit_status;
    "SuccessActionExitStatus": config_parse_exit_status => u.success_action_exit_status;
    "RebootArgument": config_parse_reboot_parameter -> u.reboot_arg;
    "ConditionPathExists": config_parse_unit_condition_path[ConditionType::PathExists] -> u.conditions;
    "ConditionPathExistsGlob": config_parse_unit_condition_path[ConditionType::PathExistsGlob] -> u.conditions;
    "ConditionPathIsDirectory": config_parse_unit_condition_path[ConditionType::PathIsDirectory] -> u.conditions;
    "ConditionPathIsSymbolicLink": config_parse_unit_condition_path[ConditionType::PathIsSymbolicLink] -> u.conditions;
    "ConditionPathIsMountPoint": config_parse_unit_condition_path[ConditionType::PathIsMountPoint] -> u.conditions;
    "ConditionPathIsReadWrite": config_parse_unit_condition_path[ConditionType::PathIsReadWrite] -> u.conditions;
    "ConditionPathIsEncrypted": config_parse_unit_condition_path[ConditionType::PathIsEncrypted] -> u.conditions;
    "ConditionPathIsSocket": config_parse_unit_condition_path[ConditionType::PathIsSocket] -> u.conditions;
    "ConditionDirectoryNotEmpty": config_parse_unit_condition_path[ConditionType::DirectoryNotEmpty] -> u.conditions;
    "ConditionFileNotEmpty": config_parse_unit_condition_path[ConditionType::FileNotEmpty] -> u.conditions;
    "ConditionFileIsExecutable": config_parse_unit_condition_path[ConditionType::FileIsExecutable] -> u.conditions;
    "ConditionNeedsUpdate": config_parse_unit_condition_path[ConditionType::NeedsUpdate] -> u.conditions;
    "ConditionFirstBoot": config_parse_unit_condition_string[ConditionType::FirstBoot] -> u.conditions;
    "ConditionArchitecture": config_parse_unit_condition_string[ConditionType::Architecture] -> u.conditions;
    "ConditionFirmware": config_parse_unit_condition_string[ConditionType::Firmware] -> u.conditions;
    "ConditionVirtualization": config_parse_unit_condition_string[ConditionType::Virtualization] -> u.conditions;
    "ConditionHost": config_parse_unit_condition_string[ConditionType::Host] -> u.conditions;
    "ConditionFraction": config_parse_unit_condition_string[ConditionType::Fraction] -> u.conditions;
    "ConditionKernelCommandLine": config_parse_unit_condition_string[ConditionType::KernelCommandLine] -> u.conditions;
    "ConditionKernelVersion": config_parse_unit_condition_string[ConditionType::Version] -> u.conditions;
    "ConditionVersion": config_parse_unit_condition_string[ConditionType::Version] -> u.conditions;
    "ConditionCredential": config_parse_unit_condition_string[ConditionType::Credential] -> u.conditions;
    "ConditionSecurity": config_parse_unit_condition_string[ConditionType::Security] -> u.conditions;
    "ConditionCapability": config_parse_unit_condition_string[ConditionType::Capability] -> u.conditions;
    "ConditionACPower": config_parse_unit_condition_string[ConditionType::AcPower] -> u.conditions;
    "ConditionMemory": config_parse_unit_condition_string[ConditionType::Memory] -> u.conditions;
    "ConditionCPUFeature": config_parse_unit_condition_string[ConditionType::CpuFeature] -> u.conditions;
    "ConditionCPUs": config_parse_unit_condition_string[ConditionType::Cpus] -> u.conditions;
    "ConditionEnvironment": config_parse_unit_condition_string[ConditionType::Environment] -> u.conditions;
    "ConditionUser": config_parse_unit_condition_string[ConditionType::User] -> u.conditions;
    "ConditionGroup": config_parse_unit_condition_string[ConditionType::Group] -> u.conditions;
    "ConditionControlGroupController": config_parse_unit_condition_string[ConditionType::ControlGroupController] -> u.conditions;
    "ConditionOSRelease": config_parse_unit_condition_string[ConditionType::OsRelease] -> u.conditions;
    "ConditionMachineTag": config_parse_unit_condition_string[ConditionType::MachineTag] -> u.conditions;
    "ConditionMemoryPressure": config_parse_unit_condition_string[ConditionType::MemoryPressure] -> u.conditions;
    "ConditionCPUPressure": config_parse_unit_condition_string[ConditionType::CpuPressure] -> u.conditions;
    "ConditionIOPressure": config_parse_unit_condition_string[ConditionType::IoPressure] -> u.conditions;
    "ConditionKernelModuleLoaded": config_parse_unit_condition_string[ConditionType::KernelModuleLoaded] -> u.conditions;
    "AssertPathExists": config_parse_unit_condition_path[ConditionType::PathExists] -> u.asserts;
    "AssertPathExistsGlob": config_parse_unit_condition_path[ConditionType::PathExistsGlob] -> u.asserts;
    "AssertPathIsDirectory": config_parse_unit_condition_path[ConditionType::PathIsDirectory] -> u.asserts;
    "AssertPathIsSymbolicLink": config_parse_unit_condition_path[ConditionType::PathIsSymbolicLink] -> u.asserts;
    "AssertPathIsMountPoint": config_parse_unit_condition_path[ConditionType::PathIsMountPoint] -> u.asserts;
    "AssertPathIsReadWrite": config_parse_unit_condition_path[ConditionType::PathIsReadWrite] -> u.asserts;
    "AssertPathIsEncrypted": config_parse_unit_condition_path[ConditionType::PathIsEncrypted] -> u.asserts;
    "AssertPathIsSocket": config_parse_unit_condition_path[ConditionType::PathIsSocket] -> u.asserts;
    "AssertDirectoryNotEmpty": config_parse_unit_condition_path[ConditionType::DirectoryNotEmpty] -> u.asserts;
    "AssertFileNotEmpty": config_parse_unit_condition_path[ConditionType::FileNotEmpty] -> u.asserts;
    "AssertFileIsExecutable": config_parse_unit_condition_path[ConditionType::FileIsExecutable] -> u.asserts;
    "AssertNeedsUpdate": config_parse_unit_condition_path[ConditionType::NeedsUpdate] -> u.asserts;
    "AssertFirstBoot": config_parse_unit_condition_string[ConditionType::FirstBoot] -> u.asserts;
    "AssertArchitecture": config_parse_unit_condition_string[ConditionType::Architecture] -> u.asserts;
    "AssertVirtualization": config_parse_unit_condition_string[ConditionType::Virtualization] -> u.asserts;
    "AssertHost": config_parse_unit_condition_string[ConditionType::Host] -> u.asserts;
    "AssertFraction": config_parse_unit_condition_string[ConditionType::Fraction] -> u.asserts;
    "AssertKernelCommandLine": config_parse_unit_condition_string[ConditionType::KernelCommandLine] -> u.asserts;
    "AssertKernelVersion": config_parse_unit_condition_string[ConditionType::Version] -> u.asserts;
    "AssertVersion": config_parse_unit_condition_string[ConditionType::Version] -> u.asserts;
    "AssertCredential": config_parse_unit_condition_string[ConditionType::Credential] -> u.asserts;
    "AssertSecurity": config_parse_unit_condition_string[ConditionType::Security] -> u.asserts;
    "AssertCapability": config_parse_unit_condition_string[ConditionType::Capability] -> u.asserts;
    "AssertACPower": config_parse_unit_condition_string[ConditionType::AcPower] -> u.asserts;
    "AssertMemory": config_parse_unit_condition_string[ConditionType::Memory] -> u.asserts;
    "AssertCPUFeature": config_parse_unit_condition_string[ConditionType::CpuFeature] -> u.asserts;
    "AssertCPUs": config_parse_unit_condition_string[ConditionType::Cpus] -> u.asserts;
    "AssertEnvironment": config_parse_unit_condition_string[ConditionType::Environment] -> u.asserts;
    "AssertUser": config_parse_unit_condition_string[ConditionType::User] -> u.asserts;
    "AssertGroup": config_parse_unit_condition_string[ConditionType::Group] -> u.asserts;
    "AssertControlGroupController": config_parse_unit_condition_string[ConditionType::ControlGroupController] -> u.asserts;
    "AssertOSRelease": config_parse_unit_condition_string[ConditionType::OsRelease] -> u.asserts;
    "AssertMachineTag": config_parse_unit_condition_string[ConditionType::MachineTag] -> u.asserts;
    "AssertMemoryPressure": config_parse_unit_condition_string[ConditionType::MemoryPressure] -> u.asserts;
    "AssertCPUPressure": config_parse_unit_condition_string[ConditionType::CpuPressure] -> u.asserts;
    "AssertIOPressure": config_parse_unit_condition_string[ConditionType::IoPressure] -> u.asserts;
    "AssertKernelModuleLoaded": config_parse_unit_condition_string[ConditionType::KernelModuleLoaded] -> u.asserts;
    "CollectMode": config_parse_collect_mode => u.collect_mode;
};

const SERVICE: &[Setting] = settings! { u:
    "PIDFile": config_parse_pid_file;
    "ExecCondition": config_parse_exec -> u.service_mut().exec_command[ServiceExecCommand::Condition as usize];
    "ExecStartPre": config_parse_exec -> u.service_mut().exec_command[ServiceExecCommand::StartPre as usize];
    "ExecStart": config_parse_exec -> u.service_mut().exec_command[ServiceExecCommand::Start as usize];
    "ExecStartPost": config_parse_exec -> u.service_mut().exec_command[ServiceExecCommand::StartPost as usize];
    "ExecReload": config_parse_exec -> u.service_mut().exec_command[ServiceExecCommand::Reload as usize];
    "ExecReloadPost": config_parse_exec -> u.service_mut().exec_command[ServiceExecCommand::ReloadPost as usize];
    "ExecStop": config_parse_exec -> u.service_mut().exec_command[ServiceExecCommand::Stop as usize];
    "ExecStopPost": config_parse_exec -> u.service_mut().exec_command[ServiceExecCommand::StopPost as usize];
    "RestartSec": config_parse_sec => u.service_mut().restart_usec;
    "RestartSteps": config_parse_unsigned => u.service_mut().restart_steps;
    "RestartMaxDelaySec": config_parse_sec => u.service_mut().restart_max_delay_usec;
    "RestartRandomizedDelaySec": config_parse_sec => u.service_mut().restart_randomized_delay_usec;
    "TimeoutSec": config_parse_service_timeout;
    "TimeoutStartSec": config_parse_service_timeout;
    "TimeoutStopSec": config_parse_sec_fix_0 => u.service_mut().timeout_stop_usec;
    "TimeoutAbortSec": config_parse_service_timeout_abort;
    "TimeoutStartFailureMode": config_parse_service_timeout_failure_mode => u.service_mut().timeout_start_failure_mode;
    "TimeoutStopFailureMode": config_parse_service_timeout_failure_mode => u.service_mut().timeout_stop_failure_mode;
    "RuntimeMaxSec": config_parse_sec => u.service_mut().runtime_max_usec;
    "RuntimeRandomizedExtraSec": config_parse_sec => u.service_mut().runtime_rand_extra_usec;
    "WatchdogSec": config_parse_sec => u.service_mut().watchdog_usec;
    "StartLimitInterval": config_parse_sec => u.start_ratelimit.interval;
    "StartLimitBurst": config_parse_unsigned => u.start_ratelimit.burst;
    "StartLimitAction": config_parse_emergency_action -> u.start_limit_action;
    "FailureAction": config_parse_emergency_action -> u.failure_action;
    "RebootArgument": config_parse_unit_string_printf -> u.reboot_arg;
    "Type": config_parse_service_type => u.service_mut().kind;
    "ExitType": config_parse_service_exit_type => u.service_mut().exit_type;
    "Restart": config_parse_service_restart => u.service_mut().restart;
    "RestartMode": config_parse_service_restart_mode => u.service_mut().restart_mode;
    "PermissionsStartOnly": config_parse_bool => u.service_mut().permissions_start_only;
    "RootDirectoryStartOnly": config_parse_bool => u.service_mut().root_directory_start_only;
    "RemainAfterExit": config_parse_bool => u.service_mut().remain_after_exit;
    "GuessMainPID": config_parse_bool => u.service_mut().guess_main_pid;
    "RestartPreventExitStatus": config_parse_set_status => u.service_mut().restart_prevent_status;
    "RestartForceExitStatus": config_parse_set_status => u.service_mut().restart_force_status;
    "SuccessExitStatus": config_parse_set_status => u.service_mut().success_status;
    "SysVStartPriority": config_parse_warn_compat[Disabled::Legacy];
    "NonBlocking": config_parse_bool => u.exec_mut().non_blocking;
    "BusName": config_parse_bus_name;
    "FileDescriptorStoreMax": config_parse_unsigned => u.service_mut().n_fd_store_max;
    "FileDescriptorStorePreserve": config_parse_exec_preserve_mode => u.service_mut().fd_store_preserve_mode;
    "LUOSession": config_parse_luo_sessions => u.service_mut().luo_sessions;
    "NotifyAccess": config_parse_notify_access => u.service_mut().notify_access;
    "Sockets": config_parse_service_sockets;
    "BusPolicy": config_parse_warn_compat[Disabled::Legacy];
    "USBFunctionDescriptors": config_parse_unit_path_printf -> u.service_mut().usb_function_descriptors;
    "USBFunctionStrings": config_parse_unit_path_printf -> u.service_mut().usb_function_strings;
    "OOMPolicy": config_parse_oom_policy => u.service_mut().oom_policy;
    "OpenFile": config_parse_open_file => u.service_mut().open_files;
    "ReloadSignal": config_parse_signal => u.service_mut().reload_signal;
    "RefreshOnReload": config_parse_service_refresh_on_reload;
};

const SOCKET: &[Setting] = settings! { u:
    "ListenStream": config_parse_socket_listen[SocketType::Socket];
    "ListenDatagram": config_parse_socket_listen[SocketType::Socket];
    "ListenSequentialPacket": config_parse_socket_listen[SocketType::Socket];
    "ListenFIFO": config_parse_socket_listen[SocketType::Fifo];
    "ListenNetlink": config_parse_socket_listen[SocketType::Socket];
    "ListenSpecial": config_parse_socket_listen[SocketType::Special];
    "ListenMessageQueue": config_parse_socket_listen[SocketType::Mqueue];
    "ListenUSBFunction": config_parse_socket_listen[SocketType::UsbFunction];
    "SocketProtocol": config_parse_socket_protocol => u.socket_mut().socket_protocol;
    "BindIPv6Only": config_parse_socket_bind => u.socket_mut().bind_ipv6_only;
    "Backlog": config_parse_unsigned => u.socket_mut().backlog;
    "BindToDevice": config_parse_socket_bindtodevice;
    "ExecStartPre": config_parse_exec -> u.socket_mut().exec_command[SocketExecCommand::StartPre as usize];
    "ExecStartPost": config_parse_exec -> u.socket_mut().exec_command[SocketExecCommand::StartPost as usize];
    "ExecStopPre": config_parse_exec -> u.socket_mut().exec_command[SocketExecCommand::StopPre as usize];
    "ExecStopPost": config_parse_exec -> u.socket_mut().exec_command[SocketExecCommand::StopPost as usize];
    "TimeoutSec": config_parse_sec_fix_0 => u.socket_mut().timeout_usec;
    "SocketUser": config_parse_user_group_compat -> u.socket_mut().user;
    "SocketGroup": config_parse_user_group_compat -> u.socket_mut().group;
    "SocketMode": config_parse_mode => u.socket_mut().socket_mode;
    "DirectoryMode": config_parse_mode => u.socket_mut().directory_mode;
    "Accept": config_parse_bool => u.socket_mut().accept;
    "FlushPending": config_parse_bool => u.socket_mut().flush_pending;
    "Writable": config_parse_bool => u.socket_mut().writable;
    "MaxConnections": config_parse_unsigned => u.socket_mut().max_connections;
    "MaxConnectionsPerSource": config_parse_unsigned => u.socket_mut().max_connections_per_source;
    "KeepAlive": config_parse_bool => u.socket_mut().keep_alive;
    "KeepAliveTimeSec": config_parse_sec => u.socket_mut().keep_alive_time;
    "KeepAliveIntervalSec": config_parse_sec => u.socket_mut().keep_alive_interval;
    "KeepAliveProbes": config_parse_unsigned => u.socket_mut().keep_alive_cnt;
    "DeferAcceptSec": config_parse_sec => u.socket_mut().defer_accept;
    "NoDelay": config_parse_bool => u.socket_mut().no_delay;
    "Priority": config_parse_int => u.socket_mut().priority;
    "ReceiveBuffer": config_parse_iec_size => u.socket_mut().receive_buffer;
    "SendBuffer": config_parse_iec_size => u.socket_mut().send_buffer;
    "IPTOS": config_parse_ip_tos => u.socket_mut().ip_tos;
    "IPTTL": config_parse_int => u.socket_mut().ip_ttl;
    "Mark": config_parse_int => u.socket_mut().mark;
    "PipeSize": config_parse_iec_size => u.socket_mut().pipe_size;
    "FreeBind": config_parse_bool => u.socket_mut().free_bind;
    "Transparent": config_parse_bool => u.socket_mut().transparent;
    "Broadcast": config_parse_bool => u.socket_mut().broadcast;
    "PassCredentials": config_parse_bool => u.socket_mut().pass_cred;
    "PassPIDFD": config_parse_bool => u.socket_mut().pass_pidfd;
    "PassSecurity": config_parse_bool => u.socket_mut().pass_sec;
    "PassPacketInfo": config_parse_bool => u.socket_mut().pass_pktinfo;
    "AcceptFileDescriptors": config_parse_bool => u.socket_mut().pass_rights;
    "Timestamping": config_parse_socket_timestamping => u.socket_mut().timestamping;
    "TCPCongestion": config_parse_string => u.socket_mut().tcp_congestion;
    "ReusePort": config_parse_bool => u.socket_mut().reuse_port;
    "MessageQueueMaxMessages": config_parse_long => u.socket_mut().mq_maxmsg;
    "MessageQueueMessageSize": config_parse_iec_size_long => u.socket_mut().mq_msgsize;
    "RemoveOnStop": config_parse_bool => u.socket_mut().remove_on_stop;
    "Symlinks": config_parse_unit_path_strv_printf -> u.socket_mut().symlinks;
    "FileDescriptorName": config_parse_fdname;
    "Service": config_parse_socket_service;
    "PassFileDescriptorsToExec": config_parse_bool => u.socket_mut().pass_fds_to_exec;
    "TriggerLimitIntervalSec": config_parse_sec => u.socket_mut().trigger_limit.interval;
    "TriggerLimitBurst": config_parse_unsigned => u.socket_mut().trigger_limit.burst;
    "PollLimitIntervalSec": config_parse_sec => u.socket_mut().poll_limit.interval;
    "PollLimitBurst": config_parse_unsigned => u.socket_mut().poll_limit.burst;
    "DeferTrigger": config_parse_socket_defer_trigger => u.socket_mut().defer_trigger;
    "DeferTriggerMaxSec": config_parse_sec_fix_0 => u.socket_mut().defer_trigger_max_usec;
    "XAttrEntryPoint": config_parse_xattr -> u.socket_mut().xattr_entrypoint;
    "XAttrListen": config_parse_xattr -> u.socket_mut().xattr_listen;
    "XAttrAccept": config_parse_xattr -> u.socket_mut().xattr_accept;
    "SmackLabel": config_parse_unit_string_printf -> u.socket_mut().smack;
    "SmackLabelIPIn": config_parse_unit_string_printf -> u.socket_mut().smack_ip_in;
    "SmackLabelIPOut": config_parse_unit_string_printf -> u.socket_mut().smack_ip_out;
    "SELinuxContextFromNet": config_parse_socket_selinux_context_from_net[Disabled::Configuration];
};

const MOUNT: &[Setting] = settings! { u:
    "What": config_parse_mount_node -> u.mount_mut().parameters_fragment.what;
    "Where": config_parse_unit_path_printf -> u.mount_mut().mount_where;
    "Options": config_parse_unit_string_printf -> u.mount_mut().parameters_fragment.options;
    "Type": config_parse_unit_string_printf -> u.mount_mut().parameters_fragment.fstype;
    "TimeoutSec": config_parse_sec_fix_0 => u.mount_mut().timeout_usec;
    "DirectoryMode": config_parse_mode => u.mount_mut().directory_mode;
    "SloppyOptions": config_parse_bool => u.mount_mut().sloppy_options;
    "LazyUnmount": config_parse_bool => u.mount_mut().lazy_unmount;
    "ForceUnmount": config_parse_bool => u.mount_mut().force_unmount;
    "ReadWriteOnly": config_parse_bool => u.mount_mut().read_write_only;
};

const AUTOMOUNT: &[Setting] = settings! { u:
    "Where": config_parse_unit_path_printf -> u.automount_mut().mount_where;
    "ExtraOptions": config_parse_unit_string_printf -> u.automount_mut().extra_options;
    "DirectoryMode": config_parse_mode => u.automount_mut().directory_mode;
    "TimeoutIdleSec": config_parse_sec_fix_0 => u.automount_mut().timeout_idle_usec;
};

const SWAP: &[Setting] = settings! { u:
    "What": config_parse_mount_node -> u.swap_mut().parameters_fragment.what;
    "Priority": config_parse_swap_priority;
    "Options": config_parse_unit_string_printf -> u.swap_mut().parameters_fragment.options;
    "TimeoutSec": config_parse_sec_fix_0 => u.swap_mut().timeout_usec;
};

const TIMER: &[Setting] = settings! { u:
    "OnCalendar": config_parse_timer;
    "OnActiveSec": config_parse_timer;
    "OnBootSec": config_parse_timer;
    "OnStartupSec": config_parse_timer;
    "OnUnitActiveSec": config_parse_timer;
    "OnUnitInactiveSec": config_parse_timer;
    "OnClockChange": config_parse_bool => u.timer_mut().on_clock_change;
    "OnTimezoneChange": config_parse_bool => u.timer_mut().on_timezone_change;
    "Persistent": config_parse_bool => u.timer_mut().persistent;
    "WakeSystem": config_parse_bool => u.timer_mut().wake_system;
    "RemainAfterElapse": config_parse_bool => u.timer_mut().remain_after_elapse;
    "FixedRandomDelay": config_parse_bool => u.timer_mut().fixed_random_delay;
    "DeferReactivation": config_parse_bool => u.timer_mut().defer_reactivation;
    "AccuracySec": config_parse_sec => u.timer_mut().accuracy_usec;
    "RandomizedDelaySec": config_parse_sec => u.timer_mut().random_delay_usec;
    "RandomizedOffsetSec": config_parse_sec => u.timer_mut().random_offset_usec;
    "Unit": config_parse_trigger_unit;
};

const PATH: &[Setting] = settings! { u:
    "PathExists": config_parse_path_spec;
    "PathExistsGlob": config_parse_path_spec;
    "PathChanged": config_parse_path_spec;
    "PathModified": config_parse_path_spec;
    "DirectoryNotEmpty": config_parse_path_spec;
    "Unit": config_parse_trigger_unit;
    "MakeDirectory": config_parse_bool => u.path_mut().make_directory;
    "DirectoryMode": config_parse_mode => u.path_mut().directory_mode;
    "TriggerLimitIntervalSec": config_parse_sec => u.path_mut().trigger_limit.interval;
    "TriggerLimitBurst": config_parse_unsigned => u.path_mut().trigger_limit.burst;
};

const SLICE: &[Setting] = settings! { u:
    "ConcurrencySoftMax": config_parse_concurrency_max => u.slice_mut().concurrency_soft_max;
    "ConcurrencyHardMax": config_parse_concurrency_max => u.slice_mut().concurrency_hard_max;
    "ActivatingConcurrencyMax": config_parse_concurrency_max => u.slice_mut().activating_concurrency_max;
};

const SCOPE: &[Setting] = settings! { u:
    "RuntimeMaxSec": config_parse_sec => u.scope_mut().runtime_max_usec;
    "RuntimeRandomizedExtraSec": config_parse_sec => u.scope_mut().runtime_rand_extra_usec;
    "TimeoutStopSec": config_parse_sec => u.scope_mut().timeout_stop_usec;
    "OOMPolicy": config_parse_oom_policy => u.scope_mut().oom_policy;
};

const INSTALL: &[Setting] = settings! { u:
    "Alias": config_parse_noop;
    "WantedBy": config_parse_noop;
    "RequiredBy": config_parse_noop;
    "UpheldBy": config_parse_noop;
    "Also": config_parse_noop;
    "DefaultInstance": config_parse_noop;
};

const EXEC_CONTEXT: &[Setting] = settings! { u:
    "WorkingDirectory": config_parse_working_directory;
    "RootDirectory": config_parse_unit_path_printf[true] -> u.exec_mut().root_directory;
    "RootImage": config_parse_unit_path_printf[true] -> u.exec_mut().root_image;
    "RootImageOptions": config_parse_root_image_options;
    "RootImagePolicy": config_parse_image_policy => u.exec_mut().root_image_policy;
    "RootHash": config_parse_exec_root_hash => *u.exec_mut();
    "RootHashSignature": config_parse_exec_root_hash_sig => *u.exec_mut();
    "RootVerity": config_parse_unit_path_printf[true] -> u.exec_mut().root_verity;
    "RootEphemeral": config_parse_bool => u.exec_mut().root_ephemeral;
    "RootMStack": config_parse_unit_path_printf[true] -> u.exec_mut().root_mstack;
    "ExtensionDirectories": config_parse_namespace_path_strv -> u.exec_mut().extension_directories;
    "ExtensionImages": config_parse_extension_images;
    "ExtensionImagePolicy": config_parse_image_policy => u.exec_mut().extension_image_policy;
    "MountImages": config_parse_mount_images;
    "MountImagePolicy": config_parse_image_policy => u.exec_mut().mount_image_policy;
    "User": config_parse_user_group_compat -> u.exec_mut().user;
    "Group": config_parse_user_group_compat -> u.exec_mut().group;
    "SupplementaryGroups": config_parse_user_group_strv_compat -> u.exec_mut().supplementary_groups;
    "SetLoginEnvironment": config_parse_tristate => u.exec_mut().set_login_environment;
    "Nice": config_parse_exec_nice => *u.exec_mut();
    "OOMScoreAdjust": config_parse_exec_oom_score_adjust => *u.exec_mut();
    "CoredumpFilter": config_parse_exec_coredump_filter => *u.exec_mut();
    "IOSchedulingClass": config_parse_exec_io_class => *u.exec_mut();
    "IOSchedulingPriority": config_parse_exec_io_priority => *u.exec_mut();
    "CPUSchedulingPolicy": config_parse_exec_cpu_sched_policy => *u.exec_mut();
    "CPUSchedulingPriority": config_parse_exec_cpu_sched_prio => *u.exec_mut();
    "CPUSchedulingResetOnFork": config_parse_bool => u.exec_mut().cpu_sched_reset_on_fork;
    "CPUAffinity": config_parse_exec_cpu_affinity;
    "NUMAPolicy": config_parse_numa_policy => u.exec_mut().numa_policy.policy_type;
    "NUMAMask": config_parse_unit_numa_mask -> u.exec_mut().numa_policy.nodes;
    "UMask": config_parse_mode => u.exec_mut().umask;
    "Environment": config_parse_environ -> u.exec_mut().environment;
    "EnvironmentFile": config_parse_unit_env_file -> u.exec_mut().environment_files;
    "PassEnvironment": config_parse_pass_environ -> u.exec_mut().pass_environment;
    "UnsetEnvironment": config_parse_unset_environ -> u.exec_mut().unset_environment;
    "DynamicUser": config_parse_bool[true] => u.exec_mut().dynamic_user;
    "RemoveIPC": config_parse_bool => u.exec_mut().remove_ipc;
    "StandardInput": config_parse_exec_input;
    "StandardOutput": config_parse_exec_output;
    "StandardError": config_parse_exec_output;
    "StandardInputText": config_parse_exec_input_text;
    "StandardInputData": config_parse_exec_input_data => u.exec_mut().stdin_data;
    "TTYPath": config_parse_unit_path_printf -> u.exec_mut().tty_path;
    "TTYReset": config_parse_bool => u.exec_mut().tty_reset;
    "TTYVHangup": config_parse_bool => u.exec_mut().tty_vhangup;
    "TTYVTDisallocate": config_parse_bool => u.exec_mut().tty_vt_disallocate;
    "TTYRows": config_parse_tty_size => u.exec_mut().tty_rows;
    "TTYColumns": config_parse_tty_size => u.exec_mut().tty_cols;
    "SyslogIdentifier": config_parse_unit_string_printf -> u.exec_mut().syslog_identifier;
    "SyslogFacility": config_parse_log_facility => u.exec_mut().syslog_priority;
    "SyslogLevel": config_parse_log_level => u.exec_mut().syslog_priority;
    "SyslogLevelPrefix": config_parse_bool => u.exec_mut().syslog_level_prefix;
    "LogLevelMax": config_parse_log_level_max => u.exec_mut().log_level_max;
    "LogRateLimitIntervalSec": config_parse_sec => u.exec_mut().log_ratelimit.interval;
    "LogRateLimitBurst": config_parse_unsigned => u.exec_mut().log_ratelimit.burst;
    "LogExtraFields": config_parse_log_extra_fields;
    "LogFilterPatterns": config_parse_log_filter_patterns => *u.exec_mut();
    "Capabilities": config_parse_warn_compat[Disabled::Legacy] => *u.exec_mut();
    "SecureBits": config_parse_exec_secure_bits => u.exec_mut().secure_bits;
    "CapabilityBoundingSet": config_parse_capability_set => u.exec_mut().capability_bounding_set;
    "AmbientCapabilities": config_parse_capability_set => u.exec_mut().capability_ambient_set;
    "TimerSlackNSec": config_parse_nsec => u.exec_mut().timer_slack_nsec;
    "NoNewPrivileges": config_parse_bool => u.exec_mut().no_new_privileges;
    "KeyringMode": config_parse_exec_keyring_mode => u.exec_mut().keyring_mode;
    "ProtectProc": config_parse_protect_proc => u.exec_mut().protect_proc;
    "ProcSubset": config_parse_proc_subset => u.exec_mut().proc_subset;
    "PrivateBPF": config_parse_private_bpf => u.exec_mut().private_bpf;
    "BPFDelegateCommands": config_parse_bpf_delegate_commands => u.exec_mut().bpf_delegate_commands;
    "BPFDelegateMaps": config_parse_bpf_delegate_maps => u.exec_mut().bpf_delegate_maps;
    "BPFDelegatePrograms": config_parse_bpf_delegate_programs => u.exec_mut().bpf_delegate_programs;
    "BPFDelegateAttachments": config_parse_bpf_delegate_attachments => u.exec_mut().bpf_delegate_attachments;
    "SystemCallFilter": config_parse_syscall_filter => *u.exec_mut();
    "SystemCallArchitectures": config_parse_syscall_archs => u.exec_mut().syscall_archs;
    "SystemCallErrorNumber": config_parse_syscall_errno => u.exec_mut().syscall_errno;
    "SystemCallLog": config_parse_syscall_log => *u.exec_mut();
    "MemoryDenyWriteExecute": config_parse_bool => u.exec_mut().memory_deny_write_execute;
    "RestrictNamespaces": config_parse_namespace_flags => u.exec_mut().restrict_namespaces;
    "RestrictRealtime": config_parse_bool => u.exec_mut().restrict_realtime;
    "RestrictSUIDSGID": config_parse_bool => u.exec_mut().restrict_suid_sgid;
    "RestrictAddressFamilies": config_parse_address_families => *u.exec_mut();
    "LockPersonality": config_parse_bool => u.exec_mut().lock_personality;
    "DelegateNamespaces": config_parse_namespace_flags => u.exec_mut().delegate_namespaces;
    "RestrictFileSystems": config_parse_restrict_filesystems => *u.exec_mut();
    "LimitCPU": config_parse_rlimit[libc::RLIMIT_CPU] => u.exec_mut().rlimit;
    "LimitFSIZE": config_parse_rlimit[libc::RLIMIT_FSIZE] => u.exec_mut().rlimit;
    "LimitDATA": config_parse_rlimit[libc::RLIMIT_DATA] => u.exec_mut().rlimit;
    "LimitSTACK": config_parse_rlimit[libc::RLIMIT_STACK] => u.exec_mut().rlimit;
    "LimitCORE": config_parse_rlimit[libc::RLIMIT_CORE] => u.exec_mut().rlimit;
    "LimitRSS": config_parse_rlimit[libc::RLIMIT_RSS] => u.exec_mut().rlimit;
    "LimitNOFILE": config_parse_rlimit[libc::RLIMIT_NOFILE] => u.exec_mut().rlimit;
    "LimitAS": config_parse_rlimit[libc::RLIMIT_AS] => u.exec_mut().rlimit;
    "LimitNPROC": config_parse_rlimit[libc::RLIMIT_NPROC] => u.exec_mut().rlimit;
    "LimitMEMLOCK": config_parse_rlimit[libc::RLIMIT_MEMLOCK] => u.exec_mut().rlimit;
    "LimitLOCKS": config_parse_rlimit[libc::RLIMIT_LOCKS] => u.exec_mut().rlimit;
    "LimitSIGPENDING": config_parse_rlimit[libc::RLIMIT_SIGPENDING] => u.exec_mut().rlimit;
    "LimitMSGQUEUE": config_parse_rlimit[libc::RLIMIT_MSGQUEUE] => u.exec_mut().rlimit;
    "LimitNICE": config_parse_rlimit[libc::RLIMIT_NICE] => u.exec_mut().rlimit;
    "LimitRTPRIO": config_parse_rlimit[libc::RLIMIT_RTPRIO] => u.exec_mut().rlimit;
    "LimitRTTIME": config_parse_rlimit[libc::RLIMIT_RTTIME] => u.exec_mut().rlimit;
    "ReadWriteDirectories": config_parse_namespace_path_strv -> u.exec_mut().read_write_paths;
    "ReadOnlyDirectories": config_parse_namespace_path_strv -> u.exec_mut().read_only_paths;
    "InaccessibleDirectories": config_parse_namespace_path_strv -> u.exec_mut().inaccessible_paths;
    "ReadWritePaths": config_parse_namespace_path_strv -> u.exec_mut().read_write_paths;
    "ReadOnlyPaths": config_parse_namespace_path_strv -> u.exec_mut().read_only_paths;
    "InaccessiblePaths": config_parse_namespace_path_strv -> u.exec_mut().inaccessible_paths;
    "ExecPaths": config_parse_namespace_path_strv -> u.exec_mut().exec_paths;
    "NoExecPaths": config_parse_namespace_path_strv -> u.exec_mut().no_exec_paths;
    "ExecSearchPath": config_parse_colon_separated_paths -> u.exec_mut().exec_search_path;
    "BindPaths": config_parse_bind_paths;
    "BindReadOnlyPaths": config_parse_bind_paths;
    "TemporaryFileSystem": config_parse_temporary_filesystems;
    "PrivateTmp": config_parse_private_tmp => u.exec_mut().private_tmp;
    "PrivateDevices": config_parse_bool => u.exec_mut().private_devices;
    "ProtectKernelTunables": config_parse_bool => u.exec_mut().protect_kernel_tunables;
    "ProtectKernelModules": config_parse_bool => u.exec_mut().protect_kernel_modules;
    "ProtectKernelLogs": config_parse_bool => u.exec_mut().protect_kernel_logs;
    "ProtectClock": config_parse_bool => u.exec_mut().protect_clock;
    "ProtectControlGroups": config_parse_protect_control_groups => u.exec_mut().protect_control_groups;
    "UserNamespacePath": config_parse_unit_path_printf -> u.exec_mut().user_namespace_path;
    "NetworkNamespacePath": config_parse_unit_path_printf -> u.exec_mut().network_namespace_path;
    "IPCNamespacePath": config_parse_unit_path_printf -> u.exec_mut().ipc_namespace_path;
    "LogNamespace": config_parse_log_namespace;
    "PrivateNetwork": config_parse_bool => u.exec_mut().private_network;
    "PrivateUsers": config_parse_private_users => u.exec_mut().private_users;
    "PrivateMounts": config_parse_tristate => u.exec_mut().private_mounts;
    "PrivateIPC": config_parse_bool => u.exec_mut().private_ipc;
    "PrivatePIDs": config_parse_private_pids => u.exec_mut().private_pids;
    "ProtectSystem": config_parse_protect_system => u.exec_mut().protect_system;
    "ProtectHome": config_parse_protect_home => u.exec_mut().protect_home;
    "MountFlags": config_parse_exec_mount_propagation_flag => u.exec_mut().mount_propagation_flag;
    "MountAPIVFS": config_parse_tristate => u.exec_mut().mount_apivfs;
    "BindLogSockets": config_parse_tristate => u.exec_mut().bind_log_sockets;
    "Personality": config_parse_personality => u.exec_mut().personality;
    "RuntimeDirectoryPreserve": config_parse_exec_preserve_mode => u.exec_mut().runtime_directory_preserve_mode;
    "RuntimeDirectoryMode": config_parse_mode => u.exec_mut().directories[ExecDirectoryType::Runtime as usize].mode;
    "RuntimeDirectory": config_parse_exec_directories -> u.exec_mut().directories[ExecDirectoryType::Runtime as usize];
    "StateDirectoryMode": config_parse_mode => u.exec_mut().directories[ExecDirectoryType::State as usize].mode;
    "StateDirectoryAccounting": config_parse_bool => u.exec_mut().directories[ExecDirectoryType::State as usize].exec_quota.quota_accounting;
    "StateDirectoryQuota": config_parse_exec_quota => u.exec_mut().directories[ExecDirectoryType::State as usize].exec_quota;
    "StateDirectory": config_parse_exec_directories -> u.exec_mut().directories[ExecDirectoryType::State as usize];
    "CacheDirectoryMode": config_parse_mode => u.exec_mut().directories[ExecDirectoryType::Cache as usize].mode;
    "CacheDirectoryAccounting": config_parse_bool => u.exec_mut().directories[ExecDirectoryType::Cache as usize].exec_quota.quota_accounting;
    "CacheDirectoryQuota": config_parse_exec_quota => u.exec_mut().directories[ExecDirectoryType::Cache as usize].exec_quota;
    "CacheDirectory": config_parse_exec_directories -> u.exec_mut().directories[ExecDirectoryType::Cache as usize];
    "LogsDirectoryMode": config_parse_mode => u.exec_mut().directories[ExecDirectoryType::Logs as usize].mode;
    "LogsDirectoryAccounting": config_parse_bool => u.exec_mut().directories[ExecDirectoryType::Logs as usize].exec_quota.quota_accounting;
    "LogsDirectoryQuota": config_parse_exec_quota => u.exec_mut().directories[ExecDirectoryType::Logs as usize].exec_quota;
    "LogsDirectory": config_parse_exec_directories -> u.exec_mut().directories[ExecDirectoryType::Logs as usize];
    "ConfigurationDirectoryMode": config_parse_mode => u.exec_mut().directories[ExecDirectoryType::Configuration as usize].mode;
    "ConfigurationDirectory": config_parse_exec_directories -> u.exec_mut().directories[ExecDirectoryType::Configuration as usize];
    "SetCredential": config_parse_set_credential;
    "SetCredentialEncrypted": config_parse_set_credential[1];
    "LoadCredential": config_parse_load_credential;
    "LoadCredentialEncrypted": config_parse_load_credential[1];
    "ImportCredential": config_parse_import_credential;
    "TimeoutCleanSec": config_parse_sec => u.exec_mut().timeout_clean_usec;
    "PAMName": config_parse_unit_string_printf -> u.exec_mut().pam_name;
    "IgnoreSIGPIPE": config_parse_bool => u.exec_mut().ignore_sigpipe;
    "UtmpIdentifier": config_parse_unit_string_printf -> u.exec_mut().utmp_id;
    "UtmpMode": config_parse_exec_utmp_mode => u.exec_mut().utmp_mode;
    "SELinuxContext": config_parse_exec_selinux_context[Disabled::Configuration];
    "AppArmorProfile": config_parse_exec_apparmor_profile[Disabled::Configuration];
    "SmackProcessLabel": config_parse_exec_smack_process_label;
    "ProtectHostname": config_parse_protect_hostname;
    "MemoryKSM": config_parse_tristate => u.exec_mut().memory_ksm;
    "MemoryTHP": config_parse_exec_memory_thp => u.exec_mut().memory_thp;
};

const CGROUP_CONTEXT: &[Setting] = settings! { u:
    "Slice": config_parse_unit_slice;
    "AllowedCPUs": config_parse_unit_cpu_set -> u.cgroup_mut().cpuset_cpus;
    "StartupAllowedCPUs": config_parse_unit_cpu_set -> u.cgroup_mut().startup_cpuset_cpus;
    "AllowedMemoryNodes": config_parse_unit_cpu_set -> u.cgroup_mut().cpuset_mems;
    "StartupAllowedMemoryNodes": config_parse_unit_cpu_set -> u.cgroup_mut().startup_cpuset_mems;
    "CPUSetPartition": config_parse_cpuset_partition => u.cgroup_mut().cpuset_partition;
    "CPUAccounting": config_parse_warn_compat[Disabled::Legacy];
    "CPUWeight": config_parse_cg_cpu_weight => u.cgroup_mut().cpu_weight;
    "StartupCPUWeight": config_parse_cg_cpu_weight => u.cgroup_mut().startup_cpu_weight;
    "CPUShares": config_parse_warn_compat[Disabled::Legacy];
    "StartupCPUShares": config_parse_warn_compat[Disabled::Legacy];
    "CPUQuota": config_parse_cpu_quota => *u.cgroup_mut();
    "CPUQuotaPeriodSec": config_parse_sec_def_infinity => u.cgroup_mut().cpu_quota_period_usec;
    "MemoryAccounting": config_parse_bool => u.cgroup_mut().memory_accounting;
    "MemoryMin": config_parse_memory_limit => *u.cgroup_mut();
    "MemoryLow": config_parse_memory_limit => *u.cgroup_mut();
    "StartupMemoryLow": config_parse_memory_limit => *u.cgroup_mut();
    "DefaultMemoryMin": config_parse_warn_compat[Disabled::Legacy];
    "DefaultMemoryLow": config_parse_warn_compat[Disabled::Legacy];
    "DefaultStartupMemoryLow": config_parse_warn_compat[Disabled::Legacy];
    "MemoryHigh": config_parse_memory_limit => *u.cgroup_mut();
    "StartupMemoryHigh": config_parse_memory_limit => *u.cgroup_mut();
    "MemoryMax": config_parse_memory_limit => *u.cgroup_mut();
    "StartupMemoryMax": config_parse_memory_limit => *u.cgroup_mut();
    "MemorySwapMax": config_parse_memory_limit => *u.cgroup_mut();
    "StartupMemorySwapMax": config_parse_memory_limit => *u.cgroup_mut();
    "MemoryZSwapMax": config_parse_memory_limit => *u.cgroup_mut();
    "StartupMemoryZSwapMax": config_parse_memory_limit => *u.cgroup_mut();
    "MemoryZSwapWriteback": config_parse_bool => u.cgroup_mut().memory_zswap_writeback;
    "MemoryLimit": config_parse_warn_compat[Disabled::Legacy];
    "DeviceAllow": config_parse_device_allow;
    "DevicePolicy": config_parse_device_policy => u.cgroup_mut().device_policy;
    "IOAccounting": config_parse_bool => u.cgroup_mut().io_accounting;
    "IOWeight": config_parse_cg_weight => u.cgroup_mut().io_weight;
    "StartupIOWeight": config_parse_cg_weight => u.cgroup_mut().startup_io_weight;
    "IODeviceWeight": config_parse_io_device_weight;
    "IOReadBandwidthMax": config_parse_io_limit;
    "IOWriteBandwidthMax": config_parse_io_limit;
    "IOReadIOPSMax": config_parse_io_limit;
    "IOWriteIOPSMax": config_parse_io_limit;
    "IODeviceLatencyTargetSec": config_parse_io_device_latency;
    "BlockIOAccounting": config_parse_warn_compat[Disabled::Legacy];
    "BlockIOWeight": config_parse_warn_compat[Disabled::Legacy];
    "StartupBlockIOWeight": config_parse_warn_compat[Disabled::Legacy];
    "BlockIODeviceWeight": config_parse_warn_compat[Disabled::Legacy];
    "BlockIOReadBandwidth": config_parse_warn_compat[Disabled::Legacy];
    "BlockIOWriteBandwidth": config_parse_warn_compat[Disabled::Legacy];
    "TasksAccounting": config_parse_bool => u.cgroup_mut().tasks_accounting;
    "TasksMax": config_parse_unit_tasks_max;
    "Delegate": config_parse_delegate;
    "DelegateSubgroup": config_parse_delegate_subgroup;
    "DisableControllers": config_parse_disable_controllers => *u.cgroup_mut();
    "IPAccounting": config_parse_bool => u.cgroup_mut().ip_accounting;
    "IPAddressAllow": config_parse_in_addr_prefixes[libc::AF_UNSPEC] => u.cgroup_mut().ip_address_allow;
    "IPAddressDeny": config_parse_in_addr_prefixes[libc::AF_UNSPEC] => u.cgroup_mut().ip_address_deny;
    "IPIngressFilterPath": config_parse_ip_filter_bpf_progs -> u.cgroup_mut().ip_filters_ingress;
    "IPEgressFilterPath": config_parse_ip_filter_bpf_progs -> u.cgroup_mut().ip_filters_egress;
    "ManagedOOMSwap": config_parse_managed_oom_mode -> u.cgroup_mut().moom_swap;
    "ManagedOOMMemoryPressure": config_parse_managed_oom_mode -> u.cgroup_mut().moom_mem_pressure;
    "ManagedOOMMemoryPressureLimit": config_parse_managed_oom_mem_pressure_limit;
    "ManagedOOMMemoryPressureDurationSec": config_parse_managed_oom_mem_pressure_duration_sec;
    "ManagedOOMPreference": config_parse_managed_oom_preference => u.cgroup_mut().moom_preference;
    "OOMRules": config_parse_managed_oom_rules[1];
    "NetClass": config_parse_warn_compat[Disabled::Legacy];
    "BPFProgram": config_parse_bpf_foreign_program;
    "SocketBindAllow": config_parse_cgroup_socket_bind => u.cgroup_mut().socket_bind_allow;
    "SocketBindDeny": config_parse_cgroup_socket_bind => u.cgroup_mut().socket_bind_deny;
    "RestrictNetworkInterfaces": config_parse_restrict_network_interfaces => *u.cgroup_mut();
    "MemoryPressureThresholdSec": config_parse_sec => u.cgroup_mut().pressure[PressureResource::Memory as usize].threshold_usec;
    "MemoryPressureWatch": config_parse_pressure_watch => u.cgroup_mut().pressure[PressureResource::Memory as usize].watch;
    "CPUPressureThresholdSec": config_parse_sec => u.cgroup_mut().pressure[PressureResource::Cpu as usize].threshold_usec;
    "CPUPressureWatch": config_parse_pressure_watch => u.cgroup_mut().pressure[PressureResource::Cpu as usize].watch;
    "IOPressureThresholdSec": config_parse_sec => u.cgroup_mut().pressure[PressureResource::Io as usize].threshold_usec;
    "IOPressureWatch": config_parse_pressure_watch => u.cgroup_mut().pressure[PressureResource::Io as usize].watch;
    "NFTSet": config_parse_cgroup_nft_set => u.cgroup_mut().nft_set_context;
    "CoredumpReceive": config_parse_bool => u.cgroup_mut().coredump_receive;
    "BindNetworkInterface": config_parse_bind_network_interface;
};

const KILL_CONTEXT: &[Setting] = settings! { u:
    "SendSIGKILL": config_parse_bool => u.kill_mut().send_sigkill;
    "SendSIGHUP": config_parse_bool => u.kill_mut().send_sighup;
    "KillMode": config_parse_kill_mode => u.kill_mut().kill_mode;
    "KillSignal": config_parse_signal => u.kill_mut().kill_signal;
    "RestartKillSignal": config_parse_signal => u.kill_mut().restart_kill_signal;
    "FinalKillSignal": config_parse_signal => u.kill_mut().final_kill_signal;
    "WatchdogSignal": config_parse_signal => u.kill_mut().watchdog_signal;
};
