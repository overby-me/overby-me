use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const TYPE_IMAGE_CLASS: Symbol =
    enum_type("ImageClass", &[enum_value("sysext"), enum_value("confext")]);

pub const TYPE_IMAGE_TYPE: Symbol = enum_type(
    "ImageType",
    &[
        enum_value("directory"),
        enum_value("subvolume"),
        enum_value("raw"),
        enum_value("block"),
        enum_value("mstack"),
    ],
);

pub const METHOD_MERGE: Symbol = method(
    "Merge",
    &[
        input_by_type("class", "ImageClass", NULLABLE),
        input("force", BOOL, NULLABLE),
        input("noReload", BOOL, NULLABLE),
        input("noexec", BOOL, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_UNMERGE: Symbol = method(
    "Unmerge",
    &[
        input_by_type("class", "ImageClass", NULLABLE),
        input("noReload", BOOL, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_REFRESH: Symbol = method(
    "Refresh",
    &[
        input_by_type("class", "ImageClass", NULLABLE),
        input("force", BOOL, NULLABLE),
        input("noReload", BOOL, NULLABLE),
        input("alwaysRefresh", BOOL, NULLABLE),
        input("noexec", BOOL, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_LIST: Symbol = method_full(
    "List",
    REQUIRES_MORE,
    &[
        input_by_type("class", "ImageClass", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        output_by_type("Class", "ImageClass", 0),
        output_by_type("Type", "ImageType", 0),
        output("Name", STRING, 0),
        output("Path", STRING, NULLABLE),
        output("ReadOnly", BOOL, 0),
        output("CreationTimestamp", INT, NULLABLE),
        output("ModificationTimestamp", INT, NULLABLE),
        output("Usage", INT, NULLABLE),
        output("UsageExclusive", INT, NULLABLE),
        output("Limit", INT, NULLABLE),
        output("LimitExclusive", INT, NULLABLE),
    ],
);

pub const ERROR_NO_IMAGES_FOUND: Symbol = error("NoImagesFound", &[]);

pub const ERROR_ALREADY_MERGED: Symbol = error("AlreadyMerged", &[field("hierarchy", STRING, 0)]);

pub static VL_INTERFACE_IO_SYSTEMD_SYSEXT: Interface = interface(
    "io.systemd.sysext",
    &[
        TYPE_IMAGE_CLASS,
        TYPE_IMAGE_TYPE,
        METHOD_MERGE,
        METHOD_UNMERGE,
        METHOD_REFRESH,
        METHOD_LIST,
        ERROR_NO_IMAGES_FOUND,
        ERROR_ALREADY_MERGED,
    ],
);
