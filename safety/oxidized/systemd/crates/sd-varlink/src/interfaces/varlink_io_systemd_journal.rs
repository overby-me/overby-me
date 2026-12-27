use crate::idl::*;

pub const METHOD_SYNCHRONIZE: Symbol = method(
    "Synchronize",
    &[
        comment(
            "Controls whether to offline the journal files as part of the synchronization operation.",
        ),
        input("offline", BOOL, NULLABLE),
    ],
);

pub const METHOD_ROTATE: Symbol = method("Rotate", &[]);

pub const METHOD_FLUSH_TO_VAR: Symbol = method("FlushToVar", &[]);

pub const METHOD_RELINQUISH_VAR: Symbol = method("RelinquishVar", &[]);

pub const ERROR_NOT_SUPPORTED_BY_NAMESPACES: Symbol = error("NotSupportedByNamespaces", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_JOURNAL: Interface = interface(
    "io.systemd.Journal",
    &[
        interface_comment("Journal control APIs"),
        symbol_comment(
            "Write out all pending log messages out to disk, and reply only after that's complete.",
        ),
        METHOD_SYNCHRONIZE,
        symbol_comment("Rotate journal files, i.e. close existing files, start new ones."),
        METHOD_ROTATE,
        symbol_comment(
            "Flush runtime logs to persistent logs, i.e. flush log data from /run/ into /var/, and continue writing future log data to the latter location.",
        ),
        METHOD_FLUSH_TO_VAR,
        symbol_comment(
            "Relinquish use of /var/ again, return to do runtime logging into /run/ only.",
        ),
        METHOD_RELINQUISH_VAR,
        symbol_comment(
            "Journal service running as per-namespace instance, and requested operation is not supported for namespaced journal.",
        ),
        ERROR_NOT_SUPPORTED_BY_NAMESPACES,
    ],
);
