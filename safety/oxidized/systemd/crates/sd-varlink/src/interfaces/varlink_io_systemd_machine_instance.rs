use crate::idl::*;

pub const METHOD_TERMINATE: Symbol = method("Terminate", &[]);

pub const METHOD_POWER_OFF: Symbol = method("PowerOff", &[]);

pub const METHOD_REBOOT: Symbol = method("Reboot", &[]);

pub const METHOD_PAUSE: Symbol = method("Pause", &[]);

pub const METHOD_RESUME: Symbol = method("Resume", &[]);

pub const METHOD_DESCRIBE: Symbol = method(
    "Describe",
    &[
        comment("True iff vCPUs are executing"),
        output("running", BOOL, 0),
        comment(
            "Backend-specific state string (e.g. 'running', 'paused', 'shutdown'); 'unknown' if unavailable",
        ),
        output("status", STRING, 0),
    ],
);

pub const METHOD_SUBSCRIBE_EVENTS: Symbol = method_full(
    "SubscribeEvents",
    REQUIRES_MORE,
    &[
        comment(
            "If specified, only deliver events whose name matches one of these strings; null means all events",
        ),
        input("filter", STRING, NULLABLE | ARRAY),
        comment("Name of the event"),
        output("event", STRING, 0),
        comment("Event-specific payload"),
        output("data", OBJECT, NULLABLE),
    ],
);

pub const METHOD_ADD_STORAGE: Symbol = method(
    "AddStorage",
    &[
        comment("Index of the attached file descriptor for the storage volume"),
        input("fileDescriptorIndex", INT, 0),
        comment(
            "Caller-supplied identifier for this binding (any non-empty string; machinectl uses '<provider>:<volume>' from the StorageProvider, but the form is not required)",
        ),
        input("name", STRING, 0),
        comment("Backend-specific configuration"),
        input("config", STRING, NULLABLE),
    ],
);

pub const METHOD_REMOVE_STORAGE: Symbol = method(
    "RemoveStorage",
    &[
        comment("Identifier of the binding to detach (as supplied to AddStorage)"),
        input("name", STRING, 0),
    ],
);

pub const METHOD_REPLACE_STORAGE: Symbol = method(
    "ReplaceStorage",
    &[
        comment("Index of the attached file descriptor for the new backing storage"),
        input("fileDescriptorIndex", INT, 0),
        comment(
            "Identifier of the existing binding whose backing is being replaced (as supplied to AddStorage)",
        ),
        input("name", STRING, 0),
    ],
);

pub const ERROR_NOT_CONNECTED: Symbol = error("NotConnected", &[]);

pub const ERROR_NOT_SUPPORTED: Symbol = error("NotSupported", &[]);

pub const ERROR_NO_SUCH_STORAGE: Symbol = error("NoSuchStorage", &[]);

pub const ERROR_STORAGE_EXISTS: Symbol = error("StorageExists", &[]);

pub const ERROR_STORAGE_IMMUTABLE: Symbol = error("StorageImmutable", &[]);

pub const ERROR_BAD_CONFIG: Symbol = error("BadConfig", &[]);

pub const ERROR_CONFIG_NOT_SUPPORTED: Symbol = error("ConfigNotSupported", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_MACHINE_INSTANCE: Interface = interface(
    "io.systemd.MachineInstance",
    &[
        symbol_comment("Forcefully terminate the machine immediately"),
        METHOD_TERMINATE,
        symbol_comment("Request a clean shutdown of the machine"),
        METHOD_POWER_OFF,
        symbol_comment("Reboot the machine"),
        METHOD_REBOOT,
        symbol_comment("Pause/freeze the machine"),
        METHOD_PAUSE,
        symbol_comment("Resume a paused machine"),
        METHOD_RESUME,
        symbol_comment("Query the current status of the machine"),
        METHOD_DESCRIBE,
        symbol_comment("Subscribe to machine events. Returns a stream of events as they occur."),
        METHOD_SUBSCRIBE_EVENTS,
        symbol_comment(
            "Attach a storage volume (passed via file descriptor) to the running machine",
        ),
        METHOD_ADD_STORAGE,
        symbol_comment("Detach a previously-attached storage volume from the running machine"),
        METHOD_REMOVE_STORAGE,
        symbol_comment("Replace the backing of a previously-attached storage volume in place"),
        METHOD_REPLACE_STORAGE,
        symbol_comment("The connection to the machine backend is not available"),
        ERROR_NOT_CONNECTED,
        symbol_comment("The requested operation is not supported"),
        ERROR_NOT_SUPPORTED,
        symbol_comment("The named storage binding does not exist"),
        ERROR_NO_SUCH_STORAGE,
        symbol_comment("A storage binding with this name already exists"),
        ERROR_STORAGE_EXISTS,
        symbol_comment("The storage binding cannot be detached at runtime (e.g. attached at boot)"),
        ERROR_STORAGE_IMMUTABLE,
        symbol_comment("The supplied 'config' value is not valid for this backend"),
        ERROR_BAD_CONFIG,
        symbol_comment(
            "The supplied 'config' value is recognized but not supported by this backend",
        ),
        ERROR_CONFIG_NOT_SUPPORTED,
    ],
);
