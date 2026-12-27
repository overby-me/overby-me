use crate::idl::*;

pub const METHOD_READ_EVENT_LOG: Symbol = method_full(
    "ReadEventLog",
    REQUIRES_MORE,
    &[output("record", OBJECT, 0)],
);

pub const TYPE_COMPONENT_VARIANT: Symbol = struct_type(
    "ComponentVariant",
    &[
        comment("The identifier of this component variant."),
        field("id", STRING, 0),
        comment("The path of the .pcrlock file that defines this variant."),
        field("path", STRING, 0),
    ],
);

pub const METHOD_LIST_COMPONENTS: Symbol = method_full(
    "ListComponents",
    REQUIRES_MORE,
    &[
        comment("The identifier of the component."),
        output("id", STRING, 0),
        comment("The variants defined for this component, each backed by a .pcrlock file."),
        output_by_type("variants", "ComponentVariant", ARRAY),
    ],
);

pub const METHOD_MAKE_POLICY: Symbol = method("MakePolicy", &[input("force", BOOL, NULLABLE)]);

pub const METHOD_REMOVE_POLICY: Symbol = method("RemovePolicy", &[]);

pub const TYPE_LOCK_CATEGORY: Symbol = enum_type(
    "LockCategory",
    &[
        comment("Firmware code measurements (PCRs 0, 2, 4)."),
        enum_value("firmwareCode"),
        comment("Firmware configuration measurements (PCRs 1, 3, 5)."),
        enum_value("firmwareConfig"),
        comment(
            "SecureBoot policy, i.e. the SecureBoot, PK, KEK, db and dbx EFI variables (PCR 7).",
        ),
        enum_value("secureBootPolicy"),
        comment(
            "SecureBoot authority measurements, i.e. the certificates used to validate the boot components (PCR 7).",
        ),
        enum_value("secureBootAuthority"),
    ],
);

pub const METHOD_LOCK: Symbol = method(
    "Lock",
    &[
        comment("The category of measurements to generate or remove a .pcrlock file for."),
        input_by_type("category", "LockCategory", 0),
        comment(
            "If true (the default), generate the .pcrlock file(s) for the selected category; if false, remove them again.",
        ),
        input("lock", BOOL, NULLABLE),
    ],
);

pub const ERROR_NO_CHANGE: Symbol = error("NoChange", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_PCR_LOCK: Interface = interface(
    "io.systemd.PCRLock",
    &[
        METHOD_READ_EVENT_LOG,
        symbol_comment(
            "A single variant of a .pcrlock component, i.e. one alternative the component may take, backed by a specific .pcrlock file.",
        ),
        TYPE_COMPONENT_VARIANT,
        symbol_comment(
            "Lists the defined .pcrlock components, streamed one component per reply. Must be called with the 'more' flag.",
        ),
        METHOD_LIST_COMPONENTS,
        METHOD_MAKE_POLICY,
        METHOD_REMOVE_POLICY,
        symbol_comment(
            "The category of measurements a .pcrlock file can be generated for or removed, as used by the Lock() method.",
        ),
        TYPE_LOCK_CATEGORY,
        symbol_comment(
            "Generates or removes the .pcrlock file(s) for the selected category of measurements. Generates (locks) them by default, or removes (unlocks) them if 'lock' is false.",
        ),
        METHOD_LOCK,
        ERROR_NO_CHANGE,
    ],
);
