use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const TYPE_PARTITION_DESIGNATOR: Symbol = enum_type(
    "PartitionDesignator",
    &[
        enum_value("root"),
        enum_value("usr"),
        enum_value("home"),
        enum_value("srv"),
        enum_value("esp"),
        enum_value("xbootldr"),
        enum_value("swap"),
        enum_value("root_verity"),
        enum_value("usr_verity"),
        enum_value("root_verity_sig"),
        enum_value("usr_verity_sig"),
        enum_value("tmp"),
        enum_value("var"),
    ],
);

pub const TYPE_PARTITION_INFO: Symbol = struct_type(
    "PartitionInfo",
    &[
        comment("The designator of this partition."),
        field_by_type("designator", "PartitionDesignator", 0),
        comment(
            "Indicates whether this partition is marked for writable (non-read-only) operations.",
        ),
        field("writable", BOOL, 0),
        comment("Indicates whether this partition is marked for automatic growing."),
        field("growFileSystem", BOOL, 0),
        comment(
            "Indicates the numeric partition number of this partition, or null if the image does not carry a partition table, and this object covers the whole block device.",
        ),
        field("partitionNumber", INT, NULLABLE),
        comment(
            "Indicates the intended CPU architecture of the partition, in case the partition type encodes such information.",
        ),
        field("architecture", STRING, NULLABLE),
        comment("The partition UUID identifying the partition."),
        field("partitionUuid", STRING, NULLABLE),
        comment("The file system type for the mount"),
        field("fileSystemType", STRING, 0),
        comment("The partition label string of this partition."),
        field("partitionLabel", STRING, NULLABLE),
        comment("The size of the partition in bytes."),
        field("size", INT, 0),
        comment("The start offset of the partition in bytes."),
        field("offset", INT, 0),
        comment("A mount file descriptor to assign to a location."),
        field("mountFileDescriptor", INT, 0),
        comment(
            "A relative path indicating the intended mount point for this file system, if applicable. May contain multiple paths, for certain partitions that can be mounted to multiple distinct places.",
        ),
        field("mountPoint", STRING, NULLABLE | ARRAY),
    ],
);

