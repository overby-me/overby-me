use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const METHOD_POWER_OFF: Symbol = method(
    "PowerOff",
    &[
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("Skip active inhibitors and force the operation"),
        input("skipInhibitors", BOOL, NULLABLE),
    ],
);

pub const METHOD_REBOOT: Symbol = method(
    "Reboot",
    &[
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("Skip active inhibitors and force the operation"),
        input("skipInhibitors", BOOL, NULLABLE),
    ],
);

pub const METHOD_HALT: Symbol = method(
    "Halt",
    &[
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("Skip active inhibitors and force the operation"),
        input("skipInhibitors", BOOL, NULLABLE),
    ],
);

pub const METHOD_K_EXEC: Symbol = method(
    "KExec",
    &[
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("Skip active inhibitors and force the operation"),
        input("skipInhibitors", BOOL, NULLABLE),
    ],
);

pub const METHOD_SOFT_REBOOT: Symbol = method(
    "SoftReboot",
    &[
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("Skip active inhibitors and force the operation"),
        input("skipInhibitors", BOOL, NULLABLE),
    ],
);

pub const ERROR_ALREADY_IN_PROGRESS: Symbol = error("AlreadyInProgress", &[]);

pub const ERROR_BLOCKED_BY_INHIBITOR: Symbol = error(
    "BlockedByInhibitor",
    &[
        comment("Who is holding the inhibitor"),
        field("who", STRING, NULLABLE),
        comment("Why the inhibitor is held"),
        field("why", STRING, NULLABLE),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_SHUTDOWN: Interface = interface(
    "io.systemd.Shutdown",
    &[
        interface_comment("APIs for shutting down or rebooting the system."),
        symbol_comment("Power off the system"),
        METHOD_POWER_OFF,
        symbol_comment("Reboot the system"),
        METHOD_REBOOT,
        symbol_comment("Halt the system"),
        METHOD_HALT,
        symbol_comment("Reboot the system via kexec"),
        METHOD_K_EXEC,
        symbol_comment("Reboot userspace only"),
        METHOD_SOFT_REBOOT,
        symbol_comment("Another shutdown or sleep operation is already in progress"),
        ERROR_ALREADY_IN_PROGRESS,
        symbol_comment("Operation denied due to active block inhibitor"),
        ERROR_BLOCKED_BY_INHIBITOR,
    ],
);
