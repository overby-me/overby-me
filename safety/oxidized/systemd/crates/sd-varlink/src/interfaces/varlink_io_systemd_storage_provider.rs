use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const TYPE_VOLUME_TYPE: Symbol = enum_type(
    "VolumeType",
    &[
        comment("Block device storage volumes, block-addressable"),
        enum_value("blk"),
        comment("Regular file storage volumes, byte-addressable"),
        enum_value("reg"),
        comment("POSIX file system storage volumes, path/offset-addressable"),
        enum_value("dir"),
    ],
);

pub const TYPE_CREATE_MODE: Symbol = enum_type(
    "CreateMode",
    &[
        comment("Open if exists already, create if missing"),
        enum_value("any"),
        comment("Create if missing, fail if exists already"),
        enum_value("new"),
        comment("Open if exists already, fail if missing"),
        enum_value("open"),
    ],
);

pub const METHOD_ACQUIRE: Symbol = method(
    "Acquire",
    &[
        comment("The name of the storage volume to acquire"),
        input("name", STRING, 0),
        comment("Determines whether to open or create a storage volume"),
        input_by_type("createMode", "CreateMode", NULLABLE),
        comment("The template to use when creating a new storage volume"),
        input("template", STRING, NULLABLE),
        comment(
            "Controls read/write access to the storage volume. If false and the storage volume cannot be opened in writable mode the call will fail. If null, storage volume will be acquired in writable mode if possible, read-only otherwise. If true, storage volume will be opened in read-only mode (and fail if that's not possible).",
        ),
        input("readOnly", BOOL, NULLABLE),
        comment(
            "Dictates what kind of storage volume to request. Some storage volumes can be acquired either as regular file or as block device. In all other cases if this value doesn't match the volume type, the request will fail.",
        ),
        input_by_type("requestAs", "VolumeType", NULLABLE),
        comment(
            "The size of the storage volume, if one is created. Has no effect if no storage volume is created.",
        ),
        input("createSizeBytes", INT, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment(
            "Returns an index into the array of file descriptors associated with this reply. This may be used to get the file descriptor of the volume. The file descriptor must be properly opened, i.e. not an O_PATH file descriptor.",
        ),
        output("fileDescriptorIndex", INT, 0),
        comment(
            "The storage volume type, i.e. ultimately the inode type of the returned file descriptor",
        ),
        output_by_type("type", "VolumeType", 0),
        comment("Whether storage volume has been opened in read-only mode"),
        output("readOnly", BOOL, 0),
        comment(
            "Base UID for the returned file descriptor (if directory). If not specified shall default to 0.",
        ),
        output("baseUID", INT, NULLABLE),
        comment(
            "Base GID for the returned file descriptor (if directory). If not specified shall default to 0.",
        ),
        output("baseGID", INT, NULLABLE),
    ],
);

pub const METHOD_LIST_VOLUMES: Symbol = method_full(
    "ListVolumes",
    REQUIRES_MORE,
    &[
        comment("Specifies a shell glob to filter enumeration by"),
        input("matchName", STRING, NULLABLE),
        comment("The storage volume's primary name"),
        output("name", STRING, 0),
        comment("Additional names"),
        output("aliases", STRING, NULLABLE | ARRAY),
        comment("The type of the storage volume"),
        output_by_type("type", "VolumeType", 0),
        comment("Whether the storage volume is read-only."),
        output("readOnly", BOOL, NULLABLE),
        comment("Size in bytes, if known"),
        output("sizeBytes", INT, NULLABLE),
        comment("Used bytes, if known"),
        output("usedBytes", INT, NULLABLE),
    ],
);

pub const METHOD_LIST_TEMPLATES: Symbol = method_full(
    "ListTemplates",
    REQUIRES_MORE,
    &[
        comment("Specifies a shell glob to filter enumeration by"),
        input("matchName", STRING, NULLABLE),
        comment("The template's name"),
        output("name", STRING, 0),
        comment("The type of the storage volumes defined by this template"),
        output_by_type("type", "VolumeType", 0),
    ],
);

pub const ERROR_NO_SUCH_VOLUME: Symbol = error("NoSuchVolume", &[]);

pub const ERROR_VOLUME_EXISTS: Symbol = error("VolumeExists", &[]);

pub const ERROR_NO_SUCH_TEMPLATE: Symbol = error("NoSuchTemplate", &[]);

pub const ERROR_TYPE_NOT_SUPPORTED: Symbol = error("TypeNotSupported", &[]);

pub const ERROR_WRONG_TYPE: Symbol = error("WrongType", &[]);

pub const ERROR_CREATE_NOT_SUPPORTED: Symbol = error("CreateNotSupported", &[]);

pub const ERROR_CREATE_SIZE_REQUIRED: Symbol = error("CreateSizeRequired", &[]);

pub const ERROR_READ_ONLY_VOLUME: Symbol = error("ReadOnlyVolume", &[]);

pub const ERROR_BAD_TEMPLATE: Symbol = error("BadTemplate", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_STORAGE_PROVIDER: Interface = interface(
    "io.systemd.StorageProvider",
    &[
        interface_comment(
            "Storage Provider API, a generic interface for acquiring access to storage volumes",
        ),
        symbol_comment(
            "Encodes three classes of storage volumes. This follows the kernel's nomenclature for inode types, i.e. reg, dir, blk.",
        ),
        TYPE_VOLUME_TYPE,
        symbol_comment("Determines whether to open existing or create a new storage volume."),
        TYPE_CREATE_MODE,
        symbol_comment("Acquires a file descriptor for a storage volume."),
        METHOD_ACQUIRE,
        symbol_comment("Lists available storage volumes."),
        METHOD_LIST_VOLUMES,
        symbol_comment("Lists available templates."),
        METHOD_LIST_TEMPLATES,
        symbol_comment("No storage volume under the specified name exists."),
        ERROR_NO_SUCH_VOLUME,
        symbol_comment("A storage volume under the specified name already exists."),
        ERROR_VOLUME_EXISTS,
        symbol_comment("No template under the specified name exists."),
        ERROR_NO_SUCH_TEMPLATE,
        symbol_comment("The specified volume type is not supported by this backend or system."),
        ERROR_TYPE_NOT_SUPPORTED,
        symbol_comment("The volume's type does not match the requested volume type."),
        ERROR_WRONG_TYPE,
        symbol_comment(
            "This backend does not support storage volume creation of the requested type.",
        ),
        ERROR_CREATE_NOT_SUPPORTED,
        symbol_comment(
            "This backend or selected volume type requires a storage volume size to be specified if the storage volume does not exist yet and needs to be created.",
        ),
        ERROR_CREATE_SIZE_REQUIRED,
        symbol_comment(
            "A storage volume was to be acquired in writable mode, but only read-only access is permitted.",
        ),
        ERROR_READ_ONLY_VOLUME,
        symbol_comment("Template not suitable for this storage volume type."),
        ERROR_BAD_TEMPLATE,
    ],
);
