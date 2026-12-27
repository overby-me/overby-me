use crate::idl::*;

pub const METHOD_GET_INFO: Symbol = method(
    "GetInfo",
    &[
        comment("String identifying the vendor of this service"),
        output("vendor", STRING, 0),
        comment("String identifying the product implementing this service"),
        output("product", STRING, 0),
        comment("Version string of this product"),
        output("version", STRING, 0),
        comment("Web URL pointing to additional information about this service"),
        output("url", STRING, 0),
        comment("List of interfaces implemented by this service"),
        output("interfaces", STRING, ARRAY),
    ],
);

pub const METHOD_GET_INTERFACE_DESCRIPTION: Symbol = method(
    "GetInterfaceDescription",
    &[
        comment("Name of interface to query interface description of"),
        input("interface", STRING, 0),
        comment("Interface description in Varlink IDL format"),
        output("description", STRING, 0),
    ],
);

pub const ERROR_INTERFACE_NOT_FOUND: Symbol = error(
    "InterfaceNotFound",
    &[
        comment("Name of interface that was called but does not exist"),
        field("interface", STRING, 0),
    ],
);

pub const ERROR_METHOD_NOT_FOUND: Symbol = error(
    "MethodNotFound",
    &[
        comment("Name of method that was called but does not exist"),
        field("method", STRING, 0),
    ],
);

pub const ERROR_METHOD_NOT_IMPLEMENTED: Symbol = error(
    "MethodNotImplemented",
    &[
        comment("Name of method that was called but is not implemented"),
        field("method", STRING, 0),
    ],
);

pub const ERROR_INVALID_PARAMETER: Symbol = error(
    "InvalidParameter",
    &[
        comment("Name of the invalid parameter"),
        field("parameter", STRING, 0),
    ],
);

pub const ERROR_PERMISSION_DENIED: Symbol = error("PermissionDenied", &[]);

pub const ERROR_EXPECTED_MORE: Symbol = error("ExpectedMore", &[]);

pub static VL_INTERFACE_ORG_VARLINK_SERVICE: Interface = interface(
    "org.varlink.service",
    &[
        interface_comment("General Varlink service interface"),
        symbol_comment("Get service meta information"),
        METHOD_GET_INFO,
        symbol_comment("Get description of an implemented interface in Varlink IDL format"),
        METHOD_GET_INTERFACE_DESCRIPTION,
        symbol_comment("Error returned if a method is called on an unknown interface"),
        ERROR_INTERFACE_NOT_FOUND,
        symbol_comment("Error returned if an unknown method is called on an known interface"),
        ERROR_METHOD_NOT_FOUND,
        symbol_comment("Error returned if a method is called that is known but not implemented"),
        ERROR_METHOD_NOT_IMPLEMENTED,
        symbol_comment("Error returned if a method is called with an invalid parameter"),
        ERROR_INVALID_PARAMETER,
        symbol_comment("General permission error"),
        ERROR_PERMISSION_DENIED,
        symbol_comment(
            "A method was called with the 'more' flag off, but it may only be called with the flag turned on",
        ),
        ERROR_EXPECTED_MORE,
    ],
);
