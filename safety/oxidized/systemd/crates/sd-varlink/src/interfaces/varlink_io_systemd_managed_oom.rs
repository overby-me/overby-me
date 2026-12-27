use super::varlink_idl_common::TYPE_MANAGED_OOM_MODE;
use super::varlink_io_systemd_oom::TYPE_CONTROL_GROUP;
use crate::idl::*;

pub const METHOD_SUBSCRIBE_MANAGED_OOMC_GROUPS: Symbol = method_full(
    "SubscribeManagedOOMCGroups",
    SUPPORTS_MORE,
    &[output_by_type("cgroups", "ControlGroup", ARRAY)],
);

pub const ERROR_SUBSCRIPTION_TAKEN: Symbol = error("SubscriptionTaken", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_MANAGED_OOM: Interface = interface(
    "io.systemd.ManagedOOM",
    &[
        TYPE_MANAGED_OOM_MODE,
        METHOD_SUBSCRIBE_MANAGED_OOMC_GROUPS,
        TYPE_CONTROL_GROUP,
        ERROR_SUBSCRIPTION_TAKEN,
    ],
);
