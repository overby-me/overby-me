use crate::idl::*;

pub const ERROR_DISCONNECTED: Symbol = error("Disconnected", &[]);

pub const ERROR_TIMED_OUT: Symbol = error("TimedOut", &[]);

pub const ERROR_PROTOCOL: Symbol = error("Protocol", &[]);

pub const ERROR_SYSTEM: Symbol = error(
    "System",
    &[
        comment(
            "The origin of this system error, typically 'linux' to indicate Linux error numbers.",
        ),
        field("origin", STRING, NULLABLE),
        comment("The Linux error name, i.e. ENOENT, EHWPOISON or similar."),
        field("errnoName", STRING, NULLABLE),
        comment("The numeric Linux error number. Typically the name is preferable, if specified."),
        field("errno", INT, NULLABLE),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD: Interface = interface(
    "io.systemd",
    &[
        symbol_comment(
            "Local error if a Varlink connection is disconnected (this never crosses the wire and is synthesized locally only).",
        ),
        ERROR_DISCONNECTED,
        symbol_comment(
            "A method call time-out has been reached (also synthesized locally, does not cross wire)",
        ),
        ERROR_TIMED_OUT,
        symbol_comment(
            "Some form of protocol error (also synthesized locally, does not cross wire)",
        ),
        ERROR_PROTOCOL,
        symbol_comment("A generic Linux system error (\"errno\"s)."),
        ERROR_SYSTEM,
    ],
);
