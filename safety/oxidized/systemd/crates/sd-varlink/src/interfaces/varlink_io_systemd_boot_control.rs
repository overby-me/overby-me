use crate::idl::*;

pub const TYPE_BOOT_ENTRY_TYPE: Symbol = enum_type(
    "BootEntryType",
    &[
        comment("Boot Loader Specification Type #1 entries (.conf files)"),
        enum_value("type1"),
        comment("Boot Loader Specification Type #2 entries (UKIs)"),
        enum_value("type2"),
        comment("Additional entries reported by boot loader"),
        enum_value("loader"),
        comment("Automatically generated entries"),
        enum_value("auto"),
    ],
);

pub const TYPE_BOOT_ENTRY_SOURCE: Symbol = enum_type(
    "BootEntrySource",
    &[
        comment("Boot entry found in EFI system partition (ESP)"),
        enum_value("esp"),
        comment("Boot entry found in XBOOTLDR partition"),
        enum_value("xbootldr"),
    ],
);

pub const TYPE_BOOT_ENTRY_ADDON: Symbol = struct_type(
    "BootEntryAddon",
    &[
        comment("The location of the global addon."),
        field("globalAddon", STRING, NULLABLE),
        comment("The location of the local addon."),
        field("localAddon", STRING, NULLABLE),
        comment("The command line options by the addon."),
        field("options", STRING, NULLABLE),
    ],
);

pub const TYPE_BOOT_ENTRY: Symbol = struct_type(
    "BootEntry",
    &[
        field_by_type("type", "BootEntryType", 0),
        comment("The source of the entry"),
        field_by_type("source", "BootEntrySource", 0),
        comment("The string identifier of the entry"),
        field("id", STRING, NULLABLE),
        comment("Path to the primary definition file for the entry"),
        field("path", STRING, NULLABLE),
        comment("Directory path of the file system root the entry was found on"),
        field("root", STRING, NULLABLE),
        comment("The entry's title string"),
        field("title", STRING, NULLABLE),
        comment("The possibly mangled/augmented title to show for the entry"),
        field("showTitle", STRING, NULLABLE),
        comment("An explicitly configured sorting key for the enry"),
        field("sortKey", STRING, NULLABLE),
        comment("The version of the entry"),
        field("version", STRING, NULLABLE),
        comment("The kernel version from the UKI's .uname section"),
        field("uname", STRING, NULLABLE),
        comment("Machine ID of the OS installation belonging to the entry, if known"),
        field("machineId", STRING, NULLABLE),
        comment("EFI architecture name for this entry"),
        field("architecture", STRING, NULLABLE),
        comment("Command line options to pass to the invoked kernel or EFI binary"),
        field("options", STRING, NULLABLE),
        comment(
            "Path to the Linux kernel to invoke, relative to the root directory of the file system containing the entry file",
        ),
        field("linux", STRING, NULLABLE),
        comment(
            "Path to the EFI binary to invoke, relative to the root directory of the file system containing the entry file",
        ),
        field("efi", STRING, NULLABLE),
        comment(
            "Path to an UKI EFI binary to invoke, relative to the root directory of the file system containing the entry file",
        ),
        field("uki", STRING, NULLABLE),
        comment("An UKI profile index to invoke. If not specified defaults to the first profile."),
        field("profile", INT, NULLABLE),
        comment(
            "Path to the initrd image to pass to the invoked kernel, relative to the root directory of the file system containing the entry file",
        ),
        field("initrd", STRING, NULLABLE | ARRAY),
        comment(
            "Devicetree file to pass to the invoked kernel, relative to the root directory of the file system containing the entry file",
        ),
        field("devicetree", STRING, NULLABLE),
        comment(
            "Devicetree overlay file to pass to the invoked kernel, relative to the root directory of the file system containing the entry file",
        ),
        field("devicetreeOverlay", STRING, NULLABLE | ARRAY),
        comment("Indicates whether the boot loader reported this entry on the current boot"),
        field("isReported", BOOL, 0),
        comment(
            "Indicates the number of tries left for this boot entry before it is assumed to be not working.",
        ),
        field("triesLeft", INT, NULLABLE),
        comment("Indicates the number of unsuccessful tries already made for this boot entry."),
        field("triesDone", INT, NULLABLE),
        comment("Indicates whether this entry is the default entry."),
        field("isDefault", BOOL, NULLABLE),
        comment("Indicates whether this entry has been booted."),
        field("isSelected", BOOL, NULLABLE),
        comment("Addon images of the entry."),
        field_by_type("addons", "BootEntryAddon", NULLABLE | ARRAY),
        comment("Extra files associated with the entry."),
        field("extras", STRING, NULLABLE | ARRAY),
        comment("Command line options of the entry."),
        field("cmdline", STRING, NULLABLE),
    ],
);

