use crate::idl::*;

pub const TYPE_RESOURCE: Symbol = struct_type(
    "Resource",
    &[
        field("transfer", STRING, 0),
        field("path", STRING, NULLABLE),
    ],
);

pub const METHOD_ON_COMPLETED_UPDATE: Symbol = method(
    "OnCompletedUpdate",
    &[
        input("component", STRING, NULLABLE),
        input("version", STRING, NULLABLE),
        input_by_type("resources", "Resource", ARRAY | NULLABLE),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_SYS_UPDATE_NOTIFY: Interface = interface(
    "io.systemd.SysUpdate.Notify",
    &[TYPE_RESOURCE, METHOD_ON_COMPLETED_UPDATE],
);
