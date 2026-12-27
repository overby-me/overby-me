use super::varlink_idl_common::TYPE_C_GROUP_PRESSURE_WATCH;
use super::varlink_idl_common::TYPE_EMERGENCY_ACTION;
use super::varlink_idl_common::TYPE_EXEC_OUTPUT_TYPE;
use super::varlink_idl_common::TYPE_OOM_POLICY;
use super::varlink_idl_common::TYPE_RATE_LIMIT;
use super::varlink_idl_common::TYPE_RESOURCE_LIMIT;
use super::varlink_idl_common::TYPE_RESOURCE_LIMIT_TABLE;
use super::varlink_idl_common::TYPE_TIMESTAMP;
use crate::idl::*;

pub const TYPE_LOG_TARGET: Symbol = enum_type(
    "LogTarget",
    &[
        enum_value("console"),
        enum_value("kmsg"),
        enum_value("journal"),
        enum_value("syslog"),
        enum_value("console_prefixed"),
        enum_value("journal_or_kmsg"),
        enum_value("syslog_or_kmsg"),
        enum_value("auto"),
        enum_value("null"),
    ],
);

pub const TYPE_LOG_LEVEL_STRUCT: Symbol = struct_type(
    "LogLevelStruct",
    &[
        comment("'console' target log level"),
        field("console", STRING, 0),
        comment("'kmsg' target log level"),
        field("kmsg", STRING, 0),
        comment("'syslog' target log level"),
        field("syslog", STRING, 0),
        comment("'journal' target log level"),
        field("journal", STRING, 0),
    ],
);

