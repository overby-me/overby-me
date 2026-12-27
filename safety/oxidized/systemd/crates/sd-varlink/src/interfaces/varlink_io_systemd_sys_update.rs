use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const TYPE_TARGET_CLASS: Symbol = enum_type(
    "TargetClass",
    &[
        comment("Container or machine managed by systemd-machined.service(8)."),
        enum_value("machine"),
        comment("Portable service."),
        enum_value("portable"),
        comment("System extension managed by systemd-sysext.service(8)."),
        enum_value("sysext"),
        comment("Configuration extension managed by systemd-confext.service(8)."),
        enum_value("confext"),
        comment("Host system."),
        enum_value("host"),
        comment("Component managed by systemd-sysupdate.service(8)."),
        enum_value("component"),
    ],
);

pub const TYPE_TARGET_IDENTIFIER: Symbol = struct_type(
    "TargetIdentifier",
    &[
        comment("Where the target was enumerated."),
        field_by_type("class", "TargetClass", 0),
        comment("Name of the target, unique within a class."),
        field("name", STRING, NULLABLE),
    ],
);

pub const TYPE_TARGET: Symbol = struct_type(
    "Target",
    &[
        comment("Identifier for the target."),
        field_by_type("id", "TargetIdentifier", 0),
    ],
);

pub const TYPE_FEATURE: Symbol = struct_type(
    "Feature",
    &[
        comment("Identifier for the feature."),
        field("id", STRING, 0),
        comment("A short human readable description of the feature."),
        field("description", STRING, NULLABLE),
        comment("URLs to documentation for the feature."),
        field("documentation", STRING, NULLABLE | ARRAY),
        comment("A URL to an AppStream catalog XML file describing the feature."),
        field("appStream", STRING, NULLABLE),
        comment("Whether the feature is enabled."),
        field("enabled", BOOL, 0),
        comment("Whether the feature is suggested for enablement."),
        field("suggested", BOOL, NULLABLE),
        comment(
            "Array of IDs of the transfers (including currently disabled ones) which are controlled by this feature.",
        ),
        field("transfers", STRING, NULLABLE | ARRAY),
    ],
);

pub const METHOD_LIST_FEATURES: Symbol = method(
    "ListFeatures",
    &[
        comment("Target to list features for."),
        input_by_type("target", "TargetIdentifier", 0),
        comment("The configured features."),
        output_by_type("features", "Feature", ARRAY),
    ],
);

pub const METHOD_CHECK_NEW: Symbol = method(
    "CheckNew",
    &[
        comment("Target to check for updates for."),
        input_by_type("target", "TargetIdentifier", 0),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("The version string for the new version which is available."),
        output("available", STRING, 0),
    ],
);

pub const METHOD_LIST_TARGETS: Symbol = method(
    "ListTargets",
    &[
        comment("The configured targets."),
        output_by_type("targets", "Target", ARRAY),
    ],
);

pub const ERROR_NO_UPDATE_NEEDED: Symbol = error("NoUpdateNeeded", &[]);

pub const ERROR_NO_SUCH_TARGET: Symbol = error("NoSuchTarget", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_SYS_UPDATE: Interface = interface(
    "io.systemd.SysUpdate",
    &[
        interface_comment("APIs to manage system updates"),
        symbol_comment("Show optional features"),
        METHOD_LIST_FEATURES,
        symbol_comment("Check if there’s a new version available"),
        METHOD_CHECK_NEW,
        symbol_comment("Show targets"),
        METHOD_LIST_TARGETS,
        symbol_comment("Class of a Target."),
        TYPE_TARGET_CLASS,
        symbol_comment(
            "Identifier for a component of the system (i.e. the host itself, a sysext, a confext, etc.) that can be updated by systemd-sysupdate(8).",
        ),
        TYPE_TARGET_IDENTIFIER,
        symbol_comment("Type containing a configured sysupdate target."),
        TYPE_TARGET,
        symbol_comment("Type containing a configured sysupdate feature."),
        TYPE_FEATURE,
        symbol_comment("Error indicating that no update is currently available to update to."),
        ERROR_NO_UPDATE_NEEDED,
        symbol_comment("Error indicating the specified target doesn’t exist"),
        ERROR_NO_SUCH_TARGET,
    ],
);