pub const METHOD_LIST_BOOT_ENTRIES: Symbol = method_full(
    "ListBootEntries",
    REQUIRES_MORE,
    &[
        comment("A boot menu entry structure"),
        output_by_type("entry", "BootEntry", 0),
    ],
);

pub const METHOD_SET_REBOOT_TO_FIRMWARE: Symbol = method(
    "SetRebootToFirmware",
    &[
        comment("The new value of the reboot-to-firmware-UI flag"),
        input("state", BOOL, 0),
    ],
);

pub const METHOD_GET_REBOOT_TO_FIRMWARE: Symbol = method(
    "GetRebootToFirmware",
    &[
        comment("The current state of the reboot-to-firmware-UI flag"),
        output("state", BOOL, 0),
    ],
);

pub const TYPE_OPERATION: Symbol = enum_type(
    "Operation",
    &[
        comment("Install the boot loader afresh, creating everything it needs"),
        enum_value("new"),
        comment("Just update existing boot loader binaries"),
        enum_value("update"),
    ],
);

pub const TYPE_BOOT_ENTRY_TOKEN_TYPE: Symbol = enum_type(
    "BootEntryTokenType",
    &[
        comment("Pick identifiers for type #1 boot entries based on /etc/machine-id"),
        enum_value("machine_id"),
        comment(
            "Pick identifiers for type #1 boot entries based on the IMAGE_ID= field from /etc/os-release",
        ),
        enum_value("os_image_id"),
        comment(
            "Pick identifiers for type #1 boot entries based on the ID= field from /etc/os-release",
        ),
        enum_value("os_id"),
        comment("Pick identifiers for type #1 boot entries based on a manually chosen string"),
        enum_value("literal"),
        comment("Choose automatically how to pick identifiers for type #1 boot entries"),
        enum_value("auto"),
    ],
);

pub const METHOD_INSTALL: Symbol = method(
    "Install",
    &[
        comment("Operation, either 'new' or 'update'"),
        input_by_type("operation", "Operation", 0),
        comment("If true, continue on various failures"),
        input("graceful", BOOL, NULLABLE),
        comment(
            "Index into array of file descriptors passed along with this message, pointing to file descriptor to root file system to operate on",
        ),
        input("rootFileDescriptor", INT, NULLABLE),
        comment(
            "Root directory to operate relative to. If both this and rootFileDescriptor is specified, this is purely informational. If only this is specified, it is what will be used.",
        ),
        input("rootDirectory", STRING, NULLABLE),
        comment(
            "Path to the EFI System Partition mount point, resolved relative to rootDirectory/rootFileDescriptor if either is set. If not specified the ESP is auto-discovered.",
        ),
        input("espPath", STRING, NULLABLE),
        comment(
            "Path to the XBOOTLDR partition mount point, resolved relative to rootDirectory/rootFileDescriptor if either is set. If not specified the XBOOTLDR partition is auto-discovered.",
        ),
        input("xbootldrPath", STRING, NULLABLE),
        comment("Selects how to identify boot entries"),
        input_by_type("bootEntryTokenType", "BootEntryTokenType", NULLABLE),
        comment(
            "Whether to create the '$BOOT/ENTRY-TOKEN/' directory for Boot Loader Specification Type #1 snippets. If not specified this is decided automatically.",
        ),
        input("makeEntryDirectory", BOOL, NULLABLE),
        comment(
            "If true the boot loader will be registered in an EFI boot entry via EFI variables, otherwise this is omitted",
        ),
        input("touchVariables", BOOL, NULLABLE),
    ],
);

pub const METHOD_UNLINK: Symbol = method(
    "Unlink",
    &[
        comment(
            "Index into array of file descriptors passed along with this message, pointing to file descriptor to root file system to operate on",
        ),
        input("rootFileDescriptor", INT, NULLABLE),
        comment(
            "Root directory to operate relative to. If both this and rootFileDescriptor is specified, this is purely informational. If only this is specified, it is what will be used.",
        ),
        input("rootDirectory", STRING, NULLABLE),
        comment(
            "Path to the EFI System Partition mount point, resolved relative to rootDirectory/rootFileDescriptor if either is set. If not specified the ESP is auto-discovered.",
        ),
        input("espPath", STRING, NULLABLE),
        comment(
            "Path to the XBOOTLDR partition mount point, resolved relative to rootDirectory/rootFileDescriptor if either is set. If not specified the XBOOTLDR partition is auto-discovered.",
        ),
        input("xbootldrPath", STRING, NULLABLE),
        comment("Selects how to identify boot entries"),
        input_by_type("bootEntryTokenType", "BootEntryTokenType", NULLABLE),
        comment("The ID of the boot loader entry to remove."),
        input("id", STRING, NULLABLE),
        comment("If true, remove the oldest entry."),
        input("oldest", BOOL, NULLABLE),
    ],
);