pub const TYPE_MANAGER_CONTEXT: Symbol = struct_type(
    "ManagerContext",
    &[
        comment(man!("systemd-system.conf.html#LogColor=")),
        field("ShowStatus", BOOL, 0),
        comment(man!("systemd-system.conf.html#LogColor=")),
        field_by_type("LogLevel", "LogLevelStruct", 0),
        comment(man!("systemd-system.conf.html#LogColor=")),
        field_by_type("LogTarget", "LogTarget", 0),
        comment(man!("systemd-system.conf.html#ManagerEnvironment=")),
        field("Environment", STRING, ARRAY | NULLABLE),
        comment(man!("systemd-system.conf.html#DefaultStandardOutput=")),
        field_by_type("DefaultStandardOutput", "ExecOutputType", 0),
        comment(man!("systemd-system.conf.html#DefaultStandardError=")),
        field_by_type("DefaultStandardError", "ExecOutputType", 0),
        comment(man!("systemd-system.conf.html#ServiceWatchdogs=")),
        field("ServiceWatchdogs", BOOL, 0),
        comment(man!("systemd-system.conf.html#DefaultTimerAccuracySec=")),
        field("DefaultTimerAccuracyUSec", INT, 0),
        comment(man!("systemd-system.conf.html#DefaultTimeoutStartSec=")),
        field("DefaultTimeoutStartUSec", INT, 0),
        comment(man!("systemd-system.conf.html#DefaultTimeoutStopSec=")),
        field("DefaultTimeoutStopUSec", INT, 0),
        comment(man!("systemd-system.conf.html#DefaultTimeoutAbortSec=")),
        field("DefaultTimeoutAbortUSec", INT, 0),
        comment(man!("systemd-system.conf.html#DefaultDeviceTimeoutSec=")),
        field("DefaultDeviceTimeoutUSec", INT, 0),
        comment(man!("systemd-system.conf.html#DefaultRestartSec=")),
        field("DefaultRestartUSec", INT, 0),
        comment(man!("systemd-system.conf.html#DefaultStartLimit=")),
        field_by_type("DefaultStartLimit", "RateLimit", NULLABLE),
        comment(man!("systemd-system.conf.html#DefaultIOAccounting=")),
        field("DefaultIOAccounting", BOOL, 0),
        comment(man!("systemd-system.conf.html#DefaultIPAccounting=")),
        field("DefaultIPAccounting", BOOL, 0),
        comment(man!("systemd-system.conf.html#DefaultMemoryAccounting=")),
        field("DefaultMemoryAccounting", BOOL, 0),
        comment(man!("systemd-system.conf.html#DefaultTasksAccounting=")),
        field("DefaultTasksAccounting", BOOL, 0),
        comment(man!("systemd-system.conf.html#DefaultLimitCPU=")),
        field_by_type("DefaultLimits", "ResourceLimitTable", 0),
        comment(man!("systemd-system.conf.html#DefaultTasksMax=")),
        field("DefaultTasksMax", INT, 0),
        comment(man!(
            "systemd-system.conf.html#DefaultMemoryPressureThresholdUSec="
        )),
        field("DefaultMemoryPressureThresholdUSec", INT, 0),
        comment(man!("systemd-system.conf.html#DefaultMemoryPressureWatch=")),
        field_by_type("DefaultMemoryPressureWatch", "CGroupPressureWatch", 0),
        comment(man!(
            "systemd-system.conf.html#DefaultCPUPressureThresholdUSec="
        )),
        field("DefaultCPUPressureThresholdUSec", INT, 0),
        comment(man!("systemd-system.conf.html#DefaultCPUPressureWatch=")),
        field_by_type("DefaultCPUPressureWatch", "CGroupPressureWatch", 0),
        comment(man!(
            "systemd-system.conf.html#DefaultIOPressureThresholdUSec="
        )),
        field("DefaultIOPressureThresholdUSec", INT, 0),
        comment(man!("systemd-system.conf.html#DefaultIOPressureWatch=")),
        field_by_type("DefaultIOPressureWatch", "CGroupPressureWatch", 0),
        comment(man!("systemd-system.conf.html#RuntimeWatchdogSec=")),
        field("RuntimeWatchdogUSec", INT, NULLABLE),
        comment(man!("systemd-system.conf.html#RebootWatchdogSec=")),
        field("RebootWatchdogUSec", INT, NULLABLE),
        comment(man!("systemd-system.conf.html#KExecWatchdogSec=")),
        field("KExecWatchdogUSec", INT, NULLABLE),
        comment(man!("systemd-system.conf.html#RuntimeWatchdogPreSec=")),
        field("RuntimeWatchdogPreUSec", INT, NULLABLE),
        comment(man!("systemd-system.conf.html#RuntimeWatchdogPreGovernor=")),
        field("RuntimeWatchdogPreGovernor", STRING, NULLABLE),
        comment(man!("systemd-system.conf.html#WatchdogDevice=")),
        field("WatchdogDevice", STRING, NULLABLE),
        comment(man!("systemd-system.conf.html#TimerSlackNSec=")),
        field("TimerSlackNSec", INT, 0),
        comment(man!("systemd-system.conf.html#DefaultOOMPolicy=")),
        field_by_type("DefaultOOMPolicy", "OOMPolicy", 0),
        comment(man!("systemd-system.conf.html#DefaultOOMScoreAdjust=")),
        field("DefaultOOMScoreAdjust", INT, 0),
        comment(man!("systemd-system.conf.html#DefaultRestrictSUIDSGID=")),
        field("DefaultRestrictSUIDSGID", BOOL, 0),
        comment(man!("systemd-system.conf.html#CtrlAltDelBurstAction=")),
        field_by_type("CtrlAltDelBurstAction", "EmergencyAction", 0),
        comment("The console on which systemd asks for confirmation when spawning processes"),
        field("ConfirmSpawn", STRING, NULLABLE),
        comment("Root of the control group hierarchy that the manager is running in"),
        field("ControlGroup", STRING, NULLABLE),
        comment(man!(
            "systemd-system.conf.html#DefaultMemoryZSwapWriteback="
        )),
        field("DefaultMemoryZSwapWriteback", BOOL, 0),
    ],
);