pub const METHOD_MOUNT_IMAGE: Symbol = method(
    "MountImage",
    &[
        comment(
            "File descriptor of the image file to mount and to assign to the user namespace. Must be a regular, i.e. non-O_PATH file descriptor.",
        ),
        input("imageFileDescriptor", INT, 0),
        comment(
            "File descriptor to the user namespace to assign this image to. If not specified uses the host user namespace.",
        ),
        input("userNamespaceFileDescriptor", INT, NULLABLE),
        comment("Mounts the image read-only."),
        input("readOnly", BOOL, NULLABLE),
        comment(
            "Grows the contained file systems if necessary and indicated, before mounting them.",
        ),
        input("growFileSystems", BOOL, NULLABLE),
        comment("Takes a literal password in case of an encrypted image"),
        input("password", STRING, NULLABLE),
        comment(
            "Takes an image policy string (see systemd.image-policy(7) for details) to apply while mounting the image",
        ),
        input("imagePolicy", STRING, NULLABLE),
        comment(
            "The mount options to be used for the partitions of the image, keyed by the partition designator. Requires elevated privileges via polkit if specified, the polkit request details will list them in the 'mount_options' field.",
        ),
        input("mountOptions", STRING, MAP | NULLABLE),
        comment("Whether to relax the extension release checks when mounting the image."),
        input("relaxExtensionReleaseChecks", BOOL, NULLABLE),
        comment(
            "Whether to automatically reuse already set up dm-verity devices that share the same roothash.",
        ),
        input("veritySharing", BOOL, NULLABLE),
        comment(
            "File descriptor of the file containing the dm-verity data, if the image is a bare filesystem rather than a DDI.",
        ),
        input("verityDataFileDescriptor", INT, NULLABLE),
        comment(
            "The expected dm-verity root hash as an hex encoded string, if the image is a bare filesystem rather than a DDI.",
        ),
        input("verityRootHash", STRING, NULLABLE),
        comment(
            "The expected signature for the dm-verity root hash as a Base64 encoded string, if the image is a bare filesystem rather than a DDI.",
        ),
        input("verityRootHashSignature", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment(
            "An array with information about contained partitions that have been prepared for mounting, as well as their mount file descriptors.",
        ),
        output_by_type("partitions", "PartitionInfo", ARRAY),
        comment(
            "Indicates whether the image contains only a single file system, i.e. no partition table.",
        ),
        output("singleFileSystem", BOOL, 0),
        comment("The used image policy."),
        output("imagePolicy", STRING, 0),
        comment("The size of the image in bytes."),
        output("imageSize", INT, 0),
        comment("The sector size of the image in bytes"),
        output("sectorSize", INT, 0),
        comment("The name of the image"),
        output("imageName", STRING, NULLABLE),
        comment("The UUID of the image"),
        output("imageUuid", STRING, NULLABLE),
    ],
);

pub const TYPE_MOUNT_MAP_MODE: Symbol = enum_type(
    "MountMapMode",
    &[
        comment("Map the caller's UID to root in the user namespace, do not map anything else."),
        enum_value("root"),
        comment(
            "Map the foreign UID range to the base UID range in the user namespace (i.e. UID zero and above), covering 64K users.",
        ),
        enum_value("foreign"),
        comment("Apply an identity (1:1) mapping, but limit it to 64K users."),
        enum_value("identity"),
        comment("Determine automatically based on provided directory and caller."),
        enum_value("auto"),
    ],
);

pub const METHOD_MOUNT_DIRECTORY: Symbol = method(
    "MountDirectory",
    &[
        comment(
            "Directory file descriptor of the directory to assign to the user namespace. Must be a regular, i.e. non-O_PATH file descriptor.",
        ),
        input("directoryFileDescriptor", INT, 0),
        comment(
            "File descriptor to the user namespace to assign this directory to. If not specified uses the host user namespace.",
        ),
        input("userNamespaceFileDescriptor", INT, NULLABLE),
        comment(
            "Whether to mark the resulting mount file descriptor as read-only. If not specified defaults to false.",
        ),
        input("readOnly", BOOL, NULLABLE),
        comment("Which kind of UID/GID mapping to apply to the resulting mount file descriptor."),
        input_by_type("mode", "MountMapMode", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("The freshly allocated mount file descriptor for the mount."),
        output("mountFileDescriptor", INT, 0),
    ],
);

pub const METHOD_MAKE_DIRECTORY: Symbol = method(
    "MakeDirectory",
    &[
        comment(
            "File descriptor of the directory to create the new directory in. Must be a regular, i.e. non-O_PATH file descriptor.",
        ),
        input("parentFileDescriptor", INT, 0),
        comment("Name of the directory to create."),
        input("name", STRING, 0),
        comment(
            "Access mode of the directory to create. Note that the suid, sgid, sticky, world-writable bit is unconditionally masked off.",
        ),
        input("mode", INT, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("File descriptor referencing the newly created directory."),
        output("directoryFileDescriptor", INT, 0),
    ],
);

pub const ERROR_INCOMPATIBLE_IMAGE: Symbol = error("IncompatibleImage", &[]);

pub const ERROR_MULTIPLE_ROOT_PARTITIONS_FOUND: Symbol = error("MultipleRootPartitionsFound", &[]);

pub const ERROR_ROOT_PARTITION_NOT_FOUND: Symbol = error("RootPartitionNotFound", &[]);

pub const ERROR_DENIED_BY_IMAGE_POLICY: Symbol = error("DeniedByImagePolicy", &[]);

pub const ERROR_KEY_NOT_FOUND: Symbol = error("KeyNotFound", &[]);

pub const ERROR_VERITY_FAILURE: Symbol = error("VerityFailure", &[]);

pub const ERROR_BAD_FILE_DESCRIPTOR_FLAGS: Symbol = error(
    "BadFileDescriptorFlags",
    &[
        comment(
            "Name of the parameter referencing the file descriptor with one or more bad flags.",
        ),
        field("parameter", STRING, 0),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_MOUNT_FILE_SYSTEM: Interface = interface(
    "io.systemd.MountFileSystem",
    &[
        interface_comment("APIs for unprivileged mounting."),
        symbol_comment("Encodes the designated purpose of a partition."),
        TYPE_PARTITION_DESIGNATOR,
        symbol_comment("Information about a specific partition."),
        TYPE_PARTITION_INFO,
        symbol_comment("Selects the type of UID/GID mapping to apply."),
        TYPE_MOUNT_MAP_MODE,
        symbol_comment(
            "Takes a disk image file descriptor as input, returns a set of mount file descriptors for it, plus meta information about the image and the partitions selected for mounting.",
        ),
        METHOD_MOUNT_IMAGE,
        symbol_comment(
            "Takes a directory file descriptor as input, returns a mount file descriptor.",
        ),
        METHOD_MOUNT_DIRECTORY,
        symbol_comment(
            "Creates an empty directory, owned by the foreign UID/GID range's root user, returns an open file descriptor to the directory. Access mode will be set to 0700.",
        ),
        METHOD_MAKE_DIRECTORY,
        symbol_comment("Disk image is not compatible with this service."),
        ERROR_INCOMPATIBLE_IMAGE,
        symbol_comment("Multiple suitable root partitions found."),
        ERROR_MULTIPLE_ROOT_PARTITIONS_FOUND,
        symbol_comment("No suitable root partition found."),
        ERROR_ROOT_PARTITION_NOT_FOUND,
        symbol_comment("The specified image policy disallows mounting this disk image"),
        ERROR_DENIED_BY_IMAGE_POLICY,
        symbol_comment("The authentication key for this image is not available."),
        ERROR_KEY_NOT_FOUND,
        symbol_comment("Verity could not be set up."),
        ERROR_VERITY_FAILURE,
        symbol_comment("A passed file descriptor has unexpected/forbidden flags set."),
        ERROR_BAD_FILE_DESCRIPTOR_FLAGS,
    ],
);
