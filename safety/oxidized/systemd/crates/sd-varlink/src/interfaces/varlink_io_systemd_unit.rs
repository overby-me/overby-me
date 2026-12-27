use super::varlink_idl_common::TYPE_C_GROUP_PRESSURE_WATCH;
use super::varlink_idl_common::TYPE_EMERGENCY_ACTION;
use super::varlink_idl_common::TYPE_EXEC_COMMAND;
use super::varlink_idl_common::TYPE_EXEC_COMMAND_STATUS;
use super::varlink_idl_common::TYPE_EXEC_OUTPUT_TYPE;
use super::varlink_idl_common::TYPE_MANAGED_OOM_MODE;
use super::varlink_idl_common::TYPE_OOM_POLICY;
use super::varlink_idl_common::TYPE_PROCESS_ID;
use super::varlink_idl_common::TYPE_RATE_LIMIT;
use super::varlink_idl_common::TYPE_RESOURCE_LIMIT;
use super::varlink_idl_common::TYPE_RESOURCE_LIMIT_TABLE;
use super::varlink_idl_common::TYPE_TIMESTAMP;
use super::varlink_io_systemd_job::TYPE_JOB;
use super::varlink_io_systemd_job::TYPE_JOB_RESULT;
use super::varlink_io_systemd_job::TYPE_JOB_STATE;
use super::varlink_io_systemd_job::TYPE_JOB_TYPE;
use crate::idl::*;

pub const TYPE_EXEC_INPUT_TYPE: Symbol = enum_type(
    "ExecInputType",
    &[
        enum_value("null"),
        enum_value("tty"),
        enum_value("tty_force"),
        enum_value("tty_fail"),
        enum_value("socket"),
        enum_value("fd"),
        enum_value("data"),
        enum_value("file"),
    ],
);

pub const TYPE_EXEC_UTMP_MODE: Symbol = enum_type(
    "ExecUtmpMode",
    &[enum_value("init"), enum_value("login"), enum_value("user")],
);

pub const TYPE_EXEC_PRESERVE_MODE: Symbol = enum_type(
    "ExecPreserveMode",
    &[
        enum_value("no"),
        enum_value("yes"),
        enum_value("restart"),
        enum_value("on_success"),
    ],
);

pub const TYPE_EXEC_KEYRING_MODE: Symbol = enum_type(
    "ExecKeyringMode",
    &[
        enum_value("inherit"),
        enum_value("private"),
        enum_value("shared"),
    ],
);

pub const TYPE_MEMORY_THP: Symbol = enum_type(
    "MemoryTHP",
    &[
        enum_value("inherit"),
        enum_value("disable"),
        enum_value("madvise"),
        enum_value("system"),
    ],
);

pub const TYPE_PROTECT_PROC: Symbol = enum_type(
    "ProtectProc",
    &[
        enum_value("default"),
        enum_value("noaccess"),
        enum_value("invisible"),
        enum_value("ptraceable"),
    ],
);

pub const TYPE_PROC_SUBSET: Symbol =
    enum_type("ProcSubset", &[enum_value("all"), enum_value("pid")]);

pub const TYPE_PROTECT_SYSTEM: Symbol = enum_type(
    "ProtectSystem",
    &[
        enum_value("no"),
        enum_value("yes"),
        enum_value("full"),
        enum_value("strict"),
    ],
);

pub const TYPE_PROTECT_HOME: Symbol = enum_type(
    "ProtectHome",
    &[
        enum_value("no"),
        enum_value("yes"),
        enum_value("read_only"),
        enum_value("tmpfs"),
    ],
);

pub const TYPE_PRIVATE_TMP: Symbol = enum_type(
    "PrivateTmp",
    &[
        enum_value("no"),
        enum_value("connected"),
        enum_value("disconnected"),
    ],
);

pub const TYPE_PRIVATE_USERS: Symbol = enum_type(
    "PrivateUsers",
    &[
        enum_value("no"),
        enum_value("self"),
        enum_value("identity"),
        enum_value("full"),
        enum_value("managed"),
    ],
);

pub const TYPE_PROTECT_HOSTNAME: Symbol = enum_type(
    "ProtectHostname",
    &[enum_value("no"), enum_value("yes"), enum_value("private")],
);

pub const TYPE_PROTECT_CONTROL_GROUPS: Symbol = enum_type(
    "ProtectControlGroups",
    &[
        enum_value("no"),
        enum_value("yes"),
        enum_value("private"),
        enum_value("strict"),
    ],
);

pub const TYPE_PRIVATE_PI_DS: Symbol =
    enum_type("PrivatePIDs", &[enum_value("no"), enum_value("yes")]);

pub const TYPE_C_GROUP_DEVICE_POLICY: Symbol = enum_type(
    "CGroupDevicePolicy",
    &[
        enum_value("auto"),
        enum_value("closed"),
        enum_value("strict"),
    ],
);

pub const TYPE_MANAGED_OOM_PREFERENCE: Symbol = enum_type(
    "ManagedOOMPreference",
    &[enum_value("none"), enum_value("avoid"), enum_value("omit")],
);

pub const TYPE_COLLECT_MODE: Symbol = enum_type(
    "CollectMode",
    &[enum_value("inactive"), enum_value("inactive_or_failed")],
);

pub const TYPE_JOB_MODE: Symbol = enum_type(
    "JobMode",
    &[
        enum_value("fail"),
        enum_value("lenient"),
        enum_value("replace"),
        enum_value("replace_irreversibly"),
        enum_value("isolate"),
        enum_value("flush"),
        enum_value("ignore_dependencies"),
        enum_value("ignore_requirements"),
        enum_value("triggering"),
        enum_value("restart_dependencies"),
    ],
);

pub const TYPE_C_GROUP_CONTROLLER: Symbol = enum_type(
    "CGroupController",
    &[
        enum_value("cpu"),
        enum_value("cpuacct"),
        enum_value("cpuset"),
        enum_value("io"),
        enum_value("blkio"),
        enum_value("memory"),
        enum_value("devices"),
        enum_value("pids"),
        enum_value("bpf_firewall"),
        enum_value("bpf_devices"),
        enum_value("bpf_foreign"),
        enum_value("bpf_socket_bind"),
        enum_value("bpf_restrict_network_interfaces"),
        enum_value("bpf_bind_network_interface"),
    ],
);

pub const TYPE_PRIVATE_BPF: Symbol =
    enum_type("PrivateBPF", &[enum_value("no"), enum_value("yes")]);

pub const TYPE_CPU_SCHEDULING_POLICY: Symbol = enum_type(
    "CPUSchedulingPolicy",
    &[
        enum_value("other"),
        enum_value("batch"),
        enum_value("idle"),
        enum_value("fifo"),
        enum_value("ext"),
        enum_value("rr"),
    ],
);

pub const TYPE_IO_SCHEDULING_CLASS: Symbol = enum_type(
    "IOSchedulingClass",
    &[
        enum_value("none"),
        enum_value("realtime"),
        enum_value("best_effort"),
        enum_value("idle"),
    ],
);

pub const TYPE_NUMA_POLICY: Symbol = enum_type(
    "NUMAPolicy",
    &[
        enum_value("default"),
        enum_value("preferred"),
        enum_value("bind"),
        enum_value("interleave"),
        enum_value("local"),
        enum_value("preferred_many"),
        enum_value("weighted_interleave"),
    ],
);

pub const TYPE_MOUNT_PROPAGATION_FLAG: Symbol = enum_type(
    "MountPropagationFlag",
    &[
        enum_value("shared"),
        enum_value("slave"),
        enum_value("private"),
    ],
);

pub const TYPE_C_GROUP_TASKS_MAX: Symbol = struct_type(
    "CGroupTasksMax",
    &[
        comment("The maximum amount of tasks"),
        field("value", INT, 0),
        comment("The scaling factor"),
        field("scale", INT, 0),
    ],
);

pub const TYPE_C_GROUP_IO_DEVICE_WEIGHT: Symbol = struct_type(
    "CGroupIODeviceWeight",
    &[
        comment("The device path"),
        field("path", STRING, 0),
        comment("The device IO weight"),
        field("weight", INT, 0),
    ],
);

pub const TYPE_C_GROUP_IO_DEVICE_LIMIT: Symbol = struct_type(
    "CGroupIODeviceLimit",
    &[
        comment("The device path"),
        field("path", STRING, 0),
        comment("The device IO limit"),
        field("limit", INT, 0),
    ],
);

pub const TYPE_C_GROUP_IO_DEVICE_LATENCY: Symbol = struct_type(
    "CGroupIODeviceLatency",
    &[
        comment("The device path"),
        field("path", STRING, 0),
        comment("The device target latency"),
        field("targetUSec", INT, NULLABLE),
    ],
);

pub const TYPE_C_GROUP_ADDRESS_PREFIX: Symbol = struct_type(
    "CGroupAddressPrefix",
    &[
        comment("The address family"),
        field("family", INT, 0),
        comment("The address"),
        field("address", INT, ARRAY),
        comment("The address prefix length"),
        field("prefixLength", INT, 0),
    ],
);

pub const TYPE_C_GROUP_SOCKET_BIND: Symbol = struct_type(
    "CGroupSocketBind",
    &[
        comment("The address family"),
        field("family", INT, 0),
        comment("The address protocol"),
        field("protocol", STRING, 0),
        comment("The number of ports"),
        field("numberOfPorts", INT, 0),
        comment("The minimum port"),
        field("minimumPort", INT, 0),
    ],
);

pub const TYPE_C_GROUP_RESTRICT_NETWORK_INTERFACES: Symbol = struct_type(
    "CGroupRestrictNetworkInterfaces",
    &[
        comment("Whether this is an allow list"),
        field("isAllowList", BOOL, 0),
        comment("The list of interfaces"),
        field("interfaces", STRING, ARRAY),
    ],
);

pub const TYPE_C_GROUP_NFT_SET: Symbol = struct_type(
    "CGroupNFTSet",
    &[
        comment("The source of this NFT set"),
        field("source", STRING, 0),
        comment("The NFT protocol for this NFT set"),
        field("protocol", STRING, 0),
        comment("The NFT table associated with this NFT set"),
        field("table", STRING, 0),
        comment("The name of the NFT set"),
        field("set", STRING, 0),
    ],
);

pub const TYPE_C_GROUP_BPF_PROGRAM: Symbol = struct_type(
    "CGroupBPFProgram",
    &[
        comment("The BPF program attach type"),
        field("attachType", STRING, 0),
        comment("The path to the BPF program"),
        field("path", STRING, 0),
    ],
);

pub const TYPE_C_GROUP_DEVICE_ALLOW: Symbol = struct_type(
    "CGroupDeviceAllow",
    &[
        comment("The device path"),
        field("path", STRING, 0),
        comment("The device permissions"),
        field("permissions", STRING, 0),
    ],
);

pub const TYPE_CPU_SET_PARTITION: Symbol = enum_type(
    "CPUSetPartition",
    &[
        enum_value("member"),
        enum_value("root"),
        enum_value("isolated"),
    ],
);

