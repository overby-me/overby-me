use crate::idl::*;

pub const METHOD_MUTE: Symbol = method_full(
    "Mute",
    REQUIRES_MORE,
    &[
        comment("Whether to mute the kernel's output to the console (defaults to true)."),
        input("kernel", BOOL, NULLABLE),
        comment("Whether to mute PID1's output to the console (defaults to true)."),
        input("pid1", BOOL, NULLABLE),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_MUTE_CONSOLE: Interface = interface(
    "io.systemd.MuteConsole",
    &[
        interface_comment("API for temporarily muting noisy output to the main kernel console"),
        symbol_comment("Mute kernel and PID 1 output to the main kernel console"),
        METHOD_MUTE,
    ],
);
