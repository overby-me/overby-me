use super::varlink_idl_common::TYPE_PROCESS_ID;
use super::varlink_idl_common::TYPE_TIMESTAMP;
use crate::idl::*;

pub const TYPE_SESSION_TYPE: Symbol = enum_type(
    "SessionType",
    &[
        enum_value("unspecified"),
        enum_value("tty"),
        enum_value("x11"),
        enum_value("wayland"),
        enum_value("mir"),
        enum_value("web"),
    ],
);

pub const TYPE_SESSION_CLASS: Symbol = enum_type(
    "SessionClass",
    &[
        comment("Regular user sessions"),
        enum_value("user"),
        comment(
            "Session of the root user that shall be open for login from earliest moment on, and not be delayed for /run/nologin",
        ),
        enum_value("user_early"),
        comment(
            "Regular user session whose home directory is not available right now, but will be later, at which point the session class can be upgraded to 'user'",
        ),
        enum_value("user_incomplete"),
        comment("A user session that doesn't pull in the per-user service manager"),
        enum_value("user_light"),
        comment("The combination of user_early and user_light"),
        enum_value("user_early_light"),
        comment("Display manager greeter screen used for login"),
        enum_value("greeter"),
        comment("Similar, but a lock screen"),
        enum_value("lock_screen"),
        comment("Background session (that has no TTY, VT, Seat)"),
        enum_value("background"),
        comment("Similar, but for which no service manager is invoked"),
        enum_value("background_light"),
        comment("The special session of the service manager"),
        enum_value("manager"),
        comment("The special session of the service manager for the root user"),
        enum_value("manager_early"),
    ],
);

pub const TYPE_SESSION_CONTEXT: Symbol = struct_type(
    "SessionContext",
    &[
        comment("Numeric UNIX UID of the user owning this session"),
        field("UID", INT, 0),
        comment("PID of the session leader"),
        field_by_type("PID", "ProcessId", NULLABLE),
        comment("The type of the session"),
        field_by_type("Type", "SessionType", 0),
        comment("The class of the session"),
        field_by_type("Class", "SessionClass", 0),
        comment("PAM service name"),
        field("Service", STRING, NULLABLE),
        comment("Desktop identifier"),
        field("Desktop", STRING, NULLABLE),
        comment("Seat this session is assigned to"),
        field("Seat", STRING, NULLABLE),
        comment("Virtual terminal number of the session, if applicable"),
        field("VTNr", INT, NULLABLE),
        comment("TTY device of the session"),
        field("TTY", STRING, NULLABLE),
        comment("X11 display of the session"),
        field("Display", STRING, NULLABLE),
        comment("Whether this is a remote session"),
        field("Remote", BOOL, NULLABLE),
        comment("Remote host, if this is a remote session"),
        field("RemoteHost", STRING, NULLABLE),
        comment("Remote user, if this is a remote session"),
        field("RemoteUser", STRING, NULLABLE),
        comment("Device paths this session has special access to"),
        field("ExtraDeviceAccess", STRING, NULLABLE | ARRAY),
    ],
);

pub const TYPE_SESSION_RUNTIME: Symbol = struct_type(
    "SessionRuntime",
    &[
        comment("The session identifier"),
        field("Id", STRING, 0),
        comment("systemd scope unit name"),
        field("Scope", STRING, NULLABLE),
        comment("Audit session ID"),
        field("Audit", INT, NULLABLE),
        comment("The session timestamps"),
        field_by_type("Timestamp", "Timestamp", NULLABLE),
        comment("Current state of the session"),
        field("State", STRING, 0),
        comment("Whether the session is active (i.e. in the foreground)"),
        field("Active", BOOL, 0),
        comment("Whether the session is idle"),
        field("IdleHint", BOOL, 0),
        comment("Timestamp when the session went idle, only present when IdleHint is true"),
        field_by_type("IdleSinceHint", "Timestamp", NULLABLE),
        comment("Whether the session is currently locked"),
        field("LockedHint", BOOL, 0),
        comment("Whether this session class supports idle tracking"),
        field("CanIdle", BOOL, 0),
        comment("Whether this session class supports locking"),
        field("CanLock", BOOL, 0),
    ],
);

