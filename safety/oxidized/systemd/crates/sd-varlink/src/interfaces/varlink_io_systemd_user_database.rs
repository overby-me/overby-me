use crate::idl::*;

pub const METHOD_GET_USER_RECORD: Symbol = method_full(
    "GetUserRecord",
    SUPPORTS_MORE,
    &[
        comment("The numeric 32bit UNIX UID of the record, if look-up by UID is desired."),
        input("uid", INT, NULLABLE),
        comment("The UNIX user name of the record, if look-up by name is desired."),
        input("userName", STRING, NULLABLE),
        comment(
            "The userdb provider service to search on. Must be set to the base name of the userdb entrypoint socket. This is necessary in order to support services that implement multiple userdb services on the same socket.",
        ),
        comment("Names to search for in a fuzzy fashion."),
        input("fuzzyNames", STRING, NULLABLE | ARRAY),
        comment("User dispositions to limit search by."),
        input("dispositionMask", STRING, NULLABLE | ARRAY),
        comment("Minimum UID to restrict search too."),
        input("uidMin", INT, NULLABLE),
        comment("Maximum UID to restrict search too."),
        input("uidMax", INT, NULLABLE),
        comment("The UUID to restrict search to."),
        input("uuid", STRING, NULLABLE),
        comment(
            "The userdb provider to search on. Must be set to the name of the userdb entrypoint socket. This is necessary in order to support services that implement multiple userdb services on the same socket.",
        ),
        input("service", STRING, 0),
        comment("The retrieved user record."),
        output("record", OBJECT, 0),
        comment(
            "If set to true, indicates that the user record is not complete, i.e. that the 'privileged' section has been stripped because the client lacks the privileges to access it.",
        ),
        output("incomplete", BOOL, NULLABLE),
    ],
);

pub const METHOD_GET_GROUP_RECORD: Symbol = method_full(
    "GetGroupRecord",
    SUPPORTS_MORE,
    &[
        comment("The numeric 32bit UNIX GID of the record, if look-up by GID is desired."),
        input("gid", INT, NULLABLE),
        comment("The UNIX group name of the record, if look-up by name is desired."),
        input("groupName", STRING, NULLABLE),
        comment(
            "The userdb provider service to search on. Must be set to the base name of the userdb entrypoint socket. This is necessary in order to support services that implement multiple userdb services on the same socket.",
        ),
        comment("Additional names to search for in a fuzzy fashion."),
        input("fuzzyNames", STRING, NULLABLE | ARRAY),
        comment("Group dispositions to limit search by."),
        input("dispositionMask", STRING, NULLABLE | ARRAY),
        comment("Minimum GID to restrict search too."),
        input("gidMin", INT, NULLABLE),
        comment("Maximum GID to restrict search too."),
        input("gidMax", INT, NULLABLE),
        comment("The UUID to restrict search to."),
        input("uuid", STRING, NULLABLE),
        comment(
            "The userdb provider to search on. Must be set to the name of the userdb entrypoint socket. This is necessary in order to support services that implement multiple userdb services on the same socket.",
        ),
        input("service", STRING, 0),
        comment("The retrieved group record."),
        output("record", OBJECT, 0),
        comment(
            "If set to true, indicates that the group record is not complete, i.e. that the 'privileged' section has been stripped because the client lacks the privileges to access it.",
        ),
        output("incomplete", BOOL, NULLABLE),
    ],
);

pub const METHOD_GET_MEMBERSHIPS: Symbol = method_full(
    "GetMemberships",
    SUPPORTS_MORE,
    &[
        comment("The UNIX user name of the user to search for memberships for."),
        input("userName", STRING, NULLABLE),
        comment("The UNIX group name of the group to search for memberships for."),
        input("groupName", STRING, NULLABLE),
        comment(
            "The userdb provider to search on. Must be set to the base name of the userdb entrypoint socket. This is necessary in order to support services that implement multiple userdb services on the same socket.",
        ),
        input("service", STRING, 0),
        comment("The UNIX user name of a discovered membership relationship."),
        output("userName", STRING, 0),
        comment("The UNIX group name of a discovered membership relationship."),
        output("groupName", STRING, 0),
    ],
);

pub const ERROR_NO_RECORD_FOUND: Symbol = error("NoRecordFound", &[]);

pub const ERROR_BAD_SERVICE: Symbol = error("BadService", &[]);

pub const ERROR_SERVICE_NOT_AVAILABLE: Symbol = error("ServiceNotAvailable", &[]);

pub const ERROR_CONFLICTING_RECORD_FOUND: Symbol = error("ConflictingRecordFound", &[]);

pub const ERROR_ENUMERATION_NOT_SUPPORTED: Symbol = error("EnumerationNotSupported", &[]);

pub const ERROR_NON_MATCHING_RECORD_FOUND: Symbol = error("NonMatchingRecordFound", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_USER_DATABASE: Interface = interface(
    "io.systemd.UserDatabase",
    &[
        interface_comment("APIs for querying user and group records."),
        symbol_comment(
            "Retrieve one or more user records. Look-up is either keyed by UID or user name, or if neither is specified all known records are enumerated.",
        ),
        METHOD_GET_USER_RECORD,
        symbol_comment(
            "Retrieve one or more group records. Look-up is either keyed by GID or group name, or if neither is specified all known records are enumerated.",
        ),
        METHOD_GET_GROUP_RECORD,
        symbol_comment("Retrieve membership relationships between users and groups."),
        METHOD_GET_MEMBERSHIPS,
        symbol_comment("Error indicating that no matching user or group record was found."),
        ERROR_NO_RECORD_FOUND,
        symbol_comment(
            "Error indicating that the contacted service does not implement the specified service name.",
        ),
        ERROR_BAD_SERVICE,
        symbol_comment(
            "Error indicating that the backing service currently is not operational and no answer can be provided.",
        ),
        ERROR_SERVICE_NOT_AVAILABLE,
        symbol_comment(
            "Error indicating that there's a user record matching either UID/GID or the user/group name, but not both at the same time.",
        ),
        ERROR_CONFLICTING_RECORD_FOUND,
        symbol_comment(
            "Error indicating that there's a user record matching the primary UID/GID or user/group, but that doesn't match the additional specified matches.",
        ),
        ERROR_NON_MATCHING_RECORD_FOUND,
        symbol_comment(
            "Error indicating that retrieval of user/group records on this service is only supported if either user/group name or UID/GID are specified, but not if nothing is specified.",
        ),
        ERROR_ENUMERATION_NOT_SUPPORTED,
    ],
);
