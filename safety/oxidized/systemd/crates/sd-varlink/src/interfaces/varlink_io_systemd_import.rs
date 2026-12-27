use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const TYPE_IMAGE_CLASS: Symbol = enum_type(
    "ImageClass",
    &[
        comment("An image to boot as a system on baremetal, in a VM or as a container"),
        enum_value("machine"),
        comment("An portable service image"),
        enum_value("portable"),
        comment("A system extension image"),
        enum_value("sysext"),
        comment("A configuration extension image"),
        enum_value("confext"),
    ],
);

pub const TYPE_REMOTE_TYPE: Symbol = enum_type(
    "RemoteType",
    &[
        comment("Raw binary disk images, typically in a GPT envelope"),
        enum_value("raw"),
        comment("A tarball, optionally compressed"),
        enum_value("tar"),
    ],
);

pub const TYPE_TRANSFER_TYPE: Symbol = enum_type(
    "TransferType",
    &[
        comment("A local import of a tarball"),
        enum_value("import_tar"),
        comment("A local import of a raw disk image"),
        enum_value("import_raw"),
        comment("A local import of a file system tree"),
        enum_value("import_fs"),
        comment("A local export of a tarball"),
        enum_value("export_tar"),
        comment("A local export of a raw disk image"),
        enum_value("export_raw"),
        comment("A download of a tarball"),
        enum_value("pull_tar"),
        comment("A download of a raw disk image"),
        enum_value("pull_raw"),
    ],
);

pub const TYPE_IMAGE_VERIFY: Symbol = enum_type(
    "ImageVerify",
    &[
        comment("No verification"),
        enum_value("no"),
        comment(
            "Verify that downloads match checksum file (SHA256SUMS), but do not check signature of checksum file",
        ),
        enum_value("checksum"),
        comment(
            "Verify that downloads match checksum file (SHA256SUMS), and check signature of checksum file.",
        ),
        enum_value("signature"),
    ],
);

pub const TYPE_LOG_MESSAGE: Symbol = struct_type(
    "LogMessage",
    &[
        comment("The log message"),
        field("message", STRING, 0),
        comment("The priority of the log message, using the BSD syslog priority levels"),
        field("priority", INT, 0),
    ],
);

pub const METHOD_LIST_TRANSFERS: Symbol = method_full(
    "ListTransfers",
    REQUIRES_MORE,
    &[
        comment("Image class to filter by"),
        input_by_type("class", "ImageClass", NULLABLE),
        comment("A unique numeric identifier for the ongoing transfer"),
        output("id", INT, 0),
        comment("The type of transfer"),
        output_by_type("type", "TransferType", 0),
        comment("The remote URL"),
        output("remote", STRING, 0),
        comment("The local image name"),
        output("local", STRING, 0),
        comment("The class of the image"),
        output_by_type("class", "ImageClass", 0),
        comment("Progress in percent"),
        output("percent", FLOAT, 0),
    ],
);

pub const METHOD_PULL: Symbol = method_full(
    "Pull",
    SUPPORTS_MORE,
    &[
        comment("The remote URL to download from"),
        input("remote", STRING, 0),
        comment("The local image name to download to"),
        input("local", STRING, NULLABLE),
        comment("The type of the resource"),
        input_by_type("type", "RemoteType", 0),
        comment("The image class"),
        input_by_type("class", "ImageClass", 0),
        comment(
            "The whether and how thoroughly to verify the download before installing it locally. Defaults to 'signature'.",
        ),
        input_by_type("verify", "ImageVerify", NULLABLE),
        comment("If true, an existing image by the local name is deleted. Defaults to false."),
        input("force", BOOL, NULLABLE),
        comment("Whether to make the image read-only after downloading. Defaults to false."),
        input("readOnly", BOOL, NULLABLE),
        comment(
            "Whether to keep a pristine copy of the download separate from the locally installed image. Defaults to false.",
        ),
        input("keepDownload", BOOL, NULLABLE),
        comment(
            "Root directory for images. If not specified derived from the image class, and located below /var/lib/.",
        ),
        input("imageRoot", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("A progress update, as percent value"),
        output("progress", FLOAT, NULLABLE),
        comment("A log message about the ongoing transfer"),
        output_by_type("log", "LogMessage", NULLABLE),
        comment("The numeric ID of this download"),
        output("id", INT, NULLABLE),
    ],
);

pub const ERROR_ALREADY_IN_PROGRESS: Symbol = error(
    "AlreadyInProgress",
    &[
        comment("The URL of the transfer already in progress."),
        field("remote", STRING, 0),
    ],
);

pub const ERROR_TRANSFER_CANCELLED: Symbol = error("TransferCancelled", &[]);

pub const ERROR_TRANSFER_FAILED: Symbol = error("TransferFailed", &[]);

pub const ERROR_NO_TRANSFERS: Symbol = error("NoTransfers", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_IMPORT: Interface = interface(
    "io.systemd.Import",
    &[
        symbol_comment("Describes the class of images"),
        TYPE_IMAGE_CLASS,
        symbol_comment("Describes the type of a images to transfer"),
        TYPE_REMOTE_TYPE,
        symbol_comment("Describes the type of a transfer"),
        TYPE_TRANSFER_TYPE,
        symbol_comment(
            "Describes whether and how thoroughly to verify the download before installing it locally",
        ),
        TYPE_IMAGE_VERIFY,
        symbol_comment("Structure for log messages associated with a transfer operation"),
        TYPE_LOG_MESSAGE,
        symbol_comment("List ongoing transfers, or query details about specific transfers"),
        METHOD_LIST_TRANSFERS,
        symbol_comment(
            "Download a .tar or .raw file. This must be called with the 'more' flag enabled. It will immediately return the numeric ID of the transfer, and then follow up with progress and log message updates, until the transfer is complete.",
        ),
        METHOD_PULL,
        symbol_comment("A transfer for the specified file is already ongoing"),
        ERROR_ALREADY_IN_PROGRESS,
        symbol_comment("The transfer has been cancelled on user request"),
        ERROR_TRANSFER_CANCELLED,
        symbol_comment("The transfer failed"),
        ERROR_TRANSFER_FAILED,
        symbol_comment("No currently ongoing transfer"),
        ERROR_NO_TRANSFERS,
    ],
);
