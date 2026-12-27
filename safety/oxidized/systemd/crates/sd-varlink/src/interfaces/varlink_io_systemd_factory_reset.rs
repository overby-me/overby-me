use crate::idl::*;

pub const TYPE_FACTORY_RESET_MODE: Symbol = enum_type(
    "FactoryResetMode",
    &[
        comment("Factory reset is not supported on this OS."),
        enum_value("unsupported"),
        comment("Factory reset not requested."),
        enum_value("unspecified"),
        comment("Factory reset explicitly turned off."),
        enum_value("off"),
        comment("Factory reset is currently being executed."),
        enum_value("on"),
        comment("Factory reset has been completed during the current boot."),
        enum_value("complete"),
        comment("Factory reset has been requested for the next boot."),
        enum_value("pending"),
    ],
);

pub const METHOD_GET_FACTORY_RESET_MODE: Symbol = method(
    "GetFactoryResetMode",
    &[
        comment("The current factory reset mode"),
        output_by_type("mode", "FactoryResetMode", 0),
    ],
);

pub const METHOD_CAN_REQUEST_FACTORY_RESET: Symbol =
    method("CanRequestFactoryReset", &[output("supported", BOOL, 0)]);

pub static VL_INTERFACE_IO_SYSTEMD_FACTORY_RESET: Interface = interface(
    "io.systemd.FactoryReset",
    &[
        interface_comment("APIs to query factory reset status"),
        symbol_comment("Encodes the current factory reset status"),
        TYPE_FACTORY_RESET_MODE,
        symbol_comment("Report the current factory reset status"),
        METHOD_GET_FACTORY_RESET_MODE,
        symbol_comment(
            "Returns whether requesting a factory reset is available (by invoking the factory-reset.target unit).",
        ),
        METHOD_CAN_REQUEST_FACTORY_RESET,
    ],
);
