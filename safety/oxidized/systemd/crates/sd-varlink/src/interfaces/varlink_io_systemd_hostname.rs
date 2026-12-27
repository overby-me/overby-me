use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const METHOD_DESCRIBE: Symbol = method(
    "Describe",
    &[
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("The current system hostname."),
        output("Hostname", STRING, 0),
        comment(
            "The statically configured hostname, from /etc/hostname. Null if none is configured.",
        ),
        output("StaticHostname", STRING, NULLABLE),
        comment("The pretty (free-form, UTF-8) hostname. Null if none is configured."),
        output("PrettyHostname", STRING, NULLABLE),
        comment(
            "The fallback hostname used when neither a static nor a transient hostname is set.",
        ),
        output("DefaultHostname", STRING, NULLABLE),
        comment(
            "Indicates where the current hostname originates from, one of 'static', 'transient' or 'default'.",
        ),
        output("HostnameSource", STRING, 0),
        comment(
            "The name of an icon representing this system, following the XDG icon naming spec. Null if none is configured.",
        ),
        output("IconName", STRING, NULLABLE),
        comment(
            "The chassis type of this system, e.g. 'desktop', 'laptop', 'server', 'vm', … Null if unknown.",
        ),
        output("Chassis", STRING, NULLABLE),
        comment("An unique identifier of the system chassis."),
        output("ChassisAssetTag", STRING, NULLABLE),
        comment(
            "The deployment environment of this system, e.g. 'production' or 'staging'. Null if none is configured.",
        ),
        output("Deployment", STRING, NULLABLE),
        comment(
            "A human-readable description of the physical location of this system. Null if none is configured.",
        ),
        output("Location", STRING, NULLABLE),
        comment("The operating system kernel name, as reported by uname(2), e.g. 'Linux'."),
        output("KernelName", STRING, 0),
        comment("The kernel release string, as reported by uname(2)."),
        output("KernelRelease", STRING, 0),
        comment("The kernel version string, as reported by uname(2)."),
        output("KernelVersion", STRING, 0),
        comment(
            "'Pretty' name of the OS. This is the primary OS identifier that is suitable for presentation to the user. Typically includes a version too, but doesn't have to.",
        ),
        output("OperatingSystemPrettyName", STRING, NULLABLE),
        comment(
            "'Fancy' name of the OS; may contain non-ASCII Unicode chars, as well as basic ANSI sequences. This is similar to 'OperatingSystemPrettyName', but is preferably used on terminals that support ANSI sequences and full Unicode.",
        ),
        output("OperatingSystemFancyName", STRING, NULLABLE),
        comment("The CPE name of the OS, from the CPE_NAME= field of os-release."),
        output("OperatingSystemCPEName", STRING, NULLABLE),
        comment("The home URL of the OS, from the HOME_URL= field of os-release."),
        output("OperatingSystemHomeURL", STRING, NULLABLE),
        comment(
            "The end-of-support time of the OS, in µs since the UNIX epoch. Null if not known.",
        ),
        output("OperatingSystemSupportEnd", INT, NULLABLE),
        comment("The full contents of os-release, as an array of 'KEY=VALUE' strings."),
        output("OperatingSystemReleaseData", STRING, NULLABLE | ARRAY),
        comment("The OS image identifier, from the IMAGE_ID= field of os-release."),
        output("OperatingSystemImageID", STRING, NULLABLE),
        comment("The OS image version, from the IMAGE_VERSION= field of os-release."),
        output("OperatingSystemImageVersion", STRING, NULLABLE),
        comment("The full contents of /etc/machine-info, as an array of 'KEY=VALUE' strings."),
        output("MachineInformationData", STRING, NULLABLE | ARRAY),
        comment(
            "The machine tags, from the TAGS= field of /etc/machine-info with any invalid tags filtered out. Empty if none are configured.",
        ),
        output("MachineTags", STRING, NULLABLE | ARRAY),
        comment("The hardware vendor of this system. Null if not known."),
        output("HardwareVendor", STRING, NULLABLE),
        comment("The hardware model of this system. Null if not known."),
        output("HardwareModel", STRING, NULLABLE),
        comment(
            "The hardware serial number of this system. Reading it requires privileges. Null if not known.",
        ),
        output("HardwareSerial", STRING, NULLABLE),
        comment("The hardware SKU (stock keeping unit) of this system. Null if not known."),
        output("HardwareSKU", STRING, NULLABLE),
        comment("The hardware version of this system. Null if not known."),
        output("HardwareVersion", STRING, NULLABLE),
        comment("The firmware version of this system. Null if not known."),
        output("FirmwareVersion", STRING, NULLABLE),
        comment("The firmware vendor of this system. Null if not known."),
        output("FirmwareVendor", STRING, NULLABLE),
        comment("The firmware build date, in µs since the UNIX epoch. Null if not known."),
        output("FirmwareDate", INT, NULLABLE),
        comment("The 128-bit machine ID of this system, formatted as a hexadecimal string."),
        output("MachineID", STRING, 0),
        comment("The 128-bit boot ID of the current boot, formatted as a hexadecimal string."),
        output("BootID", STRING, 0),
        comment(
            "The DMI product UUID of this system. Reading it requires privileges. Null if not known.",
        ),
        output("ProductUUID", STRING, NULLABLE),
        comment("The AF_VSOCK context ID (CID) of this system. Null if not known."),
        output("VSockCID", INT, NULLABLE),
    ],
);

