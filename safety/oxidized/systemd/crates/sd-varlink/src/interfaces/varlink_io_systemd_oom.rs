use super::varlink_idl_common::TYPE_MANAGED_OOM_MODE;
use crate::idl::*;

pub const TYPE_CONTROL_GROUP: Symbol = struct_type(
    "ControlGroup",
    &[
        field_by_type("mode", "ManagedOOMMode", 0),
        field("path", STRING, 0),
        field("property", STRING, 0),
        field("limit", INT, NULLABLE),
        field("duration", INT, NULLABLE),
        field("rules", STRING, ARRAY | NULLABLE),
    ],
);

pub const METHOD_REPORT_MANAGED_OOMC_GROUPS: Symbol = method(
    "ReportManagedOOMCGroups",
    &[input_by_type("cgroups", "ControlGroup", ARRAY)],
);

pub static VL_INTERFACE_IO_SYSTEMD_OOM: Interface = interface(
    "io.systemd.oom",
    &[
        TYPE_MANAGED_OOM_MODE,
        METHOD_REPORT_MANAGED_OOMC_GROUPS,
        TYPE_CONTROL_GROUP,
    ],
);