pub const METHOD_CREATE_SESSION: Symbol = method(
    "CreateSession",
    &[
        comment("Numeric UNIX UID of the user owning this session"),
        input("UID", INT, 0),
        comment("PID of the session leader"),
        input_by_type("PID", "ProcessId", NULLABLE),
        comment("The type of the session"),
        input_by_type("Type", "SessionType", 0),
        comment("The class of the session"),
        input_by_type("Class", "SessionClass", 0),
        comment("PAM service name"),
        input("Service", STRING, NULLABLE),
        comment("Desktop identifier"),
        input("Desktop", STRING, NULLABLE),
        comment("Seat this session is assigned to"),
        input("Seat", STRING, NULLABLE),
        comment("Virtual terminal number of the session, if applicable"),
        input("VTNr", INT, NULLABLE),
        comment("TTY device of the session"),
        input("TTY", STRING, NULLABLE),
        comment("X11 display of the session"),
        input("Display", STRING, NULLABLE),
        comment("Whether this is a remote session"),
        input("Remote", BOOL, NULLABLE),
        comment("Remote host, if this is a remote session"),
        input("RemoteHost", STRING, NULLABLE),
        comment("Remote user, if this is a remote session"),
        input("RemoteUser", STRING, NULLABLE),
        comment("Device paths this session has special access to"),
        input("ExtraDeviceAccess", STRING, NULLABLE | ARRAY),
        comment("The identifier string of the session of the user."),
        output("Id", STRING, 0),
        comment("The runtime path ($XDG_RUNTIME_DIR) of the user."),
        output("RuntimePath", STRING, 0),
        comment("The original UID of this session."),
        output("UID", INT, 0),
        comment("The seat this session has been assigned to"),
        output("Seat", STRING, NULLABLE),
        comment("The virtual terminal number the session has been assigned to"),
        output("VTNr", INT, NULLABLE),
        comment("The assigned session type"),
        output_by_type("Type", "SessionType", 0),
        comment("The assigned session class"),
        output_by_type("Class", "SessionClass", 0),
    ],
);

pub const METHOD_LIST_SESSIONS: Symbol = method_full(
    "ListSessions",
    SUPPORTS_MORE,
    &[
        comment(
            "If non-null, the identifier string of a session to look up. Supports the special names 'self' and 'auto' which resolve to the caller's session.",
        ),
        input("Id", STRING, NULLABLE),
        comment(
            "If non-null, return the session containing the process with this PID. If both Id and PID are specified they must reference the same session, otherwise NoSuchSession is returned.",
        ),
        input_by_type("PID", "ProcessId", NULLABLE),
        comment("Configuration of the session"),
        output_by_type("context", "SessionContext", 0),
        comment("Runtime information of the session"),
        output_by_type("runtime", "SessionRuntime", 0),
    ],
);

pub const METHOD_RELEASE_SESSION: Symbol = method(
    "ReleaseSession",
    &[
        comment(
            "The identifier string of the session to release. If unspecified or 'self', will return the callers session.",
        ),
        input("Id", STRING, NULLABLE),
    ],
);

pub const TYPE_USER_CONTEXT: Symbol = struct_type(
    "UserContext",
    &[
        comment("Numeric UNIX UID"),
        field("UID", INT, 0),
        comment("Numeric UNIX GID"),
        field("GID", INT, 0),
        comment("User name"),
        field("Name", STRING, 0),
        comment("Whether lingering is enabled for this user"),
        field("Linger", BOOL, 0),
        comment("Service manager unit name"),
        field("Service", STRING, NULLABLE),
        comment("User slice unit name"),
        field("Slice", STRING, NULLABLE),
        comment("Path to the user's runtime directory"),
        field("RuntimePath", STRING, NULLABLE),
    ],
);

pub const TYPE_USER_RUNTIME: Symbol = struct_type(
    "UserRuntime",
    &[
        comment("Display session identifier"),
        field("Display", STRING, NULLABLE),
        comment("Current state of the user"),
        field("State", STRING, NULLABLE),
        comment("Identifiers of sessions belonging to this user"),
        field("Sessions", STRING, NULLABLE | ARRAY),
        comment("Timestamp when the user was 'started' for the first time"),
        field_by_type("Timestamp", "Timestamp", NULLABLE),
        comment("Whether the user is idle"),
        field("IdleHint", BOOL, 0),
        comment("Timestamp when the user went idle, only present when IdleHint is true"),
        field_by_type("IdleSinceHint", "Timestamp", NULLABLE),
    ],
);