pub const TYPE_BOOT_ENTRY_EXTRA_FILE: Symbol = struct_type(
    "BootEntryExtraFile",
    &[
        comment("The name of the extra file"),
        field("filename", STRING, 0),
        comment(
            "Index into array of file descriptors, pointing to a file descriptor referencing the extra file to copy in. Either this or the 'data' field below must be set – not both, not neither.",
        ),
        field("fileDescriptor", INT, NULLABLE),
        comment("Literal data to place in the extra file."),
        field("data", STRING, NULLABLE),
    ],
);

pub const METHOD_LINK: Symbol = method(
    "Link",
    &[
        comment(
            "Index into array of file descriptors passed along with this message, pointing to file descriptor to root file system to operate on",
        ),
        input("rootFileDescriptor", INT, NULLABLE),
        comment(
            "Root directory to operate relative to. If both this and rootFileDescriptor is specified, this is purely informational. If only this is specified, it is what will be used.",
        ),
        input("rootDirectory", STRING, NULLABLE),
        comment(
            "Path to the EFI System Partition mount point, resolved relative to rootDirectory/rootFileDescriptor if either is set. If not specified the ESP is auto-discovered.",
        ),
        input("espPath", STRING, NULLABLE),
        comment(
            "Path to the XBOOTLDR partition mount point, resolved relative to rootDirectory/rootFileDescriptor if either is set. If not specified the XBOOTLDR partition is auto-discovered.",
        ),
        input("xbootldrPath", STRING, NULLABLE),
        comment("Selects how to identify boot entries"),
        input_by_type("bootEntryTokenType", "BootEntryTokenType", NULLABLE),
        comment("The entry title for the newly created boot menu entry"),
        input("entryTitle", STRING, NULLABLE),
        comment("The entry version for the newly created boot menu entry"),
        input("entryVersion", STRING, NULLABLE),
        comment("The commit number for the newly created boot menu entry"),
        input("entryCommit", INT, NULLABLE),
        comment("Target filename for the kernel image (UKI) in the $BOOT partition"),
        input("kernelFilename", STRING, 0),
        comment(
            "Index into array of file descriptors passed along with this message, pointing to file descriptor to the kernel image to copy",
        ),
        input("kernelFileDescriptor", INT, 0),
        comment(
            "An array of 'extra' files for this entry, i.e. credentials, confexts, sysexts, addons.",
        ),
        input_by_type("extraFiles", "BootEntryExtraFile", NULLABLE | ARRAY),
        comment("What to set the triesLeft counter of the boot menu entry to initially."),
        input("triesLeft", INT, NULLABLE),
        comment("How much space to always keep free on ESP/XBOOTLDR. Defaults to 1 MiB"),
        input("keepFree", INT, NULLABLE),
        comment("The IDs of the created boot loader entries."),
        output("ids", STRING, ARRAY),
    ],
);

pub const METHOD_LINK_AUTO: Symbol = method(
    "LinkAuto",
    &[
        comment(
            "Index into array of file descriptors passed along with this message, pointing to file descriptor to root file system to operate on",
        ),
        input("rootFileDescriptor", INT, NULLABLE),
        comment(
            "Root directory to operate relative to. If both this and rootFileDescriptor is specified, this is purely informational. If only this is specified, it is what will be used.",
        ),
        input("rootDirectory", STRING, NULLABLE),
        comment(
            "Path to the EFI System Partition mount point, resolved relative to rootDirectory/rootFileDescriptor if either is set. If not specified the ESP is auto-discovered.",
        ),
        input("espPath", STRING, NULLABLE),
        comment(
            "Path to the XBOOTLDR partition mount point, resolved relative to rootDirectory/rootFileDescriptor if either is set. If not specified the XBOOTLDR partition is auto-discovered.",
        ),
        input("xbootldrPath", STRING, NULLABLE),
        comment("Selects how to identify boot entries"),
        input_by_type("bootEntryTokenType", "BootEntryTokenType", NULLABLE),
        comment("The entry title for the newly created boot menu entry"),
        input("entryTitle", STRING, NULLABLE),
        comment("The entry version for the newly created boot menu entry"),
        input("entryVersion", STRING, NULLABLE),
        comment("The commit number for the newly created boot menu entry"),
        input("entryCommit", INT, NULLABLE),
        comment("What to set the triesLeft counter of the boot menu entry to initially."),
        input("triesLeft", INT, NULLABLE),
        comment("How much space to always keep free on ESP/XBOOTLDR. Defaults to 1 MiB"),
        input("keepFree", INT, NULLABLE),
        comment("The IDs of the created boot loader entries."),
        output("ids", STRING, ARRAY),
    ],
);

