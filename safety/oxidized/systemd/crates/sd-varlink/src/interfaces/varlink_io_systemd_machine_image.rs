use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const TYPE_ACQUIRE_METADATA: Symbol = enum_type(
    "AcquireMetadata",
    &[
        comment("Do not include metadata in the output"),
        enum_value("no"),
        comment("Include metadata in the output"),
        enum_value("yes"),
        comment("Include metadata in the output, but gracefully eat up errors"),
        enum_value("graceful"),
    ],
);

pub const METHOD_LIST: Symbol = method_full(
    "List",
    SUPPORTS_MORE,
    &[
        comment("If non-null the name of a image to report details on."),
        input("name", STRING, NULLABLE),
        comment(
            "If true the output will include image metadata fields such as 'machineInfo' and 'OSRelease'.",
        ),
        input_by_type("acquireMetadata", "AcquireMetadata", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("Name of the image"),
        output("name", STRING, 0),
        comment("The file system path where image is stored"),
        output("path", STRING, NULLABLE),
        comment("The type of this image"),
        output("type", STRING, 0),
        comment("The class of this image"),
        output("class", STRING, 0),
        comment("Whether the image is read-only"),
        output("readOnly", BOOL, 0),
        comment("The image creation timestamp"),
        output("creationTimestamp", INT, NULLABLE),
        comment("The image creation timestamp"),
        output("modificationTimestamp", INT, NULLABLE),
        comment("The image creation timestamp"),
        output("usage", INT, NULLABLE),
        comment("The image disk usage (exclusive)"),
        output("usageExclusive", INT, NULLABLE),
        comment("The image disk usage (exclusive)"),
        output("limit", INT, NULLABLE),
        comment("The image disk usage limit (exclusive)"),
        output("limitExclusive", INT, NULLABLE),
        comment("The hostname of the image"),
        output("hostname", STRING, NULLABLE),
        comment("The machine ID of the image"),
        output("machineId", STRING, NULLABLE),
        comment(
            "Machine info information of an image. It contains an array of key value pairs read from the machine-info(5) file in the image.",
        ),
        output("machineInfo", STRING, NULLABLE | ARRAY),
        comment(
            "OS release information of an image. It contains an array of key value pairs read from the os-release(5) file in the image.",
        ),
        output("OSRelease", STRING, NULLABLE | ARRAY),
    ],
);

pub const METHOD_UPDATE: Symbol = method(
    "Update",
    &[
        comment("The name of an image"),
        input("name", STRING, 0),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("If non-null the new name of the image"),
        input("newName", STRING, NULLABLE),
        comment("If non-null value of the read-only flag of the image"),
        input("readOnly", BOOL, NULLABLE),
        comment("If non-null value of image quota limit"),
        input("limit", INT, NULLABLE),
    ],
);

pub const METHOD_CLONE: Symbol = method(
    "Clone",
    &[
        comment("The name of an image"),
        input("name", STRING, 0),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("The new name of the image"),
        input("newName", STRING, 0),
        comment("If non-null value of the read-only flag of the image"),
        input("readOnly", BOOL, NULLABLE),
    ],
);

pub const METHOD_REMOVE: Symbol = method(
    "Remove",
    &[
        comment("The name of an image"),
        input("name", STRING, 0),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_SET_POOL_LIMIT: Symbol = method(
    "SetPoolLimit",
    &[
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("New image quota limit"),
        input("limit", INT, 0),
    ],
);

pub const TYPE_CLEAN_POOL_MODE: Symbol = enum_type(
    "CleanPoolMode",
    &[
        comment("Remove all unused images"),
        enum_value("all"),
        comment("Remove only hidden images"),
        enum_value("hidden"),
    ],
);

pub const METHOD_CLEAN_POOL: Symbol = method_full(
    "CleanPool",
    REQUIRES_MORE,
    &[
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("Allows removing all or only hidden images"),
        input_by_type("mode", "CleanPoolMode", 0),
        comment("Image name"),
        output("name", STRING, 0),
        comment("The image disk usage (exclusive)"),
        output("usageExclusive", INT, NULLABLE),
    ],
);

pub const ERROR_NO_SUCH_IMAGE: Symbol = error("NoSuchImage", &[]);

pub const ERROR_TOO_MANY_OPERATIONS: Symbol = error("TooManyOperations", &[]);

pub const ERROR_NOT_SUPPORTED: Symbol = error("NotSupported", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_MACHINE_IMAGE: Interface = interface(
    "io.systemd.MachineImage",
    &[
        symbol_comment("A enum field allowing to gracefully get metadata"),
        TYPE_ACQUIRE_METADATA,
        symbol_comment("List images"),
        METHOD_LIST,
        symbol_comment("Update image allowing to rename, toggle read-only flag, or set a limit"),
        METHOD_UPDATE,
        symbol_comment("Clone image"),
        METHOD_CLONE,
        symbol_comment("Remove image"),
        METHOD_REMOVE,
        symbol_comment("Sets an overall quota limit on the pool of images"),
        METHOD_SET_POOL_LIMIT,
        symbol_comment("A enum field allowing to control what type of images are cleaned up"),
        TYPE_CLEAN_POOL_MODE,
        symbol_comment(
            "Clean unused images depending on the specified mode. Note that it does not process vendon and host images.",
        ),
        METHOD_CLEAN_POOL,
        symbol_comment("No matching image exists"),
        ERROR_NO_SUCH_IMAGE,
        symbol_comment("Too many ongoing background operations"),
        ERROR_TOO_MANY_OPERATIONS,
        symbol_comment("Requested operation is not supported"),
        ERROR_NOT_SUPPORTED,
    ],
);