pub const METHOD_LIST_USERS: Symbol = method_full(
    "ListUsers",
    SUPPORTS_MORE,
    &[
        comment("If non-null, the UNIX UID of a user to look up."),
        input("UID", INT, NULLABLE),
        comment(
            "If non-null, return the user owning the cgroup containing the process with this PID. If both UID and PID are specified they must reference the same user, otherwise NoSuchUser is returned.",
        ),
        input_by_type("PID", "ProcessId", NULLABLE),
        comment("Configuration of the user"),
        output_by_type("context", "UserContext", 0),
        comment("Runtime information of the user"),
        output_by_type("runtime", "UserRuntime", 0),
    ],
);

pub const TYPE_SEAT_CONTEXT: Symbol = struct_type(
    "SeatContext",
    &[comment("The seat identifier"), field("Id", STRING, 0)],
);

pub const TYPE_SEAT_RUNTIME: Symbol = struct_type(
    "SeatRuntime",
    &[
        comment("The currently active session on this seat, if any"),
        field("ActiveSession", STRING, NULLABLE),
        comment("Identifiers of sessions assigned to this seat"),
        field("Sessions", STRING, NULLABLE | ARRAY),
        comment("Whether this seat supports text terminal sessions"),
        field("CanTTY", BOOL, 0),
        comment("Whether this seat supports graphical sessions"),
        field("CanGraphical", BOOL, 0),
        comment("Whether the seat is idle"),
        field("IdleHint", BOOL, 0),
        comment("Timestamp when the seat went idle, only present when IdleHint is true"),
        field_by_type("IdleSinceHint", "Timestamp", NULLABLE),
    ],
);

pub const METHOD_LIST_SEATS: Symbol = method_full(
    "ListSeats",
    SUPPORTS_MORE,
    &[
        comment("If non-null, the identifier string of a seat to look up."),
        input("Id", STRING, NULLABLE),
        comment("Configuration of the seat"),
        output_by_type("context", "SeatContext", 0),
        comment("Runtime information of the seat"),
        output_by_type("runtime", "SeatRuntime", 0),
    ],
);

pub const TYPE_INHIBIT_MODE: Symbol = enum_type(
    "InhibitMode",
    &[
        comment("Hard inhibition; blocks the operation entirely"),
        enum_value("block"),
        comment(
            "Weak hard inhibition; like block, but the user who set it can override it without polkit authorization",
        ),
        enum_value("block_weak"),
        comment("Soft inhibition; delays the operation but ultimately permits it"),
        enum_value("delay"),
    ],
);

pub const TYPE_INHIBIT_WHAT: Symbol = enum_type(
    "InhibitWhat",
    &[
        enum_value("shutdown"),
        enum_value("sleep"),
        enum_value("idle"),
        enum_value("handle_power_key"),
        enum_value("handle_suspend_key"),
        enum_value("handle_hibernate_key"),
        enum_value("handle_lid_switch"),
        enum_value("handle_reboot_key"),
    ],
);

pub const TYPE_INHIBITOR_CONTEXT: Symbol = struct_type(
    "InhibitorContext",
    &[
        comment("The inhibitor identifier"),
        field("Id", STRING, 0),
        comment("What is being inhibited"),
        field_by_type("What", "InhibitWhat", ARRAY),
        comment("A human-readable descriptive string of who is taking the inhibition"),
        field("Who", STRING, NULLABLE),
        comment("A human-readable descriptive string of why the inhibition is taken"),
        field("Why", STRING, NULLABLE),
        comment("The inhibition mode"),
        field_by_type("Mode", "InhibitMode", 0),
        comment("The UID of the user taking the inhibition"),
        field("UID", INT, 0),
    ],
);

pub const TYPE_INHIBITOR_RUNTIME: Symbol = struct_type(
    "InhibitorRuntime",
    &[
        comment("The PID of the process taking the inhibition"),
        field_by_type("PID", "ProcessId", NULLABLE),
        comment("The inhibitor timestamps"),
        field_by_type("Since", "Timestamp", NULLABLE),
    ],
);

pub const METHOD_LIST_INHIBITORS: Symbol = method_full(
    "ListInhibitors",
    REQUIRES_MORE,
    &[
        comment("Configuration of the inhibitor"),
        output_by_type("context", "InhibitorContext", 0),
        comment("Runtime information of the inhibitor"),
        output_by_type("runtime", "InhibitorRuntime", 0),
    ],
);

pub const ERROR_NO_SUCH_SESSION: Symbol = error("NoSuchSession", &[]);

pub const ERROR_NO_SUCH_USER: Symbol = error("NoSuchUser", &[]);

