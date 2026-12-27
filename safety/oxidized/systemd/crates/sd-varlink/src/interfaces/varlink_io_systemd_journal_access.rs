use crate::idl::*;

pub const METHOD_GET_ENTRIES: Symbol = method_full(
    "GetEntries",
    REQUIRES_MORE,
    &[
        comment("Show messages for the specified systemd units (e.g. ['foo.service'])."),
        input("units", STRING, NULLABLE | ARRAY),
        comment("UID to match user units for"),
        input("uid", INT, NULLABLE),
        comment("Show messages for the specified user units (e.g. ['foo.service'])."),
        input("userUnits", STRING, NULLABLE | ARRAY),
        comment(
            "If specified, shows the log data of the specified namespace, otherwise the default namespace.",
        ),
        input("namespace", STRING, NULLABLE),
        comment(
            "Filter output by message priorities or priority ranges (i.e. between 0/'emerg' and 7/'debug')",
        ),
        input("priority", INT, NULLABLE),
        comment("Maximum number of entries to return. Defaults to 100, capped at 10000."),
        input("limit", INT, NULLABLE),
        comment(
            "If true, do not complete after sending the newest entries: keep the call open and stream new entries as they are logged, until the client disconnects. The limit parameter then bounds only the initial backlog.",
        ),
        input("follow", BOOL, NULLABLE),
        comment("The journal entry in flat JSON format, matching journalctl --output=json."),
        output("entry", OBJECT, 0),
    ],
);

pub const ERROR_NO_MATCHES: Symbol = error("NoMatches", &[]);

pub const ERROR_NO_ENTRIES: Symbol = error("NoEntries", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_JOURNAL_ACCESS: Interface = interface(
    "io.systemd.JournalAccess",
    &[
        interface_comment("Journal log read APIs"),
        symbol_comment("Retrieve journal log entries, optionally filtered by unit, priority, etc."),
        METHOD_GET_ENTRIES,
        symbol_comment("No matches found for specified unit patterns"),
        ERROR_NO_MATCHES,
        symbol_comment("No journal entries matched the specified filters."),
        ERROR_NO_ENTRIES,
    ],
);
