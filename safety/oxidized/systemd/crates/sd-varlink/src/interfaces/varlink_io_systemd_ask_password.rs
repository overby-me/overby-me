use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const TYPE_ECHO_MODE: Symbol = enum_type(
    "EchoMode",
    &[
        comment("Request that the password is prompted for without any visual feedback"),
        enum_value("off"),
        comment("Show the password in plaintext as it is typed in"),
        enum_value("on"),
        comment(
            "Provide visual feedback as the password is typed, but mask the password plaintext",
        ),
        enum_value("masked"),
    ],
);

pub const METHOD_ASK: Symbol = method(
    "Ask",
    &[
        comment("The message to show when prompting for the password"),
        input("message", STRING, NULLABLE),
        comment("The name for the kernel keyring entry used for caching"),
        input("keyname", STRING, NULLABLE),
        comment(
            "The icon name to display, following the freedesktop.org icon naming specification",
        ),
        input("icon", STRING, NULLABLE),
        comment("An recognizable id for the password prompt"),
        input("id", STRING, NULLABLE),
        comment(
            "Timeout in µs (relative, CLOCK_MONOTONIC; set to zero to only check cache and not query interactively; set to UINT64_MAX to disable relative timeout; if not set defaults to 90s)",
        ),
        input("timeoutUSec", INT, NULLABLE),
        comment(
            "Timeout in µs (absolute, CLOCK_MONOTONIC; if both timeoutUSec and untilUSec are specified the earlier of the two is used; set to zero to only check cache and not query interactively; leave unset or set to UINT64_MAX to disable absolute timeout)",
        ),
        input("untilUSec", INT, NULLABLE),
        comment("Whether to accept cached passwords from the kernel keyring"),
        input("acceptCached", BOOL, NULLABLE),
        comment("Whether to push acquired passwords into the kernel keyring"),
        input("pushCache", BOOL, NULLABLE),
        comment("Whether to give visual feedback when typing in the password"),
        input_by_type("echo", "EchoMode", NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment(
            "List of acquired passwords. This typically contains one entry, but might contain more in case multiple passwords were previously cached.",
        ),
        output("passwords", STRING, ARRAY),
    ],
);

pub const ERROR_NO_PASSWORD_AVAILABLE: Symbol = error("NoPasswordAvailable", &[]);

pub const ERROR_TIMEOUT_REACHED: Symbol = error("TimeoutReached", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_ASK_PASSWORD: Interface = interface(
    "io.systemd.AskPassword",
    &[
        interface_comment("An interface for interactively asking the user for a password"),
        symbol_comment("Encodes whether to provide visual feedback as the password is typed in"),
        TYPE_ECHO_MODE,
        symbol_comment(
            "Interactively ask the user for a password, or answer from a previously cached entry",
        ),
        METHOD_ASK,
        symbol_comment(
            "No password available, because none was provided in the cache, and no agent was asked",
        ),
        ERROR_NO_PASSWORD_AVAILABLE,
        symbol_comment("Query timeout reached, user did not provide a password in time"),
        ERROR_TIMEOUT_REACHED,
    ],
);
