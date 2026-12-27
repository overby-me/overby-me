use super::varlink_io_systemd_repart::ERROR_CONFLICTING_DISK_LABEL_PRESENT;
use super::varlink_io_systemd_repart::ERROR_DISK_TOO_SMALL;
use super::varlink_io_systemd_repart::ERROR_INSUFFICIENT_FREE_SPACE;
use super::varlink_io_systemd_repart::ERROR_NO_CANDIDATE_DEVICES;
use super::varlink_io_systemd_repart::TYPE_BLOCK_DEVICE_ACTION;
use crate::idl::*;

pub const TYPE_PROGRESS_PHASE: Symbol = enum_type(
    "ProgressPhase",
    &[
        enum_value("encrypt_credentials"),
        enum_value("install_partitions"),
        enum_value("mount_partitions"),
        enum_value("install_kernel"),
        enum_value("install_bootloader"),
        enum_value("unmount_partitions"),
    ],
);

pub const TYPE_DEVICE_FIT: Symbol = enum_type(
    "DeviceFit",
    &[
        enum_value("enough_free_space"),
        enum_value("insufficient_free_space"),
        enum_value("disk_too_small"),
        enum_value("conflicting_disk_label_present"),
    ],
);

pub const TYPE_CREDENTIAL: Symbol = struct_type(
    "Credential",
    &[
        comment("The id of the credential."),
        field("id", STRING, 0),
        comment("The value of the credential in base64 encoding."),
        field("value", STRING, 0),
    ],
);

pub const METHOD_RUN: Symbol = method_full(
    "Run",
    SUPPORTS_MORE,
    &[
        comment("Full path to the block device node to operate on."),
        input("node", STRING, 0),
        comment("Path to directory containing definition files."),
        input("definitions", STRING, ARRAY | NULLABLE),
        comment("If true, fully erase the target block device."),
        input("erase", BOOL, 0),
        comment(
            "If true, EFI variables are modified to register the installed boot loader in the firmware's boot options database.",
        ),
        input("variables", BOOL, NULLABLE),
        comment("The path to a kernel image, if missing the current kernel is detected and used."),
        input("kernelImagePath", STRING, NULLABLE),
        comment("If true, the current locale is copied to target system"),
        input("copyLocale", BOOL, NULLABLE),
        comment("If true, the current keymap is copied to target system"),
        input("copyKeymap", BOOL, NULLABLE),
        comment("If true, the current timezone is copied to target system"),
        input("copyTimezone", BOOL, NULLABLE),
        comment("A list of credentials to be installed to target system."),
        input_by_type("credentials", "Credential", ARRAY | NULLABLE),
        comment("If used with the 'more' flag, a phase identifier is sent in progress updates."),
        output_by_type("phase", "ProgressPhase", NULLABLE),
        comment(
            "If used with the 'more' flag, an object identifier string is sent in progress updates.",
        ),
        output("object", STRING, NULLABLE),
        comment(
            "If used with the 'more' flag, a progress percentage (specific to the work done for the specified phase+object is sent in progress updates).",
        ),
        output("progress", INT, NULLABLE),
    ],
);

pub const METHOD_LIST_CANDIDATE_DEVICES: Symbol = method_full(
    "ListCandidateDevices",
    REQUIRES_MORE,
    &[
        comment(
            "Path to directory containing definition files, used to evaluate the fit of the target OS for each block device.",
        ),
        input("definitions", STRING, ARRAY | NULLABLE),
        comment(
            "If true, keep the call open after the initial enumeration and stream live add/remove notifications as block-subsystem uevents arrive. The end of the initial enumeration is marked by exactly one notification with action='ready' and no other fields. Defaults to false.",
        ),
        input("subscribe", BOOL, NULLABLE),
        comment(
            "Discriminator field. Only set in subscribe mode. 'add' carries the full device record, 'remove' carries only node, 'ready' carries no other fields and is sent once after the initial enumeration.",
        ),
        output_by_type("action", "BlockDeviceAction", NULLABLE),
        comment("The device node path of the block device."),
        output("node", STRING, NULLABLE),
        comment("List of symlinks pointing to the device node, if any."),
        output("symlinks", STRING, ARRAY | NULLABLE),
        comment("The Linux kernel disk sequence number identifying the medium."),
        output("diskseq", INT, NULLABLE),
        comment("The size of the block device in bytes."),
        output("sizeBytes", INT, NULLABLE),
        comment("The device vendor string if known."),
        output("vendor", STRING, NULLABLE),
        comment("The device model string if known."),
        output("model", STRING, NULLABLE),
        comment("The subsystem the block device belongs to if known."),
        output("subsystem", STRING, NULLABLE),
        comment(
            "The fit indicating whether the OS would have enough available space on the device.",
        ),
        output_by_type("fit", "DeviceFit", NULLABLE),
        comment("Minimal size of the disk required for the installation."),
        output("minimalSizeBytes", INT, NULLABLE),
        comment("Additional free space needed for the installation."),
        output("needFreeBytes", INT, NULLABLE),
        comment("Current allocated size of this block device."),
        output("currentSizeBytes", INT, NULLABLE),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_SYS_INSTALL: Interface = interface(
    "io.systemd.SysInstall",
    &[
        interface_comment("API for installing the OS to another block device."),
        symbol_comment(
            "Progress phase identifiers. Note that we might add more phases here, and thus identifiers. Frontends can choose to display the phase to the user in some human readable form, or not do that, but if they do it and they receive a notification for a so far unknown phase, they should just ignore it.",
        ),
        TYPE_PROGRESS_PHASE,
        symbol_comment("Description about the fit of an OS on a block device."),
        TYPE_DEVICE_FIT,
        symbol_comment("Discriminator on streamed ListCandidateDevices replies in subscribe mode."),
        TYPE_BLOCK_DEVICE_ACTION,
        symbol_comment("A credential to install to target OS."),
        TYPE_CREDENTIAL,
        symbol_comment(
            "Invoke the actual installation of the OS. If invoked with 'more' enabled will report progress, otherwise will just report completion.",
        ),
        METHOD_RUN,
        symbol_comment("An incompatible disk label present, and not told to erase it."),
        ERROR_CONFLICTING_DISK_LABEL_PRESENT,
        symbol_comment(
            "The target disk has insufficient free space to fit all requested partitions. (But the disk would fit, if emptied.)",
        ),
        ERROR_INSUFFICIENT_FREE_SPACE,
        symbol_comment(
            "The target disk is too small to fit the installation. (Regardless if emptied or not.)",
        ),
        ERROR_DISK_TOO_SMALL,
        symbol_comment(
            "Return a list of candidate block devices, i.e. that support partition scanning and other requirements for successful operation.",
        ),
        METHOD_LIST_CANDIDATE_DEVICES,
        symbol_comment("Not a single candidate block device could be found."),
        ERROR_NO_CANDIDATE_DEVICES,
    ],
);