pub const TYPE_MANAGER_RUNTIME: Symbol = struct_type(
    "ManagerRuntime",
    &[
        comment("The version string of the running systemd instance"),
        field("Version", STRING, 0),
        comment("A short ID string describing the architecture the systemd instance is running on"),
        field("Architecture", STRING, 0),
        comment("The features that have been enabled and disabled for this build"),
        field("Features", STRING, 0),
        comment("An array of strings describing the taints applied to the running system"),
        field("Taints", STRING, ARRAY | NULLABLE),
        comment("The unit search path"),
        field("UnitPath", STRING, ARRAY),
        comment("A short ID string describing the virtualization technology the system runs in"),
        field("Virtualization", STRING, 0),
        comment(
            "A short ID string describing the confidential virtualization technology the system runs in",
        ),
        field("ConfidentialVirtualization", STRING, 0),
        comment("Timestamp when the firmware first began execution"),
        field_by_type("FirmwareTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the boot loader first began execution"),
        field_by_type("LoaderTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the kernel first began execution"),
        field_by_type("KernelTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the initrd first began execution"),
        field_by_type("InitRDTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the initrd first began execution"),
        field_by_type("UserspaceTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the system finished booting up"),
        field_by_type("FinishTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when shutdown began, i.e. when units started to be stopped"),
        field_by_type("ShutdownStartTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when all units finished stopping during shutdown"),
        field_by_type("ShutdownFinishTimestamp", "Timestamp", NULLABLE),
        comment(
            "Timestamp when the previous boot began stopping units, restored across a kexec-based live update",
        ),
        field_by_type("PreviousShutdownStartTimestamp", "Timestamp", NULLABLE),
        comment(
            "Timestamp when the previous boot finished stopping units, restored across a kexec-based live update",
        ),
        field_by_type("PreviousShutdownFinishTimestamp", "Timestamp", NULLABLE),
        comment(
            "Timestamp when systemd-shutdown began execution during the previous boot, restored across a kexec-based live update",
        ),
        field_by_type("PreviousShutdownLateStartTimestamp", "Timestamp", NULLABLE),
        comment(
            "Timestamp when systemd-shutdown was about to kexec into the current kernel, restored across a kexec-based live update",
        ),
        field_by_type("PreviousShutdownLateFinishTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the manager started uploading security policies to the kernel"),
        field_by_type("SecurityStartTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the manager finished uploading security policies to the kernel"),
        field_by_type("SecurityFinishTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the manager started executing generators"),
        field_by_type("GeneratorsStartTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the manager finished executing generators"),
        field_by_type("GeneratorsFinishTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the manager first started loading units"),
        field_by_type("UnitsLoadStartTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the manager first finished loading units"),
        field_by_type("UnitsLoadFinishTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the manager last started loading units"),
        field_by_type("UnitsLoadTimestamp", "Timestamp", NULLABLE),
        comment(
            "Timestamp when the manager started uploading security policies to the kernel in the initrd",
        ),
        field_by_type("InitRDSecurityStartTimestamp", "Timestamp", NULLABLE),
        comment(
            "Timestamp when the manager finished uploading security policies to the kernel in the initrd",
        ),
        field_by_type("InitRDSecurityFinishTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the manager started executing generators in the initrd"),
        field_by_type("InitRDGeneratorsStartTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the manager finished executing generators in the initrd"),
        field_by_type("InitRDGeneratorsFinishTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the manager first started loading units in the initrd"),
        field_by_type("InitRDUnitsLoadStartTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the manager first finished loading units in the initrd"),
        field_by_type("InitRDUnitsLoadFinishTimestamp", "Timestamp", NULLABLE),
        comment("The amount of unique unit names currently loaded"),
        field("NNames", INT, 0),
        comment("The amount of failed units"),
        field("NFailedUnits", INT, 0),
        comment("The amount of currently queued jobs"),
        field("NJobs", INT, 0),
        comment("The total amount of queued jobs"),
        field("NInstalledJobs", INT, 0),
        comment("The total amount of failed jobs"),
        field("NFailedJobs", INT, 0),
        comment("IDs of transactions that encountered ordering cycle"),
        field("TransactionsWithOrderingCycle", INT, ARRAY | NULLABLE),
        comment("Boot progress as a floating point value between 0.0 and 1.0"),
        field("Progress", FLOAT, 0),
        comment("Timestamp when the hardware watchdog was last pinged"),
        field_by_type("WatchdogLastPingTimestamp", "Timestamp", NULLABLE),
        comment("Current state of the system"),
        field("SystemState", STRING, 0),
        comment("Exit code of the manager"),
        field("ExitCode", INT, 0),
        comment("Encodes how many soft-reboots were successfully completed"),
        field("SoftRebootsCount", INT, 0),
        comment(
            "Encodes how many consecutive kexec reboots were successfully completed since the last full boot. Zero if the Live Update Orchestrator is not available.",
        ),
        field("KExecCount", INT, 0),
        comment("Number of successfully completed configuration reloads"),
        field("ReloadCount", INT, 0),
    ],
);

