use crate::idl::*;

pub const METHOD_NOTIFY: Symbol = method(
    "Notify",
    &[
        comment("The cgroup which is going to be killed"),
        input("cgroup", STRING, 0),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_OOM_PREKILL: Interface = interface(
    "io.systemd.oom.Prekill",
    &[
        interface_comment("Prekill notifications from oomd"),
        symbol_comment("Notify about an imminent OOM kill"),
        METHOD_NOTIFY,
    ],
);
