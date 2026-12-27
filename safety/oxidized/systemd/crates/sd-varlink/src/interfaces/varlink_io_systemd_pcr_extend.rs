use crate::idl::*;

pub const TYPE_EVENT_TYPE: Symbol = enum_type(
    "EventType",
    &[
        enum_value("phase"),
        enum_value("filesystem"),
        enum_value("volume_key"),
        enum_value("machine_id"),
        enum_value("product_id"),
        enum_value("keyslot"),
        enum_value("nvpcr_init"),
        enum_value("nvpcr_separator"),
        enum_value("dm_verity"),
        enum_value("imds_userdata"),
    ],
);

pub const METHOD_EXTEND: Symbol = method(
    "Extend",
    &[
        comment(
            "PCR number to extend, in range of 0…23. Either this or 'nvpcr' must be specified, not both, not neither.",
        ),
        input("pcr", INT, NULLABLE),
        comment(
            "NvPCR to extend, identified by a string. Either this or 'pcr' must be specified, not both, not neither.",
        ),
        input("nvpcr", STRING, NULLABLE),
        comment(
            "Text string to measure. (Specify either this, or the 'data' field below, not both)",
        ),
        input("text", STRING, NULLABLE),
        comment(
            "Binary data to measure, encoded in Base64. (Specify either this, or the 'text' field above, not both)",
        ),
        input("data", STRING, NULLABLE),
        comment(
            "HMAC key, encoded in Base64. When set, the HMAC of the measured data keyed by this secret is extended rather than a plain hash.",
        ),
        input("secret", STRING, NULLABLE),
        comment(
            "Event type to include in the (userspace) event log). This is optional, and mostly for debugging.",
        ),
        input_by_type("eventType", "EventType", NULLABLE),
    ],
);

pub const ERROR_NO_SUCH_NV_PCR: Symbol = error("NoSuchNvPCR", &[]);

pub const ERROR_NV_PCR_SPACE_EXHAUSTED: Symbol = error("NvPCRSpaceExhausted", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_PCR_EXTEND: Interface = interface(
    "io.systemd.PCRExtend",
    &[
        interface_comment("TPM PCR Extension APIs"),
        symbol_comment("Measure some text or binary data into a PCR"),
        METHOD_EXTEND,
        symbol_comment("Event type to store in event log"),
        TYPE_EVENT_TYPE,
        ERROR_NO_SUCH_NV_PCR,
        symbol_comment("Space for NV indexes/NvPCRs exhausted, cannot measure."),
        ERROR_NV_PCR_SPACE_EXHAUSTED,
    ],
);
