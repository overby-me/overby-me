use super::varlink_idl_common::TYPE_PROCESS_ID;
use super::varlink_idl_common::TYPE_TIMESTAMP;
use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const TYPE_MACHINE_CLASS: Symbol = enum_type(
    "MachineClass",
    &[
        enum_value("container"),
        enum_value("vm"),
        enum_value("host"),
    ],
);

pub const TYPE_KILL_WHOM: Symbol = enum_type(
    "KillWhom",
    &[
        enum_value("leader"),
        enum_value("supervisor"),
        enum_value("all"),
    ],
);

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

pub const TYPE_ADDRESS: Symbol = struct_type(
    "Address",
    &[
        field("ifindex", INT, NULLABLE),
        field("family", INT, 0),
        field("address", INT, ARRAY),
    ],
);

pub const METHOD_REGISTER: Symbol = method(
    "Register",
    &[
        input("name", STRING, 0),
        input("id", STRING, NULLABLE),
        input("service", STRING, NULLABLE),
        input_by_type("class", "MachineClass", 0),
        comment("The leader PID as simple positive integer."),
        input("leader", INT, NULLABLE),
        comment(
            "The leader PID as ProcessId structure. If both the leader and leaderProcessId parameters are specified they must reference the same process. Typically one would only specify one or the other however. It's generally recommended to specify leaderProcessId as it references a process in a robust way without risk of identifier recycling.",
        ),
        input_by_type("leaderProcessId", "ProcessId", NULLABLE),
        comment(
            "The supervisor PID as simple positive integer. Deprecated and ignored: the supervisor is now always derived from the caller's socket (kept for backward compatibility).",
        ),
        input("supervisor", INT, NULLABLE),
        comment(
            "The supervisor PID as ProcessId structure. Deprecated and ignored: the supervisor is now always derived from the caller's socket (kept for backward compatibility).",
        ),
        input_by_type("supervisorProcessId", "ProcessId", NULLABLE),
        input("rootDirectory", STRING, NULLABLE),
        input("ifIndices", INT, ARRAY | NULLABLE),
        input("vSockCid", INT, NULLABLE),
        input("sshAddress", STRING, NULLABLE),
        input("sshPrivateKeyPath", STRING, NULLABLE),
        comment(
            "Varlink socket address for direct machine control. The server at this address is expected to implement io.systemd.MachineInstance and optionally io.systemd.VirtualMachineInstance.",
        ),
        input("controlAddress", STRING, NULLABLE),
        comment(
            "Controls whether to allocate a scope unit for the machine to register. If false, the client already took care of that and registered a service/scope specific to the machine.",
        ),
        input("allocateUnit", BOOL, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_UNREGISTER: Symbol = method(
    "Unregister",
    &[
        comment("If non-null the name of a machine."),
        input("name", STRING, NULLABLE),
        comment(
            "If non-null the PID of a machine. Special value 0 means to take pid of the machine the caller is part of.",
        ),
        input_by_type("pid", "ProcessId", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_TERMINATE: Symbol = method(
    "Terminate",
    &[
        comment("If non-null the name of a machine."),
        input("name", STRING, NULLABLE),
        comment(
            "If non-null the PID of a machine. Special value 0 means to take pid of the machine the caller is part of.",
        ),
        input_by_type("pid", "ProcessId", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
    ],
);

pub const METHOD_KILL: Symbol = method(
    "Kill",
    &[
        comment("If non-null the name of a machine."),
        input("name", STRING, NULLABLE),
        comment(
            "If non-null the PID of a machine. Special value 0 means to take pid of the machine the caller is part of.",
        ),
        input_by_type("pid", "ProcessId", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment(
            "Identifier that specifies what precisely to send the signal to (either 'leader', 'supervisor', or 'all').",
        ),
        input_by_type("whom", "KillWhom", NULLABLE),
        comment("Numeric UNIX signal integer."),
        input("signal", INT, 0),
    ],
);

pub const METHOD_LIST: Symbol = method_full(
    "List",
    SUPPORTS_MORE,
    &[
        comment("If non-null the name of a machine."),
        input("name", STRING, NULLABLE),
        comment(
            "If non-null the PID of a machine. Special value 0 means to take pid of the machine the caller is part of.",
        ),
        input_by_type("pid", "ProcessId", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment(
            "If 'yes' the output will include machine metadata fields such as 'Addresses', 'OSRelease', and 'UIDShift'. If 'graceful' it's equal to true but gracefully eats up errors",
        ),
        input_by_type("acquireMetadata", "AcquireMetadata", NULLABLE),
        comment("Name of the machine"),
        output("name", STRING, 0),
        comment("128bit ID identifying this machine, formatted in hexadecimal"),
        output("id", STRING, NULLABLE),
        comment("Name of the software that registered this machine"),
        output("service", STRING, NULLABLE),
        comment("The class of this machine"),
        output_by_type("class", "MachineClass", 0),
        comment("Leader process PID of this machine"),
        output_by_type("leader", "ProcessId", NULLABLE),
        comment("Supervisor process PID of this machine"),
        output_by_type("supervisor", "ProcessId", NULLABLE),
        comment("Root directory of this machine, if known, relative to host file system"),
        output("rootDirectory", STRING, NULLABLE),
        comment("The service manager unit this machine resides in"),
        output("unit", STRING, NULLABLE),
        comment("Timestamp when the machine was activated"),
        output_by_type("timestamp", "Timestamp", NULLABLE),
        comment("AF_VSOCK CID of the machine if known and applicable"),
        output("vSockCid", INT, NULLABLE),
        comment("SSH address to connect to"),
        output("sshAddress", STRING, NULLABLE),
        comment("Path to private SSH key"),
        output("sshPrivateKeyPath", STRING, NULLABLE),
        comment(
            "Varlink socket address for direct machine control, implementing io.systemd.MachineInstance and optionally further interfaces",
        ),
        output("controlAddress", STRING, NULLABLE),
        comment("List of addresses of the machine"),
        output_by_type("addresses", "Address", ARRAY | NULLABLE),
        comment(
            "OS release information of the machine. It contains an array of key value pairs read from the os-release(5) file in the image.",
        ),
        output("OSRelease", STRING, NULLABLE | ARRAY),
        comment("Return the base UID/GID of the machine"),
        output("UIDShift", INT, NULLABLE),
        comment("Subcgroup path of the machine, relative to the unit's cgroup path"),
        output("subgroup", STRING, NULLABLE),
        comment("Numeric UNIX UID of the user who registered the machine"),
        output("UID", INT, NULLABLE),
    ],
);

pub const TYPE_MACHINE_OPEN_MODE: Symbol = enum_type(
    "MachineOpenMode",
    &[
        comment(
            "This mode allocates a pseudo TTY in the container and returns a file descriptor and its path. This is equivalent to transitioning into the container and invoking posix_openpt(3).",
        ),
        enum_value("tty"),
        comment(
            "This mode allocates a pseudo TTY in the container and ensures that a getty login prompt of the container is running on the other end. It returns the file descriptor of the PTY and the PTY path. This is useful for acquiring a pty with a login prompt from the container.",
        ),
        enum_value("login"),
        comment(
            "This mode allocates a pseudo TTY in the container, as the specified user, and invokes the executable at the specified path with a list of arguments (starting from argv[0]) and an environment block. It then returns the file descriptor of the PTY and the PTY path.",
        ),
        enum_value("shell"),
    ],
);

pub const METHOD_OPEN: Symbol = method(
    "Open",
    &[
        comment("If non-null the name of a machine."),
        input("name", STRING, NULLABLE),
        comment(
            "If non-null the PID of a machine. Special value 0 means to take pid of the machine the caller is part of.",
        ),
        input_by_type("pid", "ProcessId", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment(
            "There are three possible values: 'tty', 'login', and 'shell'. Please see description for each of the modes.",
        ),
        input_by_type("mode", "MachineOpenMode", 0),
        comment("See description of mode='shell'. Valid only when mode='shell'"),
        input("user", STRING, NULLABLE),
        comment("See description of mode='shell'. Valid only when mode='shell'"),
        input("path", STRING, NULLABLE),
        comment("See description of mode='shell'. Valid only when mode='shell'"),
        input("args", STRING, NULLABLE | ARRAY),
        comment("See description of mode='shell'. Valid only when mode='shell'"),
        input("environment", STRING, NULLABLE | ARRAY),
        comment("File descriptor of the allocated pseudo TTY"),
        output("ptyFileDescriptor", INT, 0),
        comment("Path to the allocated pseudo TTY"),
        output("ptyPath", STRING, 0),
    ],
);

pub const METHOD_MAP_FROM: Symbol = method(
    "MapFrom",
    &[
        comment("If non-null the name of a machine."),
        input("name", STRING, NULLABLE),
        comment(
            "If non-null the PID of a machine. Special value 0 means to take pid of the machine the caller is part of.",
        ),
        input_by_type("pid", "ProcessId", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("UID in the machine to map to host UID"),
        input("uid", INT, NULLABLE),
        comment("GID in the machine to map to host GID"),
        input("gid", INT, NULLABLE),
        comment("Mapped UID"),
        output("uid", INT, NULLABLE),
        comment("Mapped GID"),
        output("gid", INT, NULLABLE),
    ],
);

pub const METHOD_MAP_TO: Symbol = method(
    "MapTo",
    &[
        comment("Host UID to map to machine UID"),
        input("uid", INT, NULLABLE),
        comment("Host GID to map to machine GID"),
        input("gid", INT, NULLABLE),
        comment("Mapped UID"),
        output("uid", INT, NULLABLE),
        comment("Mapped GID"),
        output("gid", INT, NULLABLE),
        comment("Machine's name which owns mapped UID/GID"),
        output("machineName", STRING, NULLABLE),
    ],
);

pub const METHOD_BIND_MOUNT: Symbol = method(
    "BindMount",
    &[
        comment("If non-null the name of a machine."),
        input("name", STRING, NULLABLE),
        comment(
            "If non-null the PID of a machine. Special value 0 means to take pid of the machine the caller is part of.",
        ),
        input_by_type("pid", "ProcessId", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("The source directory/file on the host. The path must be absolute."),
        input("source", STRING, 0),
        comment(
            "The destination directory/file in the container. The path must be absolute. If null, it's equal to 'source'",
        ),
        input("destination", STRING, NULLABLE),
        comment("If true, the bind mount shall be read-only"),
        input("readOnly", BOOL, NULLABLE),
        comment("The destination mount point shall be created first, if it is missing"),
        input("mkdir", BOOL, NULLABLE),
    ],
);

pub const METHOD_COPY_FROM: Symbol = method(
    "CopyFrom",
    &[
        comment("If non-null the name of a machine."),
        input("name", STRING, NULLABLE),
        comment(
            "If non-null the PID of a machine. Special value 0 means to take pid of the machine the caller is part of.",
        ),
        input_by_type("pid", "ProcessId", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("The absolute path to source directory/file in the container"),
        input("source", STRING, 0),
        comment(
            "The absolute path to destination directory/file on the host. If null, it's equal to 'source'.",
        ),
        input("destination", STRING, NULLABLE),
        comment("If true the destination will be replaced"),
        input("replace", BOOL, NULLABLE),
    ],
);

pub const METHOD_COPY_TO: Symbol = method(
    "CopyTo",
    &[
        comment("If non-null the name of a machine."),
        input("name", STRING, NULLABLE),
        comment(
            "If non-null the PID of a machine. Special value 0 means to take pid of the machine the caller is part of.",
        ),
        input_by_type("pid", "ProcessId", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("The absolute path to source directory/file on the host"),
        input("source", STRING, 0),
        comment(
            "The absolute path to destination directory/file in the container. If null, it's equal to 'source'",
        ),
        input("destination", STRING, NULLABLE),
        comment("If true the destination will be replaced"),
        input("replace", BOOL, NULLABLE),
    ],
);

pub const METHOD_OPEN_ROOT_DIRECTORY: Symbol = method(
    "OpenRootDirectory",
    &[
        comment("If non-null the name of a machine."),
        input("name", STRING, NULLABLE),
        comment(
            "If non-null the PID of a machine. Special value 0 means to take pid of the machine the caller is part of.",
        ),
        input_by_type("pid", "ProcessId", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("File descriptor of opened root directory"),
        output("fileDescriptor", INT, 0),
    ],
);

pub const ERROR_NO_SUCH_MACHINE: Symbol = error("NoSuchMachine", &[]);

pub const ERROR_MACHINE_EXISTS: Symbol = error("MachineExists", &[]);

pub const ERROR_NO_PRIVATE_NETWORKING: Symbol = error("NoPrivateNetworking", &[]);

pub const ERROR_NO_OS_RELEASE_INFORMATION: Symbol = error("NoOSReleaseInformation", &[]);

pub const ERROR_NO_UID_SHIFT: Symbol = error("NoUIDShift", &[]);

pub const ERROR_NOT_AVAILABLE: Symbol = error("NotAvailable", &[]);

pub const ERROR_NOT_SUPPORTED: Symbol = error("NotSupported", &[]);

pub const ERROR_NO_IPC: Symbol = error("NoIPC", &[]);

pub const ERROR_NO_SUCH_USER: Symbol = error("NoSuchUser", &[]);

pub const ERROR_NO_SUCH_GROUP: Symbol = error("NoSuchGroup", &[]);

pub const ERROR_USER_IN_HOST_RANGE: Symbol = error("UserInHostRange", &[]);

pub const ERROR_GROUP_IN_HOST_RANGE: Symbol = error("GroupInHostRange", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_MACHINE: Interface = interface(
    "io.systemd.Machine",
    &[
        symbol_comment("An object for referencing UNIX processes"),
        TYPE_PROCESS_ID,
        symbol_comment(
            "A timestamp object consisting of both CLOCK_REALTIME and CLOCK_MONOTONIC timestamps",
        ),
        TYPE_TIMESTAMP,
        symbol_comment("The class of a machine"),
        TYPE_MACHINE_CLASS,
        symbol_comment("What to send a signal to in a machine"),
        TYPE_KILL_WHOM,
        symbol_comment("A enum field allowing to gracefully get metadata"),
        TYPE_ACQUIRE_METADATA,
        symbol_comment("An address object"),
        TYPE_ADDRESS,
        METHOD_REGISTER,
        METHOD_UNREGISTER,
        symbol_comment("Terminate machine, killing its processes"),
        METHOD_TERMINATE,
        symbol_comment("Send a UNIX signal to the machine's processes"),
        METHOD_KILL,
        symbol_comment("List running machines"),
        METHOD_LIST,
        symbol_comment("A enum field which defines way to open TTY for a machine"),
        TYPE_MACHINE_OPEN_MODE,
        symbol_comment("Allocates a pseudo TTY in the container in various modes"),
        METHOD_OPEN,
        symbol_comment("Maps given machine's UID/GID to host's UID/GID"),
        METHOD_MAP_FROM,
        symbol_comment("Maps given host's UID/GID to a machine and corresponding UID/GID"),
        METHOD_MAP_TO,
        symbol_comment("Bind mounts a file or directory from the host into the container"),
        METHOD_BIND_MOUNT,
        symbol_comment("Copy files or directories from a container into the host"),
        METHOD_COPY_FROM,
        symbol_comment("Copy files or directories from the host into a container"),
        METHOD_COPY_TO,
        symbol_comment("Opens machine's root directory"),
        METHOD_OPEN_ROOT_DIRECTORY,
        symbol_comment("No matching machine currently running"),
        ERROR_NO_SUCH_MACHINE,
        ERROR_MACHINE_EXISTS,
        symbol_comment("Machine does not use private networking"),
        ERROR_NO_PRIVATE_NETWORKING,
        symbol_comment("Machine does not contain OS release information"),
        ERROR_NO_OS_RELEASE_INFORMATION,
        symbol_comment("Machine uses a complex UID/GID mapping, cannot determine shift"),
        ERROR_NO_UID_SHIFT,
        symbol_comment("Requested information is not available"),
        ERROR_NOT_AVAILABLE,
        symbol_comment("Requested operation is not supported"),
        ERROR_NOT_SUPPORTED,
        symbol_comment("There is no IPC service (such as system bus or varlink) in the container"),
        ERROR_NO_IPC,
        symbol_comment("No such user"),
        ERROR_NO_SUCH_USER,
        symbol_comment("No such group"),
        ERROR_NO_SUCH_GROUP,
        symbol_comment("User belongs to host UID range"),
        ERROR_USER_IN_HOST_RANGE,
        symbol_comment("Group belongs to host GID range"),
        ERROR_GROUP_IN_HOST_RANGE,
    ],
);
