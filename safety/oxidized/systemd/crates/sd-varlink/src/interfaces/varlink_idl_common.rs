use crate::idl::*;

pub const TYPE_TIMESTAMP: Symbol = struct_type(
    "Timestamp",
    &[
        comment("Timestamp in µs in the CLOCK_REALTIME clock (wallclock)"),
        field("realtime", INT, NULLABLE),
        comment("Timestamp in µs in the CLOCK_MONOTONIC clock"),
        field("monotonic", INT, NULLABLE),
    ],
);

pub const TYPE_PROCESS_ID: Symbol = struct_type(
    "ProcessId",
    &[
        comment("Numeric UNIX PID value"),
        field("pid", INT, 0),
        comment("64bit inode number of pidfd if known"),
        field("pidfdId", INT, NULLABLE),
        comment("Boot ID of the system the inode number belongs to"),
        field("bootId", STRING, NULLABLE),
    ],
);

pub const TYPE_RATE_LIMIT: Symbol = struct_type(
    "RateLimit",
    &[
        comment("The ratelimit interval"),
        field("intervalUSec", INT, NULLABLE),
        comment("The ratelimit burst"),
        field("burst", INT, NULLABLE),
    ],
);

pub const TYPE_RESOURCE_LIMIT: Symbol = struct_type(
    "ResourceLimit",
    &[
        comment("The soft resource limit. RLIM_INFINITY is mapped to unset value"),
        field("soft", INT, NULLABLE),
        comment("The hard resource limit. RLIM_INFINITY is mapped to unset value"),
        field("hard", INT, NULLABLE),
    ],
);

pub const TYPE_RESOURCE_LIMIT_TABLE: Symbol = struct_type(
    "ResourceLimitTable",
    &[
        comment("See setrlimit(2) for details"),
        field_by_type("CPU", "ResourceLimit", NULLABLE),
        field_by_type("FSIZE", "ResourceLimit", NULLABLE),
        field_by_type("DATA", "ResourceLimit", NULLABLE),
        field_by_type("STACK", "ResourceLimit", NULLABLE),
        field_by_type("CORE", "ResourceLimit", NULLABLE),
        field_by_type("RSS", "ResourceLimit", NULLABLE),
        field_by_type("NOFILE", "ResourceLimit", NULLABLE),
        field_by_type("AS", "ResourceLimit", NULLABLE),
        field_by_type("NPROC", "ResourceLimit", NULLABLE),
        field_by_type("MEMLOCK", "ResourceLimit", NULLABLE),
        field_by_type("LOCKS", "ResourceLimit", NULLABLE),
        field_by_type("SIGPENDING", "ResourceLimit", NULLABLE),
        field_by_type("MSGQUEUE", "ResourceLimit", NULLABLE),
        field_by_type("NICE", "ResourceLimit", NULLABLE),
        field_by_type("RTPRIO", "ResourceLimit", NULLABLE),
        field_by_type("RTTIME", "ResourceLimit", NULLABLE),
    ],
);

pub const TYPE_EXEC_COMMAND: Symbol = struct_type(
    "ExecCommand",
    &[
        comment("Path"),
        field("path", STRING, 0),
        comment("Arguments"),
        field("arguments", STRING, ARRAY | NULLABLE),
        comment("Ignore failure of the command"),
        field("ignoreFailure", BOOL, NULLABLE),
        comment("Run with full privileges"),
        field("privileged", BOOL, NULLABLE),
        comment("Skip setuid handling"),
        field("noSetuid", BOOL, NULLABLE),
        comment("Skip environment variable expansion"),
        field("noEnvExpand", BOOL, NULLABLE),
        comment("Run via shell"),
        field("viaShell", BOOL, NULLABLE),
    ],
);

pub const TYPE_EXEC_COMMAND_STATUS: Symbol = struct_type(
    "ExecCommandStatus",
    &[
        comment("Process ID"),
        field_by_type("PID", "ProcessId", 0),
        comment("Timestamp when the process started"),
        field_by_type("StartTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the process exited"),
        field_by_type("ExitTimestamp", "Timestamp", NULLABLE),
        comment("Timestamp when the process was handed off to the executor"),
        field_by_type("HandoffTimestamp", "Timestamp", NULLABLE),
        comment("Termination reason (si_code): CLD_EXITED, CLD_KILLED, CLD_DUMPED"),
        field("Code", INT, NULLABLE),
        comment("Exit code or signal number (si_status), meaning depends on Code"),
        field("Status", INT, NULLABLE),
    ],
);

pub const TYPE_EXEC_OUTPUT_TYPE: Symbol = enum_type(
    "ExecOutputType",
    &[
        enum_value("inherit"),
        enum_value("null"),
        enum_value("tty"),
        enum_value("kmsg"),
        enum_value("kmsg_console"),
        enum_value("journal"),
        enum_value("journal_console"),
        enum_value("socket"),
        enum_value("fd"),
        enum_value("file"),
        enum_value("append"),
        enum_value("truncate"),
    ],
);

pub const TYPE_C_GROUP_PRESSURE_WATCH: Symbol = enum_type(
    "CGroupPressureWatch",
    &[
        enum_value("no"),
        enum_value("yes"),
        enum_value("auto"),
        enum_value("skip"),
    ],
);

pub const TYPE_MANAGED_OOM_MODE: Symbol =
    enum_type("ManagedOOMMode", &[enum_value("auto"), enum_value("kill")]);

pub const TYPE_OOM_POLICY: Symbol = enum_type(
    "OOMPolicy",
    &[
        enum_value("continue"),
        enum_value("stop"),
        enum_value("kill"),
    ],
);

pub const TYPE_EMERGENCY_ACTION: Symbol = enum_type(
    "EmergencyAction",
    &[
        enum_value("none"),
        enum_value("exit"),
        enum_value("exit_force"),
        enum_value("reboot"),
        enum_value("reboot_force"),
        enum_value("reboot_immediate"),
        enum_value("poweroff"),
        enum_value("poweroff_force"),
        enum_value("poweroff_immediate"),
        enum_value("soft_reboot"),
        enum_value("soft_reboot_force"),
        enum_value("kexec"),
        enum_value("kexec_force"),
        enum_value("halt"),
        enum_value("halt_force"),
        enum_value("halt_immediate"),
    ],
);
