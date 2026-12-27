use crate::idl::*;

pub const TYPE_PROGRESS_PHASE: Symbol = enum_type(
    "ProgressPhase",
    &[
        enum_value("loading_definitions"),
        enum_value("loading_table"),
        enum_value("opening_copy_block_sources"),
        enum_value("acquiring_partition_labels"),
        enum_value("minimizing"),
        enum_value("placing"),
        enum_value("wiping_disk"),
        enum_value("wiping_partition"),
        enum_value("copying_partition"),
        enum_value("formatting_partition"),
        enum_value("adjusting_partition"),
        enum_value("writing_table"),
        enum_value("rereading_table"),
    ],
);

pub const TYPE_EMPTY_MODE: Symbol = enum_type(
    "EmptyMode",
    &[
        comment("Refuse to operate on disks without an existing partition table"),
        enum_value("refuse"),
        comment("Create a new partition table if one doesn't already exist on disk"),
        enum_value("allow"),
        comment(
            "Refuse to operate on disks with an existing partition table, and create a new table if none exists",
        ),
        enum_value("require"),
        comment("Always create a new partition table, potentially overwriting an existing table"),
        enum_value("force"),
    ],
);

pub const TYPE_BLOCK_DEVICE_ACTION: Symbol = enum_type(
    "BlockDeviceAction",
    &[
        comment(
            "The device is currently present and a candidate. Emitted both during the initial enumeration and for live uevents (any action other than 'remove' is propagated as 'add', including the synthesized transitions when a device becomes empty or read-only and a relevant ignore* input is in effect).",
        ),
        enum_value("add"),
        comment(
            "The device is no longer a candidate, either because the kernel reported a remove event, or because a dynamic filter (ignoreEmpty/ignoreReadOnly) flipped it out of the candidate set. Clients should drop the device identified by 'node'. It is permitted (and harmless) to receive a 'remove' for a device the client never saw an 'add' for; clients should ignore these silently.",
        ),
        enum_value("remove"),
        comment(
            "Sentinel sent exactly once in subscribe mode, after the initial enumeration is complete. Everything that follows reflects live uevents. Carries no other fields.",
        ),
        enum_value("ready"),
    ],
);

pub const METHOD_RUN: Symbol = method_full(
    "Run",
    SUPPORTS_MORE,
    &[
        comment(
            "Full path to the block device node to operate on. If omitted, dryRun must be true, in which case the minimal disk size is determined.",
        ),
        input("node", STRING, NULLABLE),
        comment(
            "Decides whether to install the OS in addition to what is already on it, or if it shall be erased.",
        ),
        input_by_type("empty", "EmptyMode", 0),
        comment(
            "If true this will ponder if the installation would fit, but does not actually write anything to disk. Must be set to false to actually make changes.",
        ),
        input("dryRun", BOOL, 0),
        comment("The seed value to derive partition and file system UUIDs from"),
        input("seed", STRING, NULLABLE),
        comment("Path to directory containing definition files."),
        input("definitions", STRING, ARRAY | NULLABLE),
        comment(
            "If true, automatically defer creation of all partitions whose label is \"empty\".",
        ),
        input("deferPartitionsEmpty", BOOL, NULLABLE),
        comment(
            "If true, automatically defer creation of all partitions which are marked for factory reset.",
        ),
        input("deferPartitionsFactoryReset", BOOL, NULLABLE),
        comment("In dry-run mode returns the minimal disk size required."),
        output("minimalSizeBytes", INT, NULLABLE),
        comment("In dry-run mode returns the size of the selected block device."),
        output("currentSizeBytes", INT, NULLABLE),
        comment(
            "Returns the number of partitions currently on the selected block device. Omitted if not determined by the workflow, e.g. if the existing partition table was not read because empty mode 'force' or 'require' was selected.",
        ),
        output("partitionCount", INT, NULLABLE),
        comment("If used with the 'more' flag, a phase identifier is sent in progress updates."),
        output_by_type("phase", "ProgressPhase", NULLABLE),
        comment(
            "If used with the 'more' flag, an object identifier string is sent in progress updates.",
        ),
        output("object", STRING, NULLABLE),
        comment(
            "If used with the 'more' flag, a progress percentage (specific to the work done for the specified phase+object).",
        ),
        output("progress", INT, NULLABLE),
    ],
);