pub const ERROR_NO_SUCH_SEAT: Symbol = error("NoSuchSeat", &[]);

pub const ERROR_NO_SUCH_INHIBITOR: Symbol = error("NoSuchInhibitor", &[]);

pub const ERROR_ALREADY_SESSION_MEMBER: Symbol = error("AlreadySessionMember", &[]);

pub const ERROR_VIRTUAL_TERMINAL_ALREADY_TAKEN: Symbol = error("VirtualTerminalAlreadyTaken", &[]);

pub const ERROR_TOO_MANY_SESSIONS: Symbol = error("TooManySessions", &[]);

pub const ERROR_UNIT_ALLOCATION_FAILED: Symbol = error("UnitAllocationFailed", &[]);

pub const ERROR_NO_SESSION_PIDFD: Symbol = error("NoSessionPIDFD", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_LOGIN: Interface = interface(
    "io.systemd.Login",
    &[
        interface_comment("APIs for managing login sessions."),
        symbol_comment("Process identifier"),
        TYPE_PROCESS_ID,
        symbol_comment("Dual timestamp"),
        TYPE_TIMESTAMP,
        symbol_comment("Various types of sessions"),
        TYPE_SESSION_TYPE,
        symbol_comment("Various classes of sessions"),
        TYPE_SESSION_CLASS,
        symbol_comment("Configuration aspects of a session (suitable for reuse as creation input)"),
        TYPE_SESSION_CONTEXT,
        symbol_comment("Runtime state and dynamic information of a session"),
        TYPE_SESSION_RUNTIME,
        symbol_comment("Allocates a new session."),
        METHOD_CREATE_SESSION,
        symbol_comment(
            "Releases an existing session. Currently, will be refused unless originating from the session to release itself.",
        ),
        METHOD_RELEASE_SESSION,
        symbol_comment(
            "Lists current sessions. If an Id or PID filter is provided, returns the single matching session; otherwise streams all current sessions (requires the 'more' flag).",
        ),
        METHOD_LIST_SESSIONS,
        symbol_comment("Configuration aspects of a user"),
        TYPE_USER_CONTEXT,
        symbol_comment("Runtime state and dynamic information of a user"),
        TYPE_USER_RUNTIME,
        symbol_comment(
            "Lists current users. If a UID or PID filter is provided, returns the single matching user; otherwise streams all current users (requires the 'more' flag).",
        ),
        METHOD_LIST_USERS,
        symbol_comment("Configuration aspects of a seat"),
        TYPE_SEAT_CONTEXT,
        symbol_comment("Runtime state and dynamic information of a seat"),
        TYPE_SEAT_RUNTIME,
        symbol_comment(
            "Lists current seats. If an Id filter is provided, returns the single matching seat; otherwise streams all current seats (requires the 'more' flag).",
        ),
        METHOD_LIST_SEATS,
        symbol_comment("Inhibition mode"),
        TYPE_INHIBIT_MODE,
        symbol_comment("Operations that can be inhibited"),
        TYPE_INHIBIT_WHAT,
        symbol_comment("Configuration aspects of an inhibitor"),
        TYPE_INHIBITOR_CONTEXT,
        symbol_comment("Runtime state and dynamic information of an inhibitor"),
        TYPE_INHIBITOR_RUNTIME,
        symbol_comment("Lists all current inhibitors."),
        METHOD_LIST_INHIBITORS,
        symbol_comment("No session by this name found"),
        ERROR_NO_SUCH_SESSION,
        symbol_comment("No seat by this name found"),
        ERROR_NO_SUCH_SEAT,
        symbol_comment("No user by this UID found"),
        ERROR_NO_SUCH_USER,
        symbol_comment("No inhibitor found"),
        ERROR_NO_SUCH_INHIBITOR,
        symbol_comment("Process already member of a session"),
        ERROR_ALREADY_SESSION_MEMBER,
        symbol_comment("The specified virtual terminal (VT) is already taken by another session"),
        ERROR_VIRTUAL_TERMINAL_ALREADY_TAKEN,
        symbol_comment("Maximum number of sessions reached"),
        ERROR_TOO_MANY_SESSIONS,
        symbol_comment("Failed to allocate a unit for the session"),
        ERROR_UNIT_ALLOCATION_FAILED,
        symbol_comment("The session leader process does not have a pidfd"),
        ERROR_NO_SESSION_PIDFD,
    ],
);