pub const METHOD_DESCRIBE: Symbol = method(
    "Describe",
    &[
        comment("Configuration of the manager"),
        output_by_type("context", "ManagerContext", 0),
        comment("Runtime information of the manager"),
        output_by_type("runtime", "ManagerRuntime", 0),
    ],
);

pub const METHOD_REEXECUTE: Symbol = method("Reexecute", &[]);

pub const METHOD_RELOAD: Symbol = method("Reload", &[]);

pub const METHOD_ENQUEUE_MARKED_JOBS: Symbol = method_full(
    "EnqueueMarkedJobs",
    SUPPORTS_MORE,
    &[
        comment("Enqueued unit ID"),
        output("unitID", STRING, NULLABLE),
        comment("ID of enqueued job (if successful)"),
        output("jobID", INT, NULLABLE),
        comment("Varlink error ID (on failure)"),
        output("error", STRING, NULLABLE),
        comment("Job enqueue error message (on failure)"),
        output("errorMessage", STRING, NULLABLE),
    ],
);

pub const METHOD_POWER_OFF: Symbol = method("PowerOff", &[]);

pub const METHOD_REBOOT: Symbol = method("Reboot", &[]);

pub const METHOD_HALT: Symbol = method("Halt", &[]);

pub const METHOD_K_EXEC: Symbol = method("KExec", &[]);

pub const METHOD_SOFT_REBOOT: Symbol = method(
    "SoftReboot",
    &[
        comment("New root directory for the soft reboot"),
        input("root", STRING, NULLABLE),
    ],
);

pub const ERROR_RATE_LIMIT_REACHED: Symbol = error("RateLimitReached", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_MANAGER: Interface = interface(
    "io.systemd.Manager",
    &[
        METHOD_DESCRIBE,
        symbol_comment("Reexecute the main manager process"),
        METHOD_REEXECUTE,
        symbol_comment("Reload the manager configuration"),
        METHOD_RELOAD,
        symbol_comment("Enqueue all marked jobs"),
        METHOD_ENQUEUE_MARKED_JOBS,
        symbol_comment("Power off the system"),
        METHOD_POWER_OFF,
        symbol_comment("Reboot the system"),
        METHOD_REBOOT,
        symbol_comment("Halt the system"),
        METHOD_HALT,
        symbol_comment("Reboot the system via kexec"),
        METHOD_K_EXEC,
        symbol_comment("Soft-reboot the userspace"),
        METHOD_SOFT_REBOOT,
        ERROR_RATE_LIMIT_REACHED,
        TYPE_MANAGER_CONTEXT,
        TYPE_MANAGER_RUNTIME,
        TYPE_TIMESTAMP,
        TYPE_RESOURCE_LIMIT,
        TYPE_RESOURCE_LIMIT_TABLE,
        TYPE_RATE_LIMIT,
        TYPE_LOG_LEVEL_STRUCT,
        TYPE_LOG_TARGET,
        TYPE_OOM_POLICY,
        TYPE_EXEC_OUTPUT_TYPE,
        TYPE_C_GROUP_PRESSURE_WATCH,
        TYPE_EMERGENCY_ACTION,
    ],
);