pub const TYPE_C_GROUP_CONTEXT: Symbol = struct_type(
    "CGroupContext",
    &[
        comment("Slice of the CGroup"),
        field("Slice", STRING, NULLABLE),
        comment(man!("systemd.resource-control.html#CPUWeight=weight")),
        field("CPUWeight", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#CPUWeight=weight")),
        field("StartupCPUWeight", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#CPUQuota=")),
        field("CPUQuotaPerSecUSec", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#CPUQuotaPeriodSec=")),
        field("CPUQuotaPeriodUSec", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#AllowedCPUs=")),
        field("AllowedCPUs", INT, ARRAY | NULLABLE),
        comment(man!("systemd.resource-control.html#AllowedCPUs=")),
        field("StartupAllowedCPUs", INT, ARRAY | NULLABLE),
        comment(man!("systemd.resource-control.html#CPUSetPartition=")),
        field_by_type("CPUSetPartition", "CPUSetPartition", NULLABLE),
        comment(man!("systemd.resource-control.html#MemoryAccounting=")),
        field("MemoryAccounting", BOOL, 0),
        comment(man!(
            "systemd.resource-control.html#MemoryMin=bytes,%20MemoryLow=bytes"
        )),
        field("MemoryMin", INT, NULLABLE),
        comment(man!(
            "systemd.resource-control.html#MemoryMin=bytes,%20MemoryLow=bytes"
        )),
        field("MemoryLow", INT, NULLABLE),
        comment(man!(
            "systemd.resource-control.html#MemoryMin=bytes,%20MemoryLow=bytes"
        )),
        field("StartupMemoryLow", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#MemoryHigh=bytes")),
        field("MemoryHigh", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#MemoryHigh=bytes")),
        field("StartupMemoryHigh", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#MemoryMax=bytes")),
        field("MemoryMax", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#MemoryMax=bytes")),
        field("StartupMemoryMax", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#MemorySwapMax=bytes")),
        field("MemorySwapMax", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#MemorySwapMax=bytes")),
        field("StartupMemorySwapMax", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#MemoryZSwapMax=bytes")),
        field("MemoryZSwapMax", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#MemoryZSwapMax=bytes")),
        field("StartupMemoryZSwapMax", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#MemoryZSwapWriteback=")),
        field("MemoryZSwapWriteback", BOOL, 0),
        comment(man!("systemd.resource-control.html#AllowedMemoryNodes=")),
        field("AllowedMemoryNodes", INT, ARRAY | NULLABLE),
        comment(man!("systemd.resource-control.html#AllowedMemoryNodes=")),
        field("StartupAllowedMemoryNodes", INT, ARRAY | NULLABLE),
        comment(man!("systemd.resource-control.html#TasksAccounting=")),
        field("TasksAccounting", BOOL, 0),
        comment(man!("systemd.resource-control.html#TasksMax=N")),
        field_by_type("TasksMax", "CGroupTasksMax", NULLABLE),
        comment(man!("systemd.resource-control.html#IOAccounting=")),
        field("IOAccounting", BOOL, 0),
        comment(man!("systemd.resource-control.html#IOWeight=weight")),
        field("IOWeight", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#IOWeight=weight")),
        field("StartupIOWeight", INT, NULLABLE),
        comment(man!(
            "systemd.resource-control.html#IODeviceWeight=device%20weight"
        )),
        field_by_type("IODeviceWeight", "CGroupIODeviceWeight", ARRAY | NULLABLE),
        comment(man!(
            "systemd.resource-control.html#IOReadBandwidthMax=device%20bytes"
        )),
        field_by_type(
            "IOReadBandwidthMax",
            "CGroupIODeviceLimit",
            ARRAY | NULLABLE,
        ),
        comment(man!(
            "systemd.resource-control.html#IOReadBandwidthMax=device%20bytes"
        )),
        field_by_type(
            "IOWriteBandwidthMax",
            "CGroupIODeviceLimit",
            ARRAY | NULLABLE,
        ),
        comment(man!(
            "systemd.resource-control.html#IOReadIOPSMax=device%20IOPS"
        )),
        field_by_type("IOReadIOPSMax", "CGroupIODeviceLimit", ARRAY | NULLABLE),
        comment(man!(
            "systemd.resource-control.html#IOReadIOPSMax=device%20IOPS"
        )),
        field_by_type("IOWriteIOPSMax", "CGroupIODeviceLimit", ARRAY | NULLABLE),
        comment(man!(
            "systemd.resource-control.html#IODeviceLatencyTargetSec=device%20target"
        )),
        field_by_type(
            "IODeviceLatencyTargetUSec",
            "CGroupIODeviceLatency",
            ARRAY | NULLABLE,
        ),
        comment(man!("systemd.resource-control.html#IPAccounting=")),
        field("IPAccounting", BOOL, 0),
        comment(man!(
            "systemd.resource-control.html#IPAddressAllow=ADDRESS%5B/PREFIXLENGTH%5D%E2%80%A6"
        )),
        field_by_type("IPAddressAllow", "CGroupAddressPrefix", ARRAY | NULLABLE),
        comment(man!(
            "systemd.resource-control.html#IPAddressAllow=ADDRESS%5B/PREFIXLENGTH%5D%E2%80%A6"
        )),
        field_by_type("IPAddressDeny", "CGroupAddressPrefix", ARRAY | NULLABLE),
        comment(man!(
            "systemd.resource-control.html#SocketBindAllow=bind-rule"
        )),
        field_by_type("SocketBindAllow", "CGroupSocketBind", ARRAY | NULLABLE),
        comment(man!(
            "systemd.resource-control.html#SocketBindAllow=bind-rule"
        )),
        field_by_type("SocketBindDeny", "CGroupSocketBind", ARRAY | NULLABLE),
        comment(man!(
            "systemd.resource-control.html#RestrictNetworkInterfaces="
        )),
        field_by_type(
            "RestrictNetworkInterfaces",
            "CGroupRestrictNetworkInterfaces",
            NULLABLE,
        ),
        comment(man!("systemd.resource-control.html#BindNetworkInterface=")),
        field("BindNetworkInterface", STRING, NULLABLE),
        comment(man!(
            "systemd.resource-control.html#NFTSet=family:table:set"
        )),
        field_by_type("NFTSet", "CGroupNFTSet", ARRAY | NULLABLE),
        comment(man!(
            "systemd.resource-control.html#IPIngressFilterPath=BPF_FS_PROGRAM_PATH"
        )),
        field("IPIngressFilterPath", STRING, ARRAY | NULLABLE),
        comment(man!(
            "systemd.resource-control.html#IPIngressFilterPath=BPF_FS_PROGRAM_PATH"
        )),
        field("IPEgressFilterPath", STRING, ARRAY | NULLABLE),
        comment(man!(
            "systemd.resource-control.html#BPFProgram=type:program-path"
        )),
        field_by_type("BPFProgram", "CGroupBPFProgram", ARRAY | NULLABLE),
        comment(man!("systemd.resource-control.html#DeviceAllow=")),
        field_by_type("DeviceAllow", "CGroupDeviceAllow", ARRAY | NULLABLE),
        comment(man!(
            "systemd.resource-control.html#DevicePolicy=auto%7Cclosed%7Cstrict"
        )),
        field_by_type("DevicePolicy", "CGroupDevicePolicy", 0),
        comment(man!("systemd.resource-control.html#Delegate=")),
        field("Delegate", BOOL, 0),
        comment(man!("systemd.resource-control.html#DelegateSubgroup=")),
        field("DelegateSubgroup", STRING, NULLABLE),
        comment(man!("systemd.resource-control.html#DisableControllers=")),
        field_by_type("DelegateControllers", "CGroupController", ARRAY | NULLABLE),
        comment(man!("systemd.resource-control.html#DisableControllers=")),
        field_by_type("DisableControllers", "CGroupController", ARRAY | NULLABLE),
        comment(man!(
            "systemd.resource-control.html#ManagedOOMSwap=auto%7Ckill"
        )),
        field_by_type("ManagedOOMSwap", "ManagedOOMMode", 0),
        comment(man!(
            "systemd.resource-control.html#ManagedOOMSwap=auto%7Ckill"
        )),
        field_by_type("ManagedOOMMemoryPressure", "ManagedOOMMode", 0),
        comment(man!(
            "systemd.resource-control.html#ManagedOOMMemoryPressureLimit="
        )),
        field("ManagedOOMMemoryPressureLimit", INT, NULLABLE),
        comment(man!(
            "systemd.resource-control.html#ManagedOOMMemoryPressureDurationSec="
        )),
        field("ManagedOOMMemoryPressureDurationUSec", INT, NULLABLE),
        comment(man!(
            "systemd.resource-control.html#ManagedOOMPreference=none%7Cavoid%7Comit"
        )),
        field_by_type("ManagedOOMPreference", "ManagedOOMPreference", 0),
        comment(man!("systemd.resource-control.html#OOMRules=")),
        field("OOMRules", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.resource-control.html#MemoryPressureWatch=")),
        field_by_type("MemoryPressureWatch", "CGroupPressureWatch", 0),
        comment(man!(
            "systemd.resource-control.html#MemoryPressureThresholdSec="
        )),
        field("MemoryPressureThresholdUSec", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#CPUPressureWatch=")),
        field_by_type("CPUPressureWatch", "CGroupPressureWatch", 0),
        comment(man!(
            "systemd.resource-control.html#CPUPressureThresholdSec="
        )),
        field("CPUPressureThresholdUSec", INT, NULLABLE),
        comment(man!("systemd.resource-control.html#IOPressureWatch=")),
        field_by_type("IOPressureWatch", "CGroupPressureWatch", 0),
        comment(man!(
            "systemd.resource-control.html#IOPressureThresholdSec="
        )),
        field("IOPressureThresholdUSec", INT, NULLABLE),
        comment(
            "Reflects whether to forward coredumps for processes that crash within this cgroup",
        ),
        field("CoredumpReceive", BOOL, 0),
    ],
);

pub const TYPE_WORKING_DIRECTORY: Symbol = struct_type(
    "WorkingDirectory",
    &[
        comment("The path to the working directory. Mutually exclusive with 'home'"),
        field("path", STRING, NULLABLE),
        comment(
            "If true, use the configured user's home directory as the working directory. Mutually exclusive with 'path'",
        ),
        field("home", BOOL, NULLABLE),
        comment("Whether the path to the working directory is allowed to not exist"),
        field("missingOK", BOOL, NULLABLE),
    ],
);

pub const TYPE_PARTITION_MOUNT_OPTIONS: Symbol = struct_type(
    "PartitionMountOptions",
    &[
        comment("The partition designator to which the options apply"),
        field("partitionDesignator", STRING, 0),
        comment("The mount options for this partition"),
        field("options", STRING, 0),
    ],
);

pub const TYPE_BIND_PATH: Symbol = struct_type(
    "BindPath",
    &[
        comment("The mount source path"),
        field("source", STRING, 0),
        comment("The mount destination path"),
        field("destination", STRING, 0),
        comment("Whether a missing source path should be ignored"),
        field("ignoreEnoent", BOOL, 0),
        comment("Mount options"),
        field("options", STRING, ARRAY),
    ],
);

pub const TYPE_MOUNT_IMAGE: Symbol = struct_type(
    "MountImage",
    &[
        comment("The path to the image to mount"),
        field("source", STRING, 0),
        comment("The destination path where to mount the image"),
        field("destination", STRING, 0),
        comment("Whether failure to find the image is considered fatal"),
        field("ignoreEnoent", BOOL, 0),
        comment("The mount options to use for the partitions of the image"),
        field_by_type("mountOptions", "PartitionMountOptions", ARRAY | NULLABLE),
    ],
);

pub const TYPE_EXTENSION_IMAGE: Symbol = struct_type(
    "ExtensionImage",
    &[
        comment("The path to the extension image"),
        field("source", STRING, 0),
        comment("Whether failure to find the extension image is considered fatal"),
        field("ignoreEnoent", BOOL, 0),
        comment("The mount options to use for the partitions of the extension image"),
        field_by_type("mountOptions", "PartitionMountOptions", ARRAY | NULLABLE),
    ],
);

pub const TYPE_SE_LINUX_CONTEXT: Symbol = struct_type(
    "SELinuxContext",
    &[
        comment("Whether failure to set the SELinux context is ignored"),
        field("ignore", BOOL, 0),
        comment("The SELinux context"),
        field("context", STRING, 0),
    ],
);

pub const TYPE_APP_ARMOR_PROFILE: Symbol = struct_type(
    "AppArmorProfile",
    &[
        comment("Whether failure to configure the apparmor profile will be ignored"),
        field("ignore", BOOL, 0),
        comment("The AppArmor profile"),
        field("profile", STRING, 0),
    ],
);

pub const TYPE_SMACK_PROCESS_LABEL: Symbol = struct_type(
    "SmackProcessLabel",
    &[
        comment("Whether failure to configure the smack process label will be ignored"),
        field("ignore", BOOL, 0),
        comment("The smack process label"),
        field("label", STRING, 0),
    ],
);

pub const TYPE_CPU_AFFINITY: Symbol = struct_type(
    "CPUAffinity",
    &[
        comment("CPU affinity of the executed processes"),
        field("affinity", INT, ARRAY),
        comment("CPU affinity from NUMA"),
        field("fromNUMA", BOOL, 0),
    ],
);

pub const TYPE_EXEC_DIRECTORY_QUOTA: Symbol = struct_type(
    "ExecDirectoryQuota",
    &[
        comment("Whether the quota is accounted"),
        field("accounting", BOOL, 0),
        comment("Whether the quota is enforced"),
        field("enforce", BOOL, 0),
        comment("The absolute quota in bytes"),
        field("quotaAbsolute", INT, 0),
        comment("The scaling factor for the quota"),
        field("quotaScale", INT, 0),
    ],
);

pub const TYPE_EXEC_DIRECTORY_PATH: Symbol = struct_type(
    "ExecDirectoryPath",
    &[
        comment("The path to the directory"),
        field("path", STRING, 0),
        comment("A list of symlinks pointing to the directory"),
        field("symlinks", STRING, ARRAY | NULLABLE),
    ],
);

pub const TYPE_EXEC_DIRECTORY: Symbol = struct_type(
    "ExecDirectory",
    &[
        comment("Exec directory paths"),
        field_by_type("paths", "ExecDirectoryPath", ARRAY),
        comment("The access mode of the directory"),
        field("mode", INT, 0),
        comment("The quota for the directory"),
        field_by_type("quota", "ExecDirectoryQuota", 0),
    ],
);

pub const TYPE_TEMPORARY_FILESYSTEM: Symbol = struct_type(
    "TemporaryFilesystem",
    &[
        comment("The destination path where the temporary filesystem should be mounted"),
        field("path", STRING, 0),
        comment("The mount options for the temporary filesystem"),
        field("options", STRING, NULLABLE),
    ],
);

pub const TYPE_ADDRESS_FAMILY_LIST: Symbol = struct_type(
    "AddressFamilyList",
    &[
        comment("Whether the list of address families is an allow list"),
        field("isAllowList", BOOL, 0),
        comment("The list of address families"),
        field("addressFamilies", STRING, ARRAY),
    ],
);

pub const TYPE_FILESYSTEM_LIST: Symbol = struct_type(
    "FilesystemList",
    &[
        comment("Whether the list of filesystems is an allow list"),
        field("isAllowList", BOOL, 0),
        comment("The list of filesystems"),
        field("filesystems", STRING, ARRAY),
    ],
);

pub const TYPE_SYSTEM_CALL_LIST: Symbol = struct_type(
    "SystemCallList",
    &[
        comment("Whether the list of system calls is an allow list"),
        field("isAllowList", BOOL, 0),
        comment("The list of system calls"),
        field("systemCalls", STRING, ARRAY),
    ],
);

pub const TYPE_ENVIRONMENT_FILE: Symbol = struct_type(
    "EnvironmentFile",
    &[
        comment("The path to the environment file"),
        field("path", STRING, 0),
        comment("Whether failure to read the environment file is fatal or not"),
        field("graceful", BOOL, 0),
    ],
);

pub const TYPE_LOG_FILTER_PATTERN: Symbol = struct_type(
    "LogFilterPattern",
    &[
        comment("Whether this pattern is an allow pattern"),
        field("isAllowList", BOOL, 0),
        comment("The filtering pattern"),
        field("pattern", STRING, 0),
    ],
);

pub const TYPE_LOAD_CREDENTIAL: Symbol = struct_type(
    "LoadCredential",
    &[
        comment("The credential ID"),
        field("id", STRING, 0),
        comment("The credential path"),
        field("path", STRING, 0),
    ],
);

pub const TYPE_IMPORT_CREDENTIAL: Symbol = struct_type(
    "ImportCredential",
    &[
        comment("The glob pattern to find credentials"),
        field("glob", STRING, 0),
        comment("The rename pattern to which matching credentials should be renamed"),
        field("rename", STRING, NULLABLE),
    ],
);

pub const TYPE_SET_CREDENTIAL: Symbol = struct_type(
    "SetCredential",
    &[
        comment("The credential ID"),
        field("id", STRING, 0),
        comment("The credential value encoded in base64"),
        field("value", STRING, 0),
    ],
);

pub const TYPE_EXEC_CONTEXT: Symbol = struct_type(
    "ExecContext",
    &[
        comment(man_without_slashes!("systemd.exec.html#ExecSearchPath=")),
        field("ExecSearchPath", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#WorkingDirectory=")),
        field_by_type("WorkingDirectory", "WorkingDirectory", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RootDirectory=")),
        field("RootDirectory", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RootImage=")),
        field("RootImage", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RootMStack=")),
        field("RootMStack", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RootImageOptions=")),
        field_by_type(
            "RootImageOptions",
            "PartitionMountOptions",
            ARRAY | NULLABLE,
        ),
        comment(man_without_slashes!("systemd.exec.html#RootEphemeral=")),
        field("RootEphemeral", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RootHash=")),
        field("RootHash", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RootHash=")),
        field("RootHashPath", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RootHashSignature=")),
        field("RootHashSignature", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RootHashSignature=")),
        field("RootHashSignaturePath", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RootVerity=")),
        field("RootVerity", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RootImagePolicy=")),
        field("RootImagePolicy", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RootImagePolicy=")),
        field("MountImagePolicy", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RootImagePolicy=")),
        field("ExtensionImagePolicy", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#MountAPIVFS=")),
        field("MountAPIVFS", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#BindLogSockets=")),
        field("BindLogSockets", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ProtectProc=")),
        field_by_type("ProtectProc", "ProtectProc", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ProcSubset=")),
        field_by_type("ProcSubset", "ProcSubset", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#BindPaths=")),
        field_by_type("BindPaths", "BindPath", ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#BindPaths=")),
        field_by_type("BindReadOnlyPaths", "BindPath", ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#MountImages=")),
        field_by_type("MountImages", "MountImage", ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ExtensionImages=")),
        field_by_type("ExtensionImages", "ExtensionImage", ARRAY | NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#ExtensionDirectories="
        )),
        field("ExtensionDirectories", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#User=")),
        field("User", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#User=")),
        field("Group", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#DynamicUser=")),
        field("DynamicUser", BOOL, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#SupplementaryGroups="
        )),
        field("SupplementaryGroups", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#SetLoginEnvironment="
        )),
        field("SetLoginEnvironment", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#PAMName=")),
        field("PAMName", STRING, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#CapabilityBoundingSet="
        )),
        field("CapabilityBoundingSet", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#AmbientCapabilities="
        )),
        field("AmbientCapabilities", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#NoNewPrivileges=")),
        field("NoNewPrivileges", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#SecureBits=")),
        field("SecureBits", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#SELinuxContext=")),
        field_by_type("SELinuxContext", "SELinuxContext", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#AppArmorProfile=")),
        field_by_type("AppArmorProfile", "AppArmorProfile", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#SmackProcessLabel=")),
        field_by_type("SmackProcessLabel", "SmackProcessLabel", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#LimitCPU=")),
        field_by_type("Limits", "ResourceLimitTable", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#UMask=")),
        field("UMask", INT, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#CoredumpFilter=")),
        field("CoredumpFilter", INT, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#KeyringMode=")),
        field_by_type("KeyringMode", "ExecKeyringMode", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#OOMScoreAdjust=")),
        field("OOMScoreAdjust", INT, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#TimerSlackNSec=")),
        field("TimerSlackNSec", INT, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#Personality=")),
        field("Personality", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#IgnoreSIGPIPE=")),
        field("IgnoreSIGPIPE", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#Nice=")),
        field("Nice", INT, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#CPUSchedulingPolicy="
        )),
        field_by_type("CPUSchedulingPolicy", "CPUSchedulingPolicy", NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#CPUSchedulingPriority="
        )),
        field("CPUSchedulingPriority", INT, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#CPUSchedulingResetOnFork="
        )),
        field("CPUSchedulingResetOnFork", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#CPUAffinity=")),
        field_by_type("CPUAffinity", "CPUAffinity", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#NUMAPolicy=")),
        field_by_type("NUMAPolicy", "NUMAPolicy", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#NUMAMask=")),
        field("NUMAMask", INT, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#IOSchedulingClass=")),
        field_by_type("IOSchedulingClass", "IOSchedulingClass", NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#IOSchedulingPriority="
        )),
        field("IOSchedulingPriority", INT, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#MemoryKSM=")),
        field("MemoryKSM", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#MemoryTHP=")),
        field_by_type("MemoryTHP", "MemoryTHP", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ProtectSystem=")),
        field_by_type("ProtectSystem", "ProtectSystem", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ProtectHome=")),
        field_by_type("ProtectHome", "ProtectHome", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RuntimeDirectory=")),
        field_by_type("RuntimeDirectory", "ExecDirectory", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RuntimeDirectory=")),
        field_by_type("StateDirectory", "ExecDirectory", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RuntimeDirectory=")),
        field_by_type("CacheDirectory", "ExecDirectory", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RuntimeDirectory=")),
        field_by_type("LogsDirectory", "ExecDirectory", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RuntimeDirectory=")),
        field_by_type("ConfigurationDirectory", "ExecDirectory", NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#RuntimeDirectoryPreserve="
        )),
        field_by_type("RuntimeDirectoryPreserve", "ExecPreserveMode", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#TimeoutCleanSec=")),
        field("TimeoutCleanUSec", INT, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ReadWritePaths=")),
        field("ReadWritePaths", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ReadWritePaths=")),
        field("ReadOnlyPaths", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ReadWritePaths=")),
        field("InaccessiblePaths", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ReadWritePaths=")),
        field("ExecPaths", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ReadWritePaths=")),
        field("NoExecPaths", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#TemporaryFileSystem="
        )),
        field_by_type(
            "TemporaryFileSystem",
            "TemporaryFilesystem",
            ARRAY | NULLABLE,
        ),
        comment(man_without_slashes!("systemd.exec.html#PrivateTmp=")),
        field_by_type("PrivateTmp", "PrivateTmp", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#PrivateDevices=")),
        field("PrivateDevices", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#PrivateNetwork=")),
        field("PrivateNetwork", STRING, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#NetworkNamespacePath="
        )),
        field("NetworkNamespacePath", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#PrivateIPC=")),
        field("PrivateIPC", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#IPCNamespacePath=")),
        field("IPCNamespacePath", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#PrivatePIDs=")),
        field_by_type("PrivatePIDs", "PrivatePIDs", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#PrivateUsers=")),
        field_by_type("PrivateUsers", "PrivateUsers", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#UserNamespacePath=")),
        field("UserNamespacePath", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ProtectHostname=")),
        field_by_type("ProtectHostname", "ProtectHostname", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ProtectClock=")),
        field("ProtectClock", STRING, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#ProtectKernelTunables="
        )),
        field("ProtectKernelTunables", STRING, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#ProtectKernelModules="
        )),
        field("ProtectKernelModules", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#ProtectKernelLogs=")),
        field("ProtectKernelLogs", STRING, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#ProtectControlGroups="
        )),
        field_by_type("ProtectControlGroups", "ProtectControlGroups", NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#RestrictAddressFamilies="
        )),
        field_by_type("RestrictAddressFamilies", "AddressFamilyList", NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#RestrictFileSystems="
        )),
        field_by_type("RestrictFilesystems", "FilesystemList", NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#RestrictNamespaces="
        )),
        field("RestrictNamespaces", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#DelegateNamespaces="
        )),
        field("DelegateNamespaces", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#PrivatePBF=")),
        field_by_type("PrivatePBF", "PrivateBPF", NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#BPFDelegateCommands="
        )),
        field("BPFDelegateCommands", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#BPFDelegateMaps=")),
        field("BPFDelegateMaps", STRING, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#BPFDelegatePrograms="
        )),
        field("BPFDelegatePrograms", STRING, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#BPFDelegateAttachments="
        )),
        field("BPFDelegateAttachments", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#LockPersonality=")),
        field("LockPersonality", BOOL, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#MemoryDenyWriteExecute="
        )),
        field("MemoryDenyWriteExecute", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RestrictRealtime=")),
        field("RestrictRealtime", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#RestrictSUIDSGID=")),
        field("RestrictSUIDSGID", BOOL, NULLABLE),
        comment(
            "Whether to remove all System V and POSIX IPC objects owned by the user and group this unit runs under",
        ),
        field("RemoveIPC", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#PrivateMounts=")),
        field("PrivateMounts", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#MountFlags=")),
        field_by_type("MountFlags", "MountPropagationFlag", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#SystemCallFilter=")),
        field_by_type("SystemCallFilter", "SystemCallList", NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#SystemCallErrorNumber="
        )),
        field("SystemCallErrorNumber", STRING, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#SystemCallArchitectures="
        )),
        field("SystemCallArchitectures", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#SystemCallLog=")),
        field_by_type("SystemCallLog", "SystemCallList", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#Environment=")),
        field("Environment", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#EnvironmentFile=")),
        field_by_type("EnvironmentFiles", "EnvironmentFile", ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#PassEnvironment=")),
        field("PassEnvironment", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#UnsetEnvironment=")),
        field("UnsetEnvironment", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#StandardInput=")),
        field_by_type("StandardInput", "ExecInputType", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#StandardOutput=")),
        field_by_type("StandardOutput", "ExecOutputType", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#StandardError=")),
        field_by_type("StandardError", "ExecOutputType", NULLABLE),
        comment("The file descriptor name to connect standard input to"),
        field("StandardInputFileDescriptorName", STRING, NULLABLE),
        comment("The file descriptor name to connect standard output to"),
        field("StandardOutputFileDescriptorName", STRING, NULLABLE),
        comment("The file descriptor name to connect standard error to"),
        field("StandardErrorFileDescriptorName", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#StandardInputText=")),
        field("StandardInputData", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#LogLevelMax=")),
        field("LogLevelMax", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#LogExtraFields=")),
        field("LogExtraFields", STRING, ARRAY | NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#LogRateLimitIntervalSec="
        )),
        field_by_type("LogRateLimit", "RateLimit", NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#LogFilterPatterns=")),
        field_by_type("LogFilterPatterns", "LogFilterPattern", ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#LogNamespace=")),
        field("LogNamespace", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#SyslogIdentifier=")),
        field("SyslogIdentifier", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#SyslogFacility=")),
        field("SyslogFacility", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#SyslogLevel=")),
        field("SyslogLevel", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#SyslogLevelPrefix=")),
        field("SyslogLevelPrefix", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#TTYPath=")),
        field("TTYPath", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#TTYReset=")),
        field("TTYReset", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#TTYVHangup=")),
        field("TTYVHangup", BOOL, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#TTYRows=")),
        field("TTYRows", INT, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#TTYRows=")),
        field("TTYColumns", INT, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#TTYVTDisallocate=")),
        field("TTYVTDisallocate", BOOL, NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#LoadCredential=ID:PATH"
        )),
        field_by_type("LoadCredential", "LoadCredential", ARRAY | NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#LoadCredential=ID:PATH"
        )),
        field_by_type(
            "LoadCredentialEncrypted",
            "LoadCredential",
            ARRAY | NULLABLE,
        ),
        comment(man_without_slashes!(
            "systemd.exec.html#ImportCredential=GLOB"
        )),
        field_by_type("ImportCredential", "ImportCredential", ARRAY | NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#SetCredential=ID:VALUE"
        )),
        field_by_type("SetCredential", "SetCredential", ARRAY | NULLABLE),
        comment(man_without_slashes!(
            "systemd.exec.html#SetCredential=ID:VALUE"
        )),
        field_by_type("SetCredentialEncrypted", "SetCredential", ARRAY | NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#UtmpIdentifier=")),
        field("UtmpIdentifier", STRING, NULLABLE),
        comment(man_without_slashes!("systemd.exec.html#UtmpMode=")),
        field_by_type("UtmpMode", "ExecUtmpMode", NULLABLE),
    ],
);

pub const TYPE_KILL_MODE: Symbol = enum_type(
    "KillMode",
    &[
        enum_value("control_group"),
        enum_value("process"),
        enum_value("mixed"),
        enum_value("none"),
    ],
);

pub const TYPE_KILL_CONTEXT: Symbol = struct_type(
    "KillContext",
    &[
        comment(man!("systemd.kill.html#KillMode=")),
        field_by_type("KillMode", "KillMode", NULLABLE),
        comment(man!("systemd.kill.html#KillSignal=")),
        field("KillSignal", STRING, NULLABLE),
        comment(man!("systemd.kill.html#RestartKillSignal=")),
        field("RestartKillSignal", STRING, NULLABLE),
        comment(man!("systemd.kill.html#SendSIGHUP=")),
        field("SendSIGHUP", BOOL, NULLABLE),
        comment(man!("systemd.kill.html#SendSIGKILL=")),
        field("SendSIGKILL", BOOL, NULLABLE),
        comment(man!("systemd.kill.html#FinalKillSignal=")),
        field("FinalKillSignal", STRING, NULLABLE),
        comment(man!("systemd.kill.html#WatchdogSignal=")),
        field("WatchdogSignal", STRING, NULLABLE),
    ],
);

pub const TYPE_AUTOMOUNT_CONTEXT: Symbol = struct_type(
    "AutomountContext",
    &[
        comment(man!("systemd.automount.html#Where=")),
        field("Where", STRING, NULLABLE),
        comment(man!("systemd.automount.html#ExtraOptions=")),
        field("ExtraOptions", STRING, NULLABLE),
        comment(man!("systemd.automount.html#DirectoryMode=")),
        field("DirectoryMode", INT, NULLABLE),
        comment(man!("systemd.automount.html#TimeoutIdleSec=")),
        field("TimeoutIdleUSec", INT, NULLABLE),
    ],
);

pub const TYPE_MOUNT_CONTEXT: Symbol = struct_type(
    "MountContext",
    &[
        comment(man!("systemd.mount.html#What=")),
        field("What", STRING, NULLABLE),
        comment(man!("systemd.mount.html#Where=")),
        field("Where", STRING, NULLABLE),
        comment(man!("systemd.mount.html#Type=")),
        field("Type", STRING, NULLABLE),
        comment(man!("systemd.mount.html#Options=")),
        field("Options", STRING, NULLABLE),
        comment(man!("systemd.mount.html#SloppyOptions=")),
        field("SloppyOptions", BOOL, NULLABLE),
        comment(man!("systemd.mount.html#LazyUnmount=")),
        field("LazyUnmount", BOOL, NULLABLE),
        comment(man!("systemd.mount.html#ReadWriteOnly=")),
        field("ReadWriteOnly", BOOL, NULLABLE),
        comment(man!("systemd.mount.html#ForceUnmount=")),
        field("ForceUnmount", BOOL, NULLABLE),
        comment(man!("systemd.mount.html#DirectoryMode=")),
        field("DirectoryMode", INT, NULLABLE),
        comment(man!("systemd.mount.html#TimeoutSec=")),
        field("TimeoutUSec", INT, NULLABLE),
        comment("Mount command"),
        field_by_type("ExecMount", "ExecCommand", NULLABLE),
        comment("Unmount command"),
        field_by_type("ExecUnmount", "ExecCommand", NULLABLE),
        comment("Remount command"),
        field_by_type("ExecRemount", "ExecCommand", NULLABLE),
    ],
);

pub const TYPE_PATH_TYPE: Symbol = enum_type(
    "PathType",
    &[
        enum_value("PathExists"),
        enum_value("PathExistsGlob"),
        enum_value("DirectoryNotEmpty"),
        enum_value("PathChanged"),
        enum_value("PathModified"),
    ],
);

pub const TYPE_PATH_SPEC: Symbol = struct_type(
    "PathSpec",
    &[
        comment("Path spec type"),
        field_by_type("type", "PathType", 0),
        comment("Path"),
        field("path", STRING, 0),
    ],
);

pub const TYPE_PATH_CONTEXT: Symbol = struct_type(
    "PathContext",
    &[
        comment(man!("systemd.path.html#PathExists=")),
        field_by_type("Paths", "PathSpec", ARRAY | NULLABLE),
        comment(man!("systemd.path.html#Unit=")),
        field("Unit", STRING, NULLABLE),
        comment(man!("systemd.path.html#MakeDirectory=")),
        field("MakeDirectory", BOOL, NULLABLE),
        comment(man!("systemd.path.html#DirectoryMode=")),
        field("DirectoryMode", INT, NULLABLE),
        comment(man!("systemd.path.html#TriggerLimitIntervalSec=")),
        field_by_type("TriggerLimit", "RateLimit", NULLABLE),
    ],
);

pub const TYPE_PATH_RESULT: Symbol = enum_type(
    "PathResult",
    &[
        enum_value("success"),
        enum_value("resources"),
        enum_value("start_limit_hit"),
        enum_value("unit_start_limit_hit"),
        enum_value("trigger_limit_hit"),
    ],
);

pub const TYPE_PATH_RUNTIME: Symbol = struct_type(
    "PathRuntime",
    &[
        comment("Result of path operation"),
        field_by_type("Result", "PathResult", 0),
    ],
);

pub const TYPE_SCOPE_CONTEXT: Symbol = struct_type(
    "ScopeContext",
    &[
        comment(man!("systemd.scope.html#OOMPolicy=")),
        field_by_type("OOMPolicy", "OOMPolicy", NULLABLE),
        comment(man!("systemd.scope.html#RuntimeMaxSec=")),
        field("RuntimeMaxUSec", INT, NULLABLE),
        comment(man!("systemd.scope.html#RuntimeRandomizedExtraSec=")),
        field("RuntimeRandomizedExtraUSec", INT, NULLABLE),
        comment(man!("systemd.scope.html#TimeoutStopSec=")),
        field("TimeoutStopUSec", INT, NULLABLE),
    ],
);

pub const TYPE_SCOPE_RESULT: Symbol = enum_type(
    "ScopeResult",
    &[
        enum_value("success"),
        enum_value("resources"),
        enum_value("timeout"),
        enum_value("oom_kill"),
    ],
);

pub const TYPE_SCOPE_RUNTIME: Symbol = struct_type(
    "ScopeRuntime",
    &[
        comment("Result of scope operation"),
        field_by_type("Result", "ScopeResult", 0),
    ],
);

pub const TYPE_SOCKET_BIND_I_PV6_ONLY: Symbol = enum_type(
    "SocketBindIPv6Only",
    &[
        enum_value("default"),
        enum_value("both"),
        enum_value("ipv6_only"),
    ],
);

pub const TYPE_SOCKET_TIMESTAMPING: Symbol = enum_type(
    "SocketTimestamping",
    &[enum_value("off"), enum_value("us"), enum_value("ns")],
);

pub const TYPE_SOCKET_DEFER_TRIGGER: Symbol = enum_type(
    "SocketDeferTrigger",
    &[enum_value("no"), enum_value("yes"), enum_value("patient")],
);

pub const TYPE_SOCKET_LISTEN: Symbol = struct_type(
    "SocketListen",
    &[
        comment("Socket type"),
        field("type", STRING, 0),
        comment("Socket address"),
        field("address", STRING, 0),
    ],
);

pub const TYPE_SOCKET_CONTEXT: Symbol = struct_type(
    "SocketContext",
    &[
        comment(man!("systemd.socket.html#ListenStream=")),
        field_by_type("Listen", "SocketListen", ARRAY | NULLABLE),
        comment(man!("systemd.socket.html#SocketProtocol=")),
        field("SocketProtocol", STRING, NULLABLE),
        comment(man!("systemd.socket.html#BindIPv6Only=")),
        field_by_type("BindIPv6Only", "SocketBindIPv6Only", NULLABLE),
        comment(man!("systemd.socket.html#Backlog=")),
        field("Backlog", INT, NULLABLE),
        comment(man!("systemd.socket.html#BindToDevice=")),
        field("BindToDevice", STRING, NULLABLE),
        comment(man!("systemd.socket.html#SocketUser=")),
        field("SocketUser", STRING, NULLABLE),
        comment(man!("systemd.socket.html#SocketUser=")),
        field("SocketGroup", STRING, NULLABLE),
        comment(man!("systemd.socket.html#SocketMode=")),
        field("SocketMode", INT, NULLABLE),
        comment(man!("systemd.socket.html#DirectoryMode=")),
        field("DirectoryMode", INT, NULLABLE),
        comment(man!("systemd.socket.html#Accept=")),
        field("Accept", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#Writable=")),
        field("Writable", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#FlushPending=")),
        field("FlushPending", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#MaxConnections=")),
        field("MaxConnections", INT, NULLABLE),
        comment(man!("systemd.socket.html#MaxConnectionsPerSource=")),
        field("MaxConnectionsPerSource", INT, NULLABLE),
        comment(man!("systemd.socket.html#KeepAlive=")),
        field("KeepAlive", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#KeepAliveTimeSec=")),
        field("KeepAliveTimeUSec", INT, NULLABLE),
        comment(man!("systemd.socket.html#KeepAliveIntervalSec=")),
        field("KeepAliveIntervalUSec", INT, NULLABLE),
        comment(man!("systemd.socket.html#KeepAliveProbes=")),
        field("KeepAliveProbes", INT, NULLABLE),
        comment(man!("systemd.socket.html#NoDelay=")),
        field("NoDelay", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#Priority=")),
        field("Priority", INT, NULLABLE),
        comment(man!("systemd.socket.html#DeferAcceptSec=")),
        field("DeferAcceptUSec", INT, NULLABLE),
        comment(man!("systemd.socket.html#ReceiveBuffer=")),
        field("ReceiveBuffer", INT, NULLABLE),
        comment(man!("systemd.socket.html#SendBuffer=")),
        field("SendBuffer", INT, NULLABLE),
        comment(man!("systemd.socket.html#IPTOS=")),
        field("IPTOS", INT, NULLABLE),
        comment(man!("systemd.socket.html#IPTTL=")),
        field("IPTTL", INT, NULLABLE),
        comment(man!("systemd.socket.html#Mark=")),
        field("Mark", INT, NULLABLE),
        comment(man!("systemd.socket.html#ReusePort=")),
        field("ReusePort", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#SmackLabel=")),
        field("SmackLabel", STRING, NULLABLE),
        comment(man!("systemd.socket.html#SmackLabelIPIn=")),
        field("SmackLabelIPIn", STRING, NULLABLE),
        comment(man!("systemd.socket.html#SmackLabelIPOut=")),
        field("SmackLabelIPOut", STRING, NULLABLE),
        comment(man!("systemd.socket.html#SELinuxContextFromNet=")),
        field("SELinuxContextFromNet", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#PipeSize=")),
        field("PipeSize", INT, NULLABLE),
        comment(man!("systemd.socket.html#MessageQueueMaxMessages=")),
        field("MessageQueueMaxMessages", INT, NULLABLE),
        comment(man!("systemd.socket.html#MessageQueueMessageSize=")),
        field("MessageQueueMessageSize", INT, NULLABLE),
        comment(man!("systemd.socket.html#FreeBind=")),
        field("FreeBind", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#Transparent=")),
        field("Transparent", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#Broadcast=")),
        field("Broadcast", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#PassCredentials=")),
        field("PassCredentials", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#PassPIDFD=")),
        field("PassPIDFD", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#PassSecurity=")),
        field("PassSecurity", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#PassPacketInfo=")),
        field("PassPacketInfo", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#AcceptFileDescriptors=")),
        field("AcceptFileDescriptors", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#Timestamping=")),
        field_by_type("Timestamping", "SocketTimestamping", NULLABLE),
        comment(man!("systemd.socket.html#TCPCongestion=")),
        field("TCPCongestion", STRING, NULLABLE),
        comment(man!("systemd.socket.html#ExecStartPre=")),
        field_by_type("ExecStartPre", "ExecCommand", ARRAY | NULLABLE),
        comment(man!("systemd.socket.html#ExecStartPost=")),
        field_by_type("ExecStartPost", "ExecCommand", ARRAY | NULLABLE),
        comment(man!("systemd.socket.html#ExecStopPre=")),
        field_by_type("ExecStopPre", "ExecCommand", ARRAY | NULLABLE),
        comment(man!("systemd.socket.html#ExecStopPost=")),
        field_by_type("ExecStopPost", "ExecCommand", ARRAY | NULLABLE),
        comment(man!("systemd.socket.html#TimeoutSec=")),
        field("TimeoutUSec", INT, NULLABLE),
        comment(man!("systemd.socket.html#RemoveOnStop=")),
        field("RemoveOnStop", BOOL, NULLABLE),
        comment(man!("systemd.socket.html#Symlinks=")),
        field("Symlinks", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.socket.html#FileDescriptorName=")),
        field("FileDescriptorName", STRING, NULLABLE),
        comment(man!("systemd.socket.html#TriggerLimitIntervalSec=")),
        field_by_type("TriggerLimit", "RateLimit", NULLABLE),
        comment(man!("systemd.socket.html#PollLimitIntervalSec=")),
        field_by_type("PollLimit", "RateLimit", NULLABLE),
        comment(man!("systemd.socket.html#DeferTrigger=")),
        field_by_type("DeferTrigger", "SocketDeferTrigger", NULLABLE),
        comment(man!("systemd.socket.html#DeferTriggerMaxSec=")),
        field("DeferTriggerMaxUSec", INT, NULLABLE),
        comment(man!("systemd.socket.html#PassFileDescriptorsToExec=")),
        field("PassFileDescriptorsToExec", BOOL, NULLABLE),
    ],
);

pub const TYPE_SOCKET_RESULT: Symbol = enum_type(
    "SocketResult",
    &[
        enum_value("success"),
        enum_value("resources"),
        enum_value("timeout"),
        enum_value("exit_code"),
        enum_value("signal"),
        enum_value("core_dump"),
        enum_value("start_limit_hit"),
        enum_value("trigger_limit_hit"),
        enum_value("service_start_limit_hit"),
    ],
);

pub const TYPE_SOCKET_RUNTIME: Symbol = struct_type(
    "SocketRuntime",
    &[
        comment("PID of the current socket control process"),
        field_by_type("ControlPID", "ProcessId", NULLABLE),
        comment("Result of socket operation"),
        field_by_type("Result", "SocketResult", 0),
        comment("Result of cleaning operation"),
        field_by_type("CleanResult", "SocketResult", 0),
        comment("Number of current connections"),
        field("NConnections", INT, NULLABLE),
        comment("Number of accepted connections"),
        field("NAccepted", INT, NULLABLE),
        comment("Number of refused connections"),
        field("NRefused", INT, NULLABLE),
        comment("Reference UID"),
        field("UID", INT, NULLABLE),
        comment("Reference GID"),
        field("GID", INT, NULLABLE),
    ],
);

pub const TYPE_SWAP_CONTEXT: Symbol = struct_type(
    "SwapContext",
    &[
        comment(man!("systemd.swap.html#What=")),
        field("What", STRING, 0),
        comment(man!("systemd.swap.html#Priority=")),
        field("Priority", INT, NULLABLE),
        comment(man!("systemd.swap.html#Options=")),
        field("Options", STRING, NULLABLE),
        comment(man!("systemd.swap.html#TimeoutSec=")),
        field("TimeoutUSec", INT, NULLABLE),
        comment("Activate command"),
        field_by_type("ExecActivate", "ExecCommand", NULLABLE),
        comment("Deactivate command"),
        field_by_type("ExecDeactivate", "ExecCommand", NULLABLE),
    ],
);

pub const TYPE_SWAP_RESULT: Symbol = enum_type(
    "SwapResult",
    &[
        enum_value("success"),
        enum_value("resources"),
        enum_value("timeout"),
        enum_value("exit_code"),
        enum_value("signal"),
        enum_value("core_dump"),
        enum_value("start_limit_hit"),
    ],
);

pub const TYPE_SWAP_RUNTIME: Symbol = struct_type(
    "SwapRuntime",
    &[
        comment("PID of the current swap control process"),
        field_by_type("ControlPID", "ProcessId", NULLABLE),
        comment("Result of swap operation"),
        field_by_type("Result", "SwapResult", 0),
        comment("Result of cleaning operation"),
        field_by_type("CleanResult", "SwapResult", 0),
        comment("Reference UID"),
        field("UID", INT, NULLABLE),
        comment("Reference GID"),
        field("GID", INT, NULLABLE),
    ],
);

pub const TYPE_TIMER_BASE: Symbol = enum_type(
    "TimerBase",
    &[
        enum_value("OnActiveUSec"),
        enum_value("OnBootUSec"),
        enum_value("OnStartupUSec"),
        enum_value("OnUnitActiveUSec"),
        enum_value("OnUnitInactiveUSec"),
        enum_value("OnCalendar"),
    ],
);

pub const TYPE_TIMER_SPEC: Symbol = struct_type(
    "TimerSpec",
    &[
        comment("Timer base type"),
        field_by_type("base", "TimerBase", 0),
        comment("Timer value in microseconds (for monotonic timers)"),
        field("usec", INT, NULLABLE),
        comment("Calendar specification string (for calendar timers)"),
        field("calendar", STRING, NULLABLE),
    ],
);

pub const TYPE_TIMER_CONTEXT: Symbol = struct_type(
    "TimerContext",
    &[
        comment(man!("systemd.timer.html#OnActiveSec=")),
        field_by_type("Timers", "TimerSpec", ARRAY | NULLABLE),
        comment(man!("systemd.timer.html#Unit=")),
        field("Unit", STRING, NULLABLE),
        comment(man!("systemd.timer.html#OnClockChange=")),
        field("OnClockChange", BOOL, NULLABLE),
        comment(man!("systemd.timer.html#OnClockChange=")),
        field("OnTimezoneChange", BOOL, NULLABLE),
        comment(man!("systemd.timer.html#AccuracySec=")),
        field("AccuracyUSec", INT, NULLABLE),
        comment(man!("systemd.timer.html#RandomizedDelaySec=")),
        field("RandomizedDelayUSec", INT, NULLABLE),
        comment(man!("systemd.timer.html#RandomizedOffsetSec=")),
        field("RandomizedOffsetUSec", INT, NULLABLE),
        comment(man!("systemd.timer.html#FixedRandomDelay=")),
        field("FixedRandomDelay", BOOL, NULLABLE),
        comment(man!("systemd.timer.html#Persistent=")),
        field("Persistent", BOOL, NULLABLE),
        comment(man!("systemd.timer.html#WakeSystem=")),
        field("WakeSystem", BOOL, NULLABLE),
        comment(man!("systemd.timer.html#RemainAfterElapse=")),
        field("RemainAfterElapse", BOOL, NULLABLE),
        comment(man!("systemd.timer.html#DeferReactivation=")),
        field("DeferReactivation", BOOL, NULLABLE),
    ],
);

pub const TYPE_TIMER_RESULT: Symbol = enum_type(
    "TimerResult",
    &[
        enum_value("success"),
        enum_value("resources"),
        enum_value("start_limit_hit"),
    ],
);

pub const TYPE_TIMER_RUNTIME: Symbol = struct_type(
    "TimerRuntime",
    &[
        comment("Result of timer operation"),
        field_by_type("Result", "TimerResult", 0),
        comment("Next elapse time in realtime clock"),
        field("NextElapseUSecRealtime", INT, NULLABLE),
        comment("Next elapse time in monotonic clock"),
        field("NextElapseUSecMonotonic", INT, NULLABLE),
        comment("Last time the timer triggered"),
        field_by_type("LastTriggerUSec", "Timestamp", NULLABLE),
    ],
);

pub const TYPE_SERVICE_TYPE: Symbol = enum_type(
    "ServiceType",
    &[
        enum_value("simple"),
        enum_value("exec"),
        enum_value("forking"),
        enum_value("oneshot"),
        enum_value("dbus"),
        enum_value("notify"),
        comment("Like notify, but also implements a reload protocol via SIGHUP."),
        enum_value("notify_reload"),
        enum_value("idle"),
    ],
);

pub const TYPE_SERVICE_EXIT_TYPE: Symbol = enum_type(
    "ServiceExitType",
    &[enum_value("main"), enum_value("cgroup")],
);

pub const TYPE_SERVICE_RESTART: Symbol = enum_type(
    "ServiceRestart",
    &[
        enum_value("no"),
        enum_value("on_success"),
        enum_value("on_failure"),
        enum_value("on_abnormal"),
        enum_value("on_watchdog"),
        enum_value("on_abort"),
        enum_value("always"),
    ],
);

pub const TYPE_SERVICE_RESTART_MODE: Symbol = enum_type(
    "ServiceRestartMode",
    &[
        enum_value("normal"),
        enum_value("direct"),
        enum_value("debug"),
    ],
);

pub const TYPE_SERVICE_TIMEOUT_FAILURE_MODE: Symbol = enum_type(
    "ServiceTimeoutFailureMode",
    &[
        enum_value("terminate"),
        enum_value("abort"),
        enum_value("kill"),
    ],
);

pub const TYPE_NOTIFY_ACCESS: Symbol = enum_type(
    "NotifyAccess",
    &[
        enum_value("none"),
        enum_value("all"),
        enum_value("exec"),
        enum_value("main"),
    ],
);

pub const TYPE_SERVICE_RESULT: Symbol = enum_type(
    "ServiceResult",
    &[
        enum_value("success"),
        enum_value("resources"),
        enum_value("protocol"),
        enum_value("timeout"),
        enum_value("exit_code"),
        enum_value("signal"),
        enum_value("core_dump"),
        enum_value("watchdog"),
        enum_value("start_limit_hit"),
        enum_value("oom_kill"),
        enum_value("exec_condition"),
    ],
);

pub const TYPE_EXIT_STATUS_SET: Symbol = struct_type(
    "ExitStatusSet",
    &[
        comment("Exit status codes"),
        field("statuses", INT, ARRAY | NULLABLE),
        comment("Signal names"),
        field("signals", STRING, ARRAY | NULLABLE),
    ],
);

pub const TYPE_OPEN_FILE: Symbol = struct_type(
    "OpenFile",
    &[
        comment("Path to the file to open"),
        field("path", STRING, 0),
        comment("Name for the file descriptor"),
        field("fileDescriptorName", STRING, 0),
        comment("Open file flags"),
        field("flags", INT, NULLABLE),
    ],
);

pub const TYPE_SERVICE_CONTEXT: Symbol = struct_type(
    "ServiceContext",
    &[
        comment(man!("systemd.service.html#Type=")),
        field_by_type("Type", "ServiceType", NULLABLE),
        comment(
            "Index of a file descriptor passed along with the method call to connect to the service's standard input. Only settable at unit creation time via StartTransient(); never set in unit descriptions returned by List().",
        ),
        field("StandardInputFileDescriptor", INT, NULLABLE),
        comment(
            "Index of a file descriptor passed along with the method call to connect to the service's standard output. Only settable at unit creation time via StartTransient().",
        ),
        field("StandardOutputFileDescriptor", INT, NULLABLE),
        comment(
            "Index of a file descriptor passed along with the method call to connect to the service's standard error. Only settable at unit creation time via StartTransient().",
        ),
        field("StandardErrorFileDescriptor", INT, NULLABLE),
        comment(man!("systemd.service.html#ExitType=")),
        field_by_type("ExitType", "ServiceExitType", NULLABLE),
        comment(man!("systemd.service.html#Restart=")),
        field_by_type("Restart", "ServiceRestart", NULLABLE),
        comment(man!("systemd.service.html#RestartMode=")),
        field_by_type("RestartMode", "ServiceRestartMode", NULLABLE),
        comment(man!("systemd.service.html#PIDFile=")),
        field("PIDFile", STRING, NULLABLE),
        comment(man!("systemd.service.html#RestartSec=")),
        field("RestartUSec", INT, NULLABLE),
        comment(man!("systemd.service.html#RestartSteps=")),
        field("RestartSteps", INT, NULLABLE),
        comment(man!("systemd.service.html#RestartMaxDelaySec=")),
        field("RestartMaxDelayUSec", INT, NULLABLE),
        comment(man!("systemd.service.html#RestartRandomizedDelaySec=")),
        field("RestartRandomizedDelayUSec", INT, NULLABLE),
        comment(man!("systemd.service.html#TimeoutStartSec=")),
        field("TimeoutStartUSec", INT, NULLABLE),
        comment(man!("systemd.service.html#TimeoutStopSec=")),
        field("TimeoutStopUSec", INT, NULLABLE),
        comment(man!("systemd.service.html#TimeoutStartFailureMode=")),
        field_by_type(
            "TimeoutStartFailureMode",
            "ServiceTimeoutFailureMode",
            NULLABLE,
        ),
        comment(man!("systemd.service.html#TimeoutStopFailureMode=")),
        field_by_type(
            "TimeoutStopFailureMode",
            "ServiceTimeoutFailureMode",
            NULLABLE,
        ),
        comment(man!("systemd.service.html#RuntimeMaxSec=")),
        field("RuntimeMaxUSec", INT, NULLABLE),
        comment(man!("systemd.service.html#RuntimeRandomizedExtraSec=")),
        field("RuntimeRandomizedExtraUSec", INT, NULLABLE),
        comment(man!("systemd.service.html#WatchdogSec=")),
        field("WatchdogUSec", INT, NULLABLE),
        comment(man!("systemd.service.html#RemainAfterExit=")),
        field("RemainAfterExit", BOOL, NULLABLE),
        comment(man!("systemd.service.html#RootDirectoryStartOnly=")),
        field("RootDirectoryStartOnly", BOOL, NULLABLE),
        comment(man!("systemd.service.html#GuessMainPID=")),
        field("GuessMainPID", BOOL, NULLABLE),
        comment(man!("systemd.service.html#SuccessExitStatus=")),
        field_by_type("SuccessExitStatus", "ExitStatusSet", NULLABLE),
        comment(man!("systemd.service.html#RestartPreventExitStatus=")),
        field_by_type("RestartPreventExitStatus", "ExitStatusSet", NULLABLE),
        comment(man!("systemd.service.html#RestartForceExitStatus=")),
        field_by_type("RestartForceExitStatus", "ExitStatusSet", NULLABLE),
        comment(man!("systemd.service.html#BusName=")),
        field("BusName", STRING, NULLABLE),
        comment(man!("systemd.service.html#NotifyAccess=")),
        field_by_type("NotifyAccess", "NotifyAccess", NULLABLE),
        comment(man!("systemd.service.html#FileDescriptorStoreMax=")),
        field("FileDescriptorStoreMax", INT, NULLABLE),
        comment(man!("systemd.service.html#FileDescriptorStorePreserve=")),
        field_by_type("FileDescriptorStorePreserve", "ExecPreserveMode", NULLABLE),
        comment(man!("systemd.service.html#USBFunctionDescriptors=")),
        field("USBFunctionDescriptors", STRING, NULLABLE),
        comment(man!("systemd.service.html#USBFunctionStrings=")),
        field("USBFunctionStrings", STRING, NULLABLE),
        comment(man!("systemd.service.html#OOMPolicy=")),
        field_by_type("OOMPolicy", "OOMPolicy", NULLABLE),
        comment(man!("systemd.service.html#OpenFile=")),
        field_by_type("OpenFile", "OpenFile", ARRAY | NULLABLE),
        comment(man!("systemd.service.html#ExtraFileDescriptorNames=")),
        field("ExtraFileDescriptorNames", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.service.html#ReloadSignal=")),
        field("ReloadSignal", STRING, NULLABLE),
        comment(man!("systemd.service.html#RefreshOnReload=")),
        field("RefreshOnReload", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.service.html#ExecCondition=")),
        field_by_type("ExecCondition", "ExecCommand", ARRAY | NULLABLE),
        comment(man!("systemd.service.html#ExecStart=")),
        field_by_type("ExecStart", "ExecCommand", ARRAY | NULLABLE),
        comment(man!("systemd.service.html#ExecStartPre=")),
        field_by_type("ExecStartPre", "ExecCommand", ARRAY | NULLABLE),
        comment(man!("systemd.service.html#ExecStartPost=")),
        field_by_type("ExecStartPost", "ExecCommand", ARRAY | NULLABLE),
        comment(man!("systemd.service.html#ExecReload=")),
        field_by_type("ExecReload", "ExecCommand", ARRAY | NULLABLE),
        comment(man!("systemd.service.html#ExecReloadPost=")),
        field_by_type("ExecReloadPost", "ExecCommand", ARRAY | NULLABLE),
        comment(man!("systemd.service.html#ExecStop=")),
        field_by_type("ExecStop", "ExecCommand", ARRAY | NULLABLE),
        comment(man!("systemd.service.html#ExecStopPost=")),
        field_by_type("ExecStopPost", "ExecCommand", ARRAY | NULLABLE),
    ],
);

pub const TYPE_SERVICE_RUNTIME: Symbol = struct_type(
    "ServiceRuntime",
    &[
        comment("Main process PID"),
        field_by_type("MainPID", "ProcessId", NULLABLE),
        comment("Control process PID"),
        field_by_type("ControlPID", "ProcessId", NULLABLE),
        comment("Status text set by the service"),
        field("StatusText", STRING, NULLABLE),
        comment("Status errno set by the service"),
        field("StatusErrno", INT, NULLABLE),
        comment("Status D-Bus error set by the service"),
        field("StatusBusError", STRING, NULLABLE),
        comment("Status Varlink error set by the service"),
        field("StatusVarlinkError", STRING, NULLABLE),
        comment("Result of service operation"),
        field_by_type("Result", "ServiceResult", 0),
        comment("Result of reload operation"),
        field_by_type("ReloadResult", "ServiceResult", 0),
        comment("Result of cleaning operation"),
        field_by_type("CleanResult", "ServiceResult", 0),
        comment("Result of live mount operation"),
        field_by_type("LiveMountResult", "ServiceResult", 0),
        comment("Number of file descriptors in the store"),
        field("NFileDescriptorStore", INT, NULLABLE),
        comment("Number of restarts"),
        field("NRestarts", INT, NULLABLE),
        comment("Next restart delay"),
        field("RestartUSecNext", INT, NULLABLE),
        comment("Timeout for abort"),
        field("TimeoutAbortUSec", INT, NULLABLE),
        comment("Main process execution status"),
        field_by_type("ExecMain", "ExecCommandStatus", NULLABLE),
        comment("Execution status of ExecCondition commands"),
        field_by_type("ExecConditionStatus", "ExecCommandStatus", ARRAY | NULLABLE),
        comment("Execution status of ExecStartPre commands"),
        field_by_type("ExecStartPreStatus", "ExecCommandStatus", ARRAY | NULLABLE),
        comment("Execution status of ExecStart commands"),
        field_by_type("ExecStartStatus", "ExecCommandStatus", ARRAY | NULLABLE),
        comment("Execution status of ExecStartPost commands"),
        field_by_type("ExecStartPostStatus", "ExecCommandStatus", ARRAY | NULLABLE),
        comment("Execution status of ExecReload commands"),
        field_by_type("ExecReloadStatus", "ExecCommandStatus", ARRAY | NULLABLE),
        comment("Execution status of ExecReloadPost commands"),
        field_by_type(
            "ExecReloadPostStatus",
            "ExecCommandStatus",
            ARRAY | NULLABLE,
        ),
        comment("Execution status of ExecStop commands"),
        field_by_type("ExecStopStatus", "ExecCommandStatus", ARRAY | NULLABLE),
        comment("Execution status of ExecStopPost commands"),
        field_by_type("ExecStopPostStatus", "ExecCommandStatus", ARRAY | NULLABLE),
        comment("Reference UID"),
        field("UID", INT, NULLABLE),
        comment("Reference GID"),
        field("GID", INT, NULLABLE),
    ],
);

pub const TYPE_CONDITION: Symbol = struct_type(
    "Condition",
    &[
        comment("The condition type"),
        field("type", STRING, 0),
        comment("Whether the condition is a triggering condition"),
        field("trigger", BOOL, 0),
        comment("Whether the result of the condition is negated"),
        field("negate", BOOL, 0),
        comment("The parameter passed to the condition"),
        field("parameter", STRING, NULLABLE),
    ],
);

pub const TYPE_UNIT_CONTEXT: Symbol = struct_type(
    "UnitContext",
    &[
        comment("The unit type"),
        field("Type", STRING, NULLABLE),
        comment("The unit ID"),
        field("ID", STRING, 0),
        comment("The aliases of this unit"),
        field("Names", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#Description=")),
        field("Description", STRING, NULLABLE),
        comment(man!("systemd.unit.html#Documentation=")),
        field("Documentation", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#Wants=")),
        field("Wants", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#WantedBy=")),
        field("WantedBy", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#Requires=")),
        field("Requires", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#WantedBy=")),
        field("RequiredBy", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#Requisite=")),
        field("Requisite", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#Requisite=")),
        field("RequisiteOf", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#BindsTo=")),
        field("BindsTo", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#BindsTo=")),
        field("BoundBy", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#PartOf=")),
        field("PartOf", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#PartOf=")),
        field("ConsistsOf", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#Upholds=")),
        field("Upholds", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#WantedBy=")),
        field("UpheldBy", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#Conflicts=")),
        field("Conflicts", STRING, ARRAY | NULLABLE),
        comment("The ConflictedBy= dependencies of this unit"),
        field("ConflictedBy", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#Before=")),
        field("Before", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#Before=")),
        field("After", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#OnFailure=")),
        field("OnFailure", STRING, ARRAY | NULLABLE),
        comment("The OnFailureOf= dependencies of this unit"),
        field("OnFailureOf", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#OnSuccess=")),
        field("OnSuccess", STRING, ARRAY | NULLABLE),
        comment("The OnSuccessOf= dependencies of this unit"),
        field("OnSuccessOf", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#PropagatesReloadTo=")),
        field("PropagatesReloadTo", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#PropagatesReloadTo=")),
        field("ReloadPropagatedFrom", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#PropagatesStopTo=")),
        field("PropagatesStopTo", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#PropagatesStopTo=")),
        field("StopPropagatedFrom", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#JoinsNamespaceOf=")),
        field("JoinsNamespaceOf", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#RequiresMountsFor=")),
        field("RequiresMountsFor", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#WantsMountsFor=")),
        field("WantsMountsFor", STRING, ARRAY | NULLABLE),
        comment(man!("systemd.unit.html#OnSuccessJobMode=")),
        field_by_type("OnSuccessJobMode", "JobMode", NULLABLE),
        comment(man!("systemd.unit.html#OnSuccessJobMode=")),
        field_by_type("OnFailureJobMode", "JobMode", NULLABLE),
        comment(man!("systemd.unit.html#IgnoreOnIsolate=")),
        field("IgnoreOnIsolate", BOOL, NULLABLE),
        comment(man!("systemd.unit.html#StopWhenUnneeded=")),
        field("StopWhenUnneeded", BOOL, NULLABLE),
        comment(man!("systemd.unit.html#RefuseManualStart=")),
        field("RefuseManualStart", BOOL, NULLABLE),
        comment(man!("systemd.unit.html#RefuseManualStart=")),
        field("RefuseManualStop", BOOL, NULLABLE),
        comment(man!("systemd.unit.html#AllowIsolate=")),
        field("AllowIsolate", BOOL, NULLABLE),
        comment(man!("systemd.unit.html#DefaultDependencies=")),
        field("DefaultDependencies", BOOL, NULLABLE),
        comment(man!("systemd.unit.html#SurviveFinalKillSignal=")),
        field("SurviveFinalKillSignal", BOOL, NULLABLE),
        comment(man!("systemd.unit.html#CollectMode=")),
        field_by_type("CollectMode", "CollectMode", NULLABLE),
        comment(man!("systemd.unit.html#FailureAction=")),
        field_by_type("FailureAction", "EmergencyAction", NULLABLE),
        comment(man!("systemd.unit.html#FailureAction=")),
        field_by_type("SuccessAction", "EmergencyAction", NULLABLE),
        comment(man!("systemd.unit.html#FailureActionExitStatus=")),
        field("FailureActionExitStatus", INT, NULLABLE),
        comment(man!("systemd.unit.html#FailureActionExitStatus=")),
        field("SuccessActionExitStatus", INT, NULLABLE),
        comment(man!("systemd.unit.html#JobTimeoutSec=")),
        field("JobTimeoutUSec", INT, NULLABLE),
        comment(man!("systemd.unit.html#JobTimeoutSec=")),
        field("JobRunningTimeoutUSec", INT, NULLABLE),
        comment(man!("systemd.unit.html#JobTimeoutAction=")),
        field_by_type("JobTimeoutAction", "EmergencyAction", NULLABLE),
        comment(man!("systemd.unit.html#JobTimeoutAction=")),
        field("JobTimeoutRebootArgument", STRING, NULLABLE),
        comment(man!("systemd.unit.html#StartLimitIntervalSec=interval")),
        field_by_type("StartLimit", "RateLimit", NULLABLE),
        comment(man!("systemd.unit.html#StartLimitIntervalSec=interval")),
        field_by_type("StartLimitAction", "EmergencyAction", NULLABLE),
        comment(man!("systemd.unit.html#RebootArgument=")),
        field("RebootArgument", STRING, NULLABLE),
        comment(man!("systemd.unit.html#SourcePath=")),
        field("SourcePath", STRING, NULLABLE),
        comment("The conditions of this unit"),
        field_by_type("Conditions", "Condition", ARRAY | NULLABLE),
        comment("The asserts of this unit"),
        field_by_type("Asserts", "Condition", ARRAY | NULLABLE),
        comment("The Triggers= dependencies of this unit"),
        field("Triggers", STRING, ARRAY | NULLABLE),
        comment("The TriggeredBy= dependencies of this unit"),
        field("TriggeredBy", STRING, ARRAY | NULLABLE),
        comment("The SELinux context that is used to control access to the unit"),
        field("AccessSELinuxContext", STRING, NULLABLE),
        comment("The unit file path this unit was read from"),
        field("FragmentPath", STRING, NULLABLE),
        comment("The paths from which drop-in files were read for this unit"),
        field("DropInPaths", STRING, ARRAY | NULLABLE),
        comment("The unit file preset for this unit"),
        field("UnitFilePreset", STRING, NULLABLE),
        comment("Whether this unit is transient"),
        field("Transient", BOOL, NULLABLE),
        comment("Whether this unit is perpetual"),
        field("Perpetual", BOOL, NULLABLE),
        comment(
            "When true, logs about this unit will be at debug level regardless of other log level settings",
        ),
        field("DebugInvocation", BOOL, NULLABLE),
        comment("The cgroup context of the unit"),
        field_by_type("CGroup", "CGroupContext", NULLABLE),
        comment("The exec context of the unit"),
        field_by_type("Exec", "ExecContext", NULLABLE),
        comment("The kill context of the unit"),
        field_by_type("Kill", "KillContext", NULLABLE),
        comment("The service context of the unit (only for .service units)"),
        field_by_type("Service", "ServiceContext", NULLABLE),
        comment("The automount context of the unit"),
        field_by_type("Automount", "AutomountContext", NULLABLE),
        comment("The mount context of the unit"),
        field_by_type("Mount", "MountContext", NULLABLE),
        comment("The path context of the unit"),
        field_by_type("Path", "PathContext", NULLABLE),
        comment("The scope context of the unit"),
        field_by_type("Scope", "ScopeContext", NULLABLE),
        comment("The socket context of the unit"),
        field_by_type("Socket", "SocketContext", NULLABLE),
        comment("The swap context of the unit"),
        field_by_type("Swap", "SwapContext", NULLABLE),
        comment("The timer context of the unit"),
        field_by_type("Timer", "TimerContext", NULLABLE),
    ],
);

pub const TYPE_ACTIVATION_DETAILS: Symbol = struct_type(
    "ActivationDetails",
    &[
        comment("Trigger unit type"),
        field("type", STRING, 0),
        comment("Trigger unit name"),
        field("name", STRING, 0),
    ],
);

pub const TYPE_C_GROUP_RUNTIME: Symbol = struct_type(
    "CGroupRuntime",
    &[
        comment("ID of the CGroup"),
        field("ID", INT, NULLABLE),
        comment("Path of the CGroup"),
        field("Path", STRING, NULLABLE),
        comment("The current amount of memory used by the cgroup, in bytes"),
        field("MemoryCurrent", INT, NULLABLE),
        comment("The peak amount of memory used by the cgroup since its creation, in bytes"),
        field("MemoryPeak", INT, NULLABLE),
        comment("The current amount of swap space used by the cgroup, in bytes"),
        field("MemorySwapCurrent", INT, NULLABLE),
        comment("The peak amount of swap space used by the cgroup since its creation, in bytes"),
        field("MemorySwapPeak", INT, NULLABLE),
        comment("The current amount of zswap space used by the cgroup, in bytes"),
        field("MemoryZSwapCurrent", INT, NULLABLE),
        comment("The available memory for the cgroup, in bytes."),
        field("MemoryAvailable", INT, NULLABLE),
        comment("The effective maximum amount of memory allowed for the cgroup, in bytes"),
        field("EffectiveMemoryMax", INT, NULLABLE),
        comment("The effective high watermark for memory usage by the cgroup, in bytes"),
        field("EffectiveMemoryHigh", INT, NULLABLE),
        comment("Memory NUMA nodes that the cgroup is allowed to use"),
        field("EffectiveMemoryNodes", INT, ARRAY | NULLABLE),
        comment("The total CPU usage time in nanoseconds (ns) for the cgroup"),
        field("CPUUsageNSec", INT, NULLABLE),
        comment("NUMA nodes that the cgroup is allowed to use"),
        field("EffectiveCPUs", INT, ARRAY | NULLABLE),
        comment(
            "The current number of tasks (i.e., processes or threads) running within the cgroup",
        ),
        field("TasksCurrent", INT, NULLABLE),
        comment("The maximum number of tasks that the cgroup is allowed to run concurrently"),
        field("EffectiveTasksMax", INT, NULLABLE),
        comment("The total number of bytes received by the cgroup's IP stack"),
        field("IPIngressBytes", INT, NULLABLE),
        comment("The total number of incoming packets received by the cgroup's IP stack"),
        field("IPIngressPackets", INT, NULLABLE),
        comment("iThe total number of bytes sent by the cgroup's IP stack"),
        field("IPEgressBytes", INT, NULLABLE),
        comment("The total number of outgoing packets sent by the cgroup's IP stack"),
        field("IPEgressPackets", INT, NULLABLE),
        comment("The total number of bytes read from block devices by the cgroup"),
        field("IOReadBytes", INT, NULLABLE),
        comment("The total number of read operations performed on block devices by the cgroup"),
        field("IOReadOperations", INT, NULLABLE),
        comment("The total number of bytes written to block devices by the cgroup"),
        field("IOWriteBytes", INT, NULLABLE),
        comment("The total number of write operations performed on block devices by the cgroup"),
        field("IOWriteOperations", INT, NULLABLE),
        comment("The number of processes of this unit killed by the kernel OOM killer"),
        field("OOMKills", INT, NULLABLE),
        comment("The number of processes of this unit killed by systemd-oomd"),
        field("ManagedOOMKills", INT, NULLABLE),
    ],
);

pub const TYPE_AUTOMOUNT_RESULT: Symbol = enum_type(
    "AutomountResult",
    &[
        enum_value("success"),
        enum_value("resources"),
        enum_value("start_limit_hit"),
        enum_value("mount_start_limit_hit"),
        enum_value("unmounted"),
    ],
);

pub const TYPE_AUTOMOUNT_RUNTIME: Symbol = struct_type(
    "AutomountRuntime",
    &[
        comment("Result of automount operation"),
        field_by_type("Result", "AutomountResult", 0),
    ],
);

pub const TYPE_MOUNT_RESULT: Symbol = enum_type(
    "MountResult",
    &[
        enum_value("success"),
        enum_value("resources"),
        enum_value("timeout"),
        enum_value("exit_code"),
        enum_value("signal"),
        enum_value("core_dump"),
        enum_value("start_limit_hit"),
        enum_value("protocol"),
    ],
);

pub const TYPE_MOUNT_RUNTIME: Symbol = struct_type(
    "MountRuntime",
    &[
        comment("PID of the current mount/remount/etc process running"),
        field_by_type("ControlPID", "ProcessId", NULLABLE),
        comment("Result of mount operation"),
        field_by_type("Result", "MountResult", 0),
        comment("Result of remount operation"),
        field_by_type("ReloadResult", "MountResult", 0),
        comment("Result of cleaning operation"),
        field_by_type("CleanResult", "MountResult", 0),
        comment("Reference UID"),
        field("UID", INT, NULLABLE),
        comment("Reference GID"),
        field("GID", INT, NULLABLE),
    ],
);

pub const TYPE_UNIT_RUNTIME: Symbol = struct_type(
    "UnitRuntime",
    &[
        comment(
            "If not empty, the field contains the name of another unit that this unit follows in state",
        ),
        field("Following", STRING, NULLABLE),
        comment("Reflects whether the configuration file of this unit has been loaded"),
        field("LoadState", STRING, NULLABLE),
        comment("Reflects whether the unit is currently active or not"),
        field("ActiveState", STRING, NULLABLE),
        comment("Reflects whether the unit is currently frozen or not"),
        field("FreezerState", STRING, NULLABLE),
        comment("Reflect more fine-grained state that is unit-type-specific"),
        field("SubState", STRING, NULLABLE),
        comment("Reflects the install state of the unit file"),
        field("UnitFileState", STRING, NULLABLE),
        comment("Timestamp when the firmware first began execution"),
        field_by_type("StateChangeTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the unit entered active state"),
        field_by_type("ActiveEnterTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the unit exited active state"),
        field_by_type("ActiveExitTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the unit entered inactive state"),
        field_by_type("InactiveEnterTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the unit exited inactive state"),
        field_by_type("InactiveExitTimestamp", "Timestamp", NULLABLE),
        comment("Reflects whether the unit can be started or not"),
        field("CanStart", BOOL, NULLABLE),
        comment("Reflects whether the unit can be stopped or not"),
        field("CanStop", BOOL, NULLABLE),
        comment("Reflects whether the unit can be reloaded or not"),
        field("CanReload", BOOL, NULLABLE),
        comment("Reflects whether the unit may be started in isolation mode"),
        field("CanIsolate", BOOL, NULLABLE),
        comment("Returns which unit resources can be cleaned up"),
        field("CanClean", STRING, ARRAY | NULLABLE),
        comment("Whether the unit supports the freeze operation"),
        field("CanFreeze", BOOL, NULLABLE),
        comment("Whether the unit supports live mounting"),
        field("CanLiveMount", BOOL, NULLABLE),
        comment(
            "The job ID of the job currently scheduled or being executed for this unit, if there is any.",
        ),
        field("JobId", INT, NULLABLE),
        comment(
            "Whether the configuration file this unit is loaded from (i.e. FragmentPath or SourcePath) has changed since the configuration was read and hence whether a configuration reload is recommended",
        ),
        field("NeedDaemonReload", BOOL, NULLABLE),
        comment(
            "Condition result of the last time the configured conditions of this unit were checked",
        ),
        field("ConditionResult", BOOL, NULLABLE),
        comment("Assert result of the last time the configured asserts of this unit were checked"),
        field("AssertResult", BOOL, NULLABLE),
        comment("The last time the configured conditions of the unit have been checked"),
        field_by_type("ConditionTimestamp", "Timestamp", NULLABLE),
        comment("The last time the configured asserts of the unit have been checked"),
        field_by_type("AssertTimestamp", "Timestamp", NULLABLE),
        comment("Current invocation ID"),
        field("InvocationID", STRING, NULLABLE),
        comment("Reflects whether the unit has been marked for reload, restart, etc."),
        field("Markers", STRING, ARRAY | NULLABLE),
        comment("Provides details about why a unit was activated"),
        field_by_type("ActivationDetails", "ActivationDetails", ARRAY | NULLABLE),
        comment("The cgroup runtime of the unit"),
        field_by_type("CGroup", "CGroupRuntime", NULLABLE),
        comment("The automount runtime of the unit"),
        field_by_type("Automount", "AutomountRuntime", NULLABLE),
        comment("The mount runtime of the unit"),
        field_by_type("Mount", "MountRuntime", NULLABLE),
        comment("The path runtime of the unit"),
        field_by_type("Path", "PathRuntime", NULLABLE),
        comment("The scope runtime of the unit"),
        field_by_type("Scope", "ScopeRuntime", NULLABLE),
        comment("The service runtime of the unit"),
        field_by_type("Service", "ServiceRuntime", NULLABLE),
        comment("The socket runtime of the unit"),
        field_by_type("Socket", "SocketRuntime", NULLABLE),
        comment("The swap runtime of the unit"),
        field_by_type("Swap", "SwapRuntime", NULLABLE),
        comment("The timer runtime of the unit"),
        field_by_type("Timer", "TimerRuntime", NULLABLE),
    ],
);

pub const METHOD_LIST: Symbol = method_full(
    "List",
    SUPPORTS_MORE,
    &[
        comment("If non-null the name of a unit."),
        input("name", STRING, NULLABLE),
        comment("If non-null the PID of a unit. Special value 0 means to take pid of the caller."),
        input_by_type("pid", "ProcessId", NULLABLE),
        comment("If non-null the cgroup of a unit"),
        input("cgroup", STRING, NULLABLE),
        comment("If non-null the invocation ID of a unit"),
        input("invocationID", STRING, NULLABLE),
        comment("Configuration of the unit"),
        output_by_type("context", "UnitContext", 0),
        comment("Runtime information of the unit"),
        output_by_type("runtime", "UnitRuntime", 0),
    ],
);

pub const ERROR_NO_SUCH_UNIT: Symbol = error("NoSuchUnit", &[field("parameter", STRING, NULLABLE)]);

pub const ERROR_ONLY_BY_DEPENDENCY: Symbol = error("OnlyByDependency", &[]);

pub const ERROR_D_BUS_SHUTTING_DOWN: Symbol = error("DBusShuttingDown", &[]);

pub const ERROR_UNIT_MASKED: Symbol = error("UnitMasked", &[]);

pub const ERROR_UNIT_ERROR: Symbol = error("UnitError", &[]);

pub const ERROR_PROPERTY_NOT_SUPPORTED: Symbol = error(
    "PropertyNotSupported",
    &[field("property", STRING, NULLABLE)],
);

pub const ERROR_UNIT_EXISTS: Symbol = error("UnitExists", &[]);

pub const ERROR_UNIT_TYPE_NOT_SUPPORTED: Symbol = error("UnitTypeNotSupported", &[]);

pub const ERROR_BAD_UNIT_SETTING: Symbol = error("BadUnitSetting", &[]);

pub const METHOD_START_TRANSIENT: Symbol = method_full(
    "StartTransient",
    SUPPORTS_MORE,
    &[
        comment(
            "Unit context. Must include ID (the unit name). Only the subset of fields settable at creation time is accepted; supplying any other field returns PropertyNotSupported.",
        ),
        input_by_type("context", "UnitContext", 0),
        comment("Job mode. Defaults to replace."),
        input_by_type("mode", "JobMode", NULLABLE),
        comment(
            "If true and 'more' is set, stream job state change notifications. Defaults to false.",
        ),
        input("notifyJobChanges", BOOL, NULLABLE),
        comment(
            "If true and 'more' is set, stream unit runtime notifications on state changes. Defaults to false.",
        ),
        input("notifyUnitChanges", BOOL, NULLABLE),
        comment("Unit context. Set in the final reply."),
        output_by_type("context", "UnitContext", NULLABLE),
        comment(
            "Unit runtime state. Set in the final reply and in intermediate streaming notifications when notifyUnitChanges is true.",
        ),
        output_by_type("runtime", "UnitRuntime", NULLABLE),
        comment(
            "The job that was enqueued. Always set in the final streaming reply; also included in intermediate streaming notifications when notifyJobChanges is true.",
        ),
        output_by_type("job", "Job", NULLABLE),
    ],
);

pub const METHOD_SET_PROPERTIES: Symbol = method(
    "SetProperties",
    &[
        comment("The name of the unit to operate on."),
        input("name", STRING, 0),
        comment(
            "Whether to apply the change ephemerally or persistently. Currently only true is supported.",
        ),
        input("runtime", BOOL, 0),
        comment("The runtime properties to set."),
        input_by_type("properties", "UnitRuntime", 0),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_UNIT: Interface = interface(
    "io.systemd.Unit",
    &[
        symbol_comment("List units"),
        METHOD_LIST,
        symbol_comment("Set unit properties"),
        METHOD_SET_PROPERTIES,
        symbol_comment("Create a transient unit and start it"),
        METHOD_START_TRANSIENT,
        TYPE_RATE_LIMIT,
        symbol_comment("An object to represent a unit's conditions"),
        TYPE_CONDITION,
        symbol_comment("An object to represent a unit's context"),
        TYPE_UNIT_CONTEXT,
        symbol_comment("An object to represent a unit's runtime information"),
        TYPE_UNIT_RUNTIME,
        symbol_comment(
            "A timestamp object consisting of both CLOCK_REALTIME and CLOCK_MONOTONIC timestamps",
        ),
        TYPE_TIMESTAMP,
        symbol_comment("An object to represent a unit's activation details"),
        TYPE_ACTIVATION_DETAILS,
        symbol_comment("An object for referencing UNIX processes"),
        TYPE_PROCESS_ID,
        TYPE_C_GROUP_DEVICE_POLICY,
        TYPE_MANAGED_OOM_MODE,
        TYPE_MANAGED_OOM_PREFERENCE,
        TYPE_C_GROUP_PRESSURE_WATCH,
        TYPE_C_GROUP_TASKS_MAX,
        TYPE_C_GROUP_IO_DEVICE_WEIGHT,
        TYPE_C_GROUP_IO_DEVICE_LIMIT,
        TYPE_C_GROUP_IO_DEVICE_LATENCY,
        TYPE_C_GROUP_ADDRESS_PREFIX,
        TYPE_C_GROUP_SOCKET_BIND,
        TYPE_C_GROUP_RESTRICT_NETWORK_INTERFACES,
        TYPE_C_GROUP_NFT_SET,
        TYPE_C_GROUP_BPF_PROGRAM,
        TYPE_C_GROUP_CONTROLLER,
        TYPE_C_GROUP_DEVICE_ALLOW,
        TYPE_CPU_SET_PARTITION,
        symbol_comment("CGroup context of a unit"),
        TYPE_C_GROUP_CONTEXT,
        symbol_comment("CGroup runtime of a unit"),
        TYPE_C_GROUP_RUNTIME,
        TYPE_EXEC_INPUT_TYPE,
        TYPE_EXEC_OUTPUT_TYPE,
        TYPE_EXEC_UTMP_MODE,
        TYPE_EXEC_PRESERVE_MODE,
        TYPE_EXEC_KEYRING_MODE,
        TYPE_MEMORY_THP,
        TYPE_PROTECT_PROC,
        TYPE_PROC_SUBSET,
        TYPE_PROTECT_SYSTEM,
        TYPE_PROTECT_HOME,
        TYPE_PRIVATE_TMP,
        TYPE_PRIVATE_USERS,
        TYPE_PROTECT_HOSTNAME,
        TYPE_PROTECT_CONTROL_GROUPS,
        TYPE_PRIVATE_PI_DS,
        TYPE_PRIVATE_BPF,
        TYPE_CPU_SCHEDULING_POLICY,
        TYPE_IO_SCHEDULING_CLASS,
        TYPE_NUMA_POLICY,
        TYPE_MOUNT_PROPAGATION_FLAG,
        TYPE_WORKING_DIRECTORY,
        TYPE_PARTITION_MOUNT_OPTIONS,
        TYPE_BIND_PATH,
        TYPE_MOUNT_IMAGE,
        TYPE_EXTENSION_IMAGE,
        TYPE_SE_LINUX_CONTEXT,
        TYPE_APP_ARMOR_PROFILE,
        TYPE_SMACK_PROCESS_LABEL,
        TYPE_RESOURCE_LIMIT,
        TYPE_RESOURCE_LIMIT_TABLE,
        TYPE_CPU_AFFINITY,
        TYPE_EXEC_DIRECTORY_QUOTA,
        TYPE_EXEC_DIRECTORY_PATH,
        TYPE_EXEC_DIRECTORY,
        TYPE_TEMPORARY_FILESYSTEM,
        TYPE_ADDRESS_FAMILY_LIST,
        TYPE_FILESYSTEM_LIST,
        TYPE_SYSTEM_CALL_LIST,
        TYPE_ENVIRONMENT_FILE,
        TYPE_LOG_FILTER_PATTERN,
        TYPE_LOAD_CREDENTIAL,
        TYPE_IMPORT_CREDENTIAL,
        TYPE_SET_CREDENTIAL,
        symbol_comment("Exec context of a unit"),
        TYPE_EXEC_CONTEXT,
        TYPE_KILL_MODE,
        TYPE_KILL_CONTEXT,
        TYPE_AUTOMOUNT_CONTEXT,
        TYPE_AUTOMOUNT_RESULT,
        TYPE_AUTOMOUNT_RUNTIME,
        TYPE_EXEC_COMMAND,
        TYPE_EXEC_COMMAND_STATUS,
        TYPE_MOUNT_CONTEXT,
        TYPE_MOUNT_RESULT,
        TYPE_MOUNT_RUNTIME,
        TYPE_PATH_TYPE,
        TYPE_PATH_SPEC,
        TYPE_PATH_CONTEXT,
        TYPE_PATH_RESULT,
        TYPE_PATH_RUNTIME,
        TYPE_OOM_POLICY,
        TYPE_SCOPE_CONTEXT,
        TYPE_SCOPE_RESULT,
        TYPE_SCOPE_RUNTIME,
        TYPE_SOCKET_BIND_I_PV6_ONLY,
        TYPE_SOCKET_TIMESTAMPING,
        TYPE_SOCKET_DEFER_TRIGGER,
        TYPE_SOCKET_LISTEN,
        TYPE_SOCKET_CONTEXT,
        TYPE_SOCKET_RESULT,
        TYPE_SOCKET_RUNTIME,
        TYPE_SWAP_CONTEXT,
        TYPE_SWAP_RESULT,
        TYPE_SWAP_RUNTIME,
        TYPE_TIMER_BASE,
        TYPE_TIMER_SPEC,
        TYPE_TIMER_CONTEXT,
        TYPE_TIMER_RESULT,
        TYPE_TIMER_RUNTIME,
        TYPE_COLLECT_MODE,
        TYPE_EMERGENCY_ACTION,
        TYPE_EXIT_STATUS_SET,
        TYPE_NOTIFY_ACCESS,
        TYPE_OPEN_FILE,
        symbol_comment("Service-specific context"),
        TYPE_SERVICE_CONTEXT,
        TYPE_SERVICE_EXIT_TYPE,
        TYPE_SERVICE_RESTART,
        TYPE_SERVICE_RESTART_MODE,
        TYPE_SERVICE_RESULT,
        TYPE_SERVICE_RUNTIME,
        TYPE_SERVICE_TIMEOUT_FAILURE_MODE,
        symbol_comment("Service type"),
        TYPE_SERVICE_TYPE,
        symbol_comment("Job mode"),
        TYPE_JOB_MODE,
        symbol_comment("Job type (defined in io.systemd.Job)"),
        TYPE_JOB_TYPE,
        symbol_comment("Job state (defined in io.systemd.Job)"),
        TYPE_JOB_STATE,
        symbol_comment("Job result (defined in io.systemd.Job)"),
        TYPE_JOB_RESULT,
        symbol_comment("A job object (defined in io.systemd.Job)"),
        TYPE_JOB,
        symbol_comment("No matching unit found"),
        ERROR_NO_SUCH_UNIT,
        symbol_comment("The unit is masked"),
        ERROR_UNIT_MASKED,
        symbol_comment("Unit is in a fatal error state"),
        ERROR_UNIT_ERROR,
        symbol_comment(
            "The named property cannot be set (via SetProperties() or at creation time via StartTransient())",
        ),
        ERROR_PROPERTY_NOT_SUPPORTED,
        symbol_comment("Job for the unit may only be enqueued by dependencies"),
        ERROR_ONLY_BY_DEPENDENCY,
        symbol_comment("A unit that requires D-Bus cannot be started as D-Bus is shutting down"),
        ERROR_D_BUS_SHUTTING_DOWN,
        symbol_comment("A unit with this name already exists"),
        ERROR_UNIT_EXISTS,
        symbol_comment("This unit type does not support transient units"),
        ERROR_UNIT_TYPE_NOT_SUPPORTED,
        symbol_comment("The unit file content contains invalid settings"),
        ERROR_BAD_UNIT_SETTING,
    ],
);