pub const METHOD_SET_HOSTNAME: Symbol = method(
    "SetHostname",
    &[
        comment(
            "The transient (runtime) hostname to set. If null the transient hostname is reset, so that the static hostname is used again.",
        ),
        input("newValue", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_SET_STATIC_HOSTNAME: Symbol = method(
    "SetStaticHostname",
    &[
        comment(
            "The static hostname to set, stored in /etc/hostname. If null the static hostname is removed.",
        ),
        input("newValue", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_SET_PRETTY_HOSTNAME: Symbol = method(
    "SetPrettyHostname",
    &[
        comment(
            "The pretty (free-form, UTF-8) hostname to set. If null the pretty hostname is removed.",
        ),
        input("newValue", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_SET_ICON_NAME: Symbol = method(
    "SetIconName",
    &[
        comment("The icon name to set. If null the icon name is removed."),
        input("newValue", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_SET_CHASSIS: Symbol = method(
    "SetChassis",
    &[
        comment("The chassis type to set. If null the chassis type is removed."),
        input("newValue", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_SET_DEPLOYMENT: Symbol = method(
    "SetDeployment",
    &[
        comment("The deployment environment to set. If null the deployment is removed."),
        input("newValue", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_SET_LOCATION: Symbol = method(
    "SetLocation",
    &[
        comment("The physical location to set. If null the location is removed."),
        input("newValue", STRING, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_SET_TAGS: Symbol = method(
    "SetTags",
    &[
        comment(
            "If specified, the machine tag list is first reset to exactly these tags, before the 'add' and 'remove' fields are applied. If null, the current tag list is used as basis instead.",
        ),
        input("set", STRING, NULLABLE | ARRAY),
        comment("Machine tags to add to the list."),
        input("add", STRING, NULLABLE | ARRAY),
        comment("Machine tags to remove from the list."),
        input("remove", STRING, NULLABLE | ARRAY),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_HOSTNAME: Interface = interface(
    "io.systemd.Hostname",
    &[
        interface_comment(
            "APIs for querying and changing the system hostname and related machine metadata.",
        ),
        symbol_comment(
            "Returns hostname, kernel, OS, hardware, firmware and other machine metadata in one call.",
        ),
        METHOD_DESCRIBE,
        symbol_comment("Sets the transient (runtime) hostname."),
        METHOD_SET_HOSTNAME,
        symbol_comment("Sets the static hostname, stored in /etc/hostname."),
        METHOD_SET_STATIC_HOSTNAME,
        symbol_comment("Sets the pretty (free-form, UTF-8) hostname."),
        METHOD_SET_PRETTY_HOSTNAME,
        symbol_comment("Sets the icon name representing this system."),
        METHOD_SET_ICON_NAME,
        symbol_comment("Sets the chassis type of this system."),
        METHOD_SET_CHASSIS,
        symbol_comment("Sets the deployment environment of this system."),
        METHOD_SET_DEPLOYMENT,
        symbol_comment("Sets the physical location of this system."),
        METHOD_SET_LOCATION,
        symbol_comment(
            "Edits the machine tag list: optionally resets it to 'set', then adds 'add' and removes 'remove'.",
        ),
        METHOD_SET_TAGS,
    ],
);
