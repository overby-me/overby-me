use crate::idl::*;

pub const METHOD_SET_TRACE: Symbol = method(
    "SetTrace",
    &[comment("Enable/disable."), input("enable", BOOL, 0)],
);

pub const METHOD_SET_CHILDREN_MAX: Symbol = method(
    "SetChildrenMax",
    &[
        comment(
            "The maximum number of child processes. When 0 is specified, the maximum is determined based on the system resources.",
        ),
        input("number", INT, 0),
    ],
);

pub const METHOD_SET_ENVIRONMENT: Symbol = method(
    "SetEnvironment",
    &[
        comment(
            "An array of global udev property assignments. Each string must be in KEY=VALUE style.",
        ),
        input("assignments", STRING, ARRAY),
    ],
);

pub const METHOD_REVERT: Symbol = method("Revert", &[]);

pub const METHOD_START_EXEC_QUEUE: Symbol = method("StartExecQueue", &[]);

pub const METHOD_STOP_EXEC_QUEUE: Symbol = method("StopExecQueue", &[]);

pub const METHOD_EXIT: Symbol = method("Exit", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_UDEV: Interface = interface(
    "io.systemd.Udev",
    &[
        interface_comment("An interface for controlling systemd-udevd."),
        symbol_comment("Enable/disable trace logging."),
        METHOD_SET_TRACE,
        symbol_comment("Sets the maximum number of child processes."),
        METHOD_SET_CHILDREN_MAX,
        symbol_comment("Sets the global udev properties."),
        METHOD_SET_ENVIRONMENT,
        symbol_comment("Revert previously set configurations."),
        METHOD_REVERT,
        symbol_comment("Starts processing of queued events."),
        METHOD_START_EXEC_QUEUE,
        symbol_comment("Stops processing of queued events."),
        METHOD_STOP_EXEC_QUEUE,
        symbol_comment(
            "Terminates systemd-udevd. This exists for backward compatibility. Please consider to use 'systemctl stop systemd-udevd.service'.",
        ),
        METHOD_EXIT,
    ],
);