pub const METHOD_LIST_CANDIDATE_DEVICES: Symbol = method_full(
    "ListCandidateDevices",
    REQUIRES_MORE,
    &[
        comment(
            "Control whether to include the root disk of the currently booted OS in the list. Defaults to false, i.e. the root disk is included.",
        ),
        input("ignoreRoot", BOOL, NULLABLE),
        comment(
            "Control whether to include block devices with zero size in the list, i.e. typically block devices without any inserted medium. Defaults to false, i.e. empty block devices are included.",
        ),
        input("ignoreEmpty", BOOL, NULLABLE),
        comment(
            "If true, keep the call open after the initial enumeration and stream live add/remove notifications as block-subsystem uevents arrive. The end of the initial enumeration is marked by exactly one notification with action='ready' and no other fields. Defaults to false.",
        ),
        input("subscribe", BOOL, NULLABLE),
        comment(
            "Discriminator field. Only set in subscribe mode. 'add' carries the full device record, 'remove' carries only node, 'ready' carries no other fields and is sent once after the initial enumeration.",
        ),
        output_by_type("action", "BlockDeviceAction", NULLABLE),
        comment("The device node path of the block device. Identifies the device on 'remove' too."),
        output("node", STRING, NULLABLE),
        comment("List of symlinks pointing to the device node, if any."),
        output("symlinks", STRING, ARRAY | NULLABLE),
        comment("The Linux kernel disk sequence number identifying the medium."),
        output("diskseq", INT, NULLABLE),
        comment("The size of the block device in bytes."),
        output("sizeBytes", INT, NULLABLE),
        comment("The device vendor string if known"),
        output("vendor", STRING, NULLABLE),
        comment("The device model string if known"),
        output("model", STRING, NULLABLE),
        comment("The subsystem the block device belongs to if known"),
        output("subsystem", STRING, NULLABLE),
    ],
);

pub const ERROR_NO_CANDIDATE_DEVICES: Symbol = error("NoCandidateDevices", &[]);

pub const ERROR_CONFLICTING_DISK_LABEL_PRESENT: Symbol = error("ConflictingDiskLabelPresent", &[]);

pub const ERROR_INSUFFICIENT_FREE_SPACE: Symbol = error(
    "InsufficientFreeSpace",
    &[
        comment("Minimal size of the disk required for the installation."),
        field("minimalSizeBytes", INT, NULLABLE),
        comment("Additional free space needed on the selected disk."),
        field("needFreeBytes", INT, NULLABLE),
        comment("Size of the selected block device."),
        field("currentSizeBytes", INT, NULLABLE),
    ],
);

pub const ERROR_DISK_TOO_SMALL: Symbol = error(
    "DiskTooSmall",
    &[
        comment("Minimal size of the disk required for the installation."),
        field("minimalSizeBytes", INT, NULLABLE),
        comment("Actual size of the selected block device."),
        field("currentSizeBytes", INT, NULLABLE),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_REPART: Interface = interface(
    "io.systemd.Repart",
    &[
        interface_comment("API for declaratively re-partitioning disks using systemd-repart."),
        symbol_comment(
            "Behaviors for disks that are completely empty (i.e. don't have a partition table yet)",
        ),
        TYPE_EMPTY_MODE,
        symbol_comment(
            "Progress phase identifiers. Note that we might add more phases here, and thus identifiers. Frontends can choose to display the phase to the user in some human readable form, or not do that, but if they do it and they receive a notification for a so far unknown phase, they should just ignore it.",
        ),
        TYPE_PROGRESS_PHASE,
        symbol_comment("Discriminator on streamed ListCandidateDevices replies in subscribe mode."),
        TYPE_BLOCK_DEVICE_ACTION,
        symbol_comment(
            "Invoke the actual repartitioning operation, either in dry-run mode or for real. If invoked with 'more' enabled will report progress, otherwise will just report completion.",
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