pub const ERROR_REBOOT_TO_FIRMWARE_NOT_SUPPORTED: Symbol =
    error("RebootToFirmwareNotSupported", &[]);

pub const ERROR_NO_SUCH_BOOT_ENTRY: Symbol = error("NoSuchBootEntry", &[]);

pub const ERROR_NO_ESP_FOUND: Symbol = error("NoESPFound", &[]);

pub const ERROR_NO_DOLLAR_BOOT_FOUND: Symbol = error("NoDollarBootFound", &[]);

pub const ERROR_BOOT_ENTRY_TOKEN_UNAVAILABLE: Symbol = error("BootEntryTokenUnavailable", &[]);

pub const ERROR_INVALID_KERNEL_IMAGE: Symbol = error("InvalidKernelImage", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_BOOT_CONTROL: Interface = interface(
    "io.systemd.BootControl",
    &[
        interface_comment("Boot Loader control APIs"),
        symbol_comment("The type of a boot entry"),
        TYPE_BOOT_ENTRY_TYPE,
        symbol_comment("The source of a boot entry"),
        TYPE_BOOT_ENTRY_SOURCE,
        symbol_comment("A structure encapsulating an addon of a boot entry"),
        TYPE_BOOT_ENTRY_ADDON,
        symbol_comment("An additional file to install"),
        TYPE_BOOT_ENTRY_EXTRA_FILE,
        symbol_comment("A structure encapsulating a boot entry"),
        TYPE_BOOT_ENTRY,
        symbol_comment("The operation to execute"),
        TYPE_OPERATION,
        symbol_comment(
            "Enumerates boot entries. Method call must be called with 'more' flag set. Each response returns one entry. If no entries are defined returns the NoSuchBootEntry error.",
        ),
        METHOD_LIST_BOOT_ENTRIES,
        symbol_comment(
            "Sets the reboot-to-firmware-UI flag of the firmware, if this concept exists. Returns the RebootToFirmwareNotSupported error if not.",
        ),
        METHOD_SET_REBOOT_TO_FIRMWARE,
        symbol_comment(
            "Gets the current state of the reboot-to-firmware-UI flag of the firmware, if this concept exists. Returns the RebootToFirmwareNotSupported error if not.",
        ),
        METHOD_GET_REBOOT_TO_FIRMWARE,
        symbol_comment("The boot entry token type to use."),
        TYPE_BOOT_ENTRY_TOKEN_TYPE,
        symbol_comment("Install the boot loader on the ESP."),
        METHOD_INSTALL,
        symbol_comment("Unlink a boot menu item"),
        METHOD_UNLINK,
        symbol_comment("Install a kernel as boot menu item"),
        METHOD_LINK,
        symbol_comment(
            "Like Link(), but automatically discovers the UKI and extra resources staged below /var/lib/systemd/uki/",
        ),
        METHOD_LINK_AUTO,
        symbol_comment(
            "SetRebootToFirmware() and GetRebootToFirmware() return this if the firmware does not actually support the reboot-to-firmware-UI concept.",
        ),
        ERROR_REBOOT_TO_FIRMWARE_NOT_SUPPORTED,
        symbol_comment("No boot entry defined."),
        ERROR_NO_SUCH_BOOT_ENTRY,
        symbol_comment("No EFI System Partition (ESP) found."),
        ERROR_NO_ESP_FOUND,
        symbol_comment("Neither ESP nor XBOOTLDR found, hence no $BOOT location identified."),
        ERROR_NO_DOLLAR_BOOT_FOUND,
        symbol_comment("The selected boot entry token could not be determined."),
        ERROR_BOOT_ENTRY_TOKEN_UNAVAILABLE,
        symbol_comment("The specified kernel image is not valid."),
        ERROR_INVALID_KERNEL_IMAGE,
    ],
);
