use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const TYPE_WELL_KNOWN: Symbol = enum_type(
    "WellKnown",
    &[
        enum_value("base"),
        enum_value("hostname"),
        enum_value("region"),
        enum_value("zone"),
        enum_value("ipv4_public"),
        enum_value("ipv6_public"),
        enum_value("ssh_key"),
        enum_value("userdata"),
        enum_value("userdata_base"),
        enum_value("userdata_base64"),
    ],
);

pub const METHOD_GET: Symbol = method(
    "Get",
    &[
        comment("The key to retrieve"),
        input("key", STRING, NULLABLE),
        comment("Start with a well-known key"),
        input_by_type("wellKnown", "WellKnown", NULLABLE),
        comment("The network interface to use"),
        input("interface", INT, NULLABLE),
        comment("Refresh cached data if older (CLOCK_BOOTTIME, µs)"),
        input("refreshUSec", INT, NULLABLE),
        comment("Whether to accept cached data"),
        input("cache", BOOL, NULLABLE),
        comment("The firewall mark value to use"),
        input("firewallMark", INT, NULLABLE),
        comment("Controls whether to wait for connectivity"),
        input("wait", BOOL, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("The data in Base64 encoding."),
        output("data", STRING, 0),
        comment("The interface the data was found on."),
        output("interface", INT, NULLABLE),
    ],
);

pub const METHOD_GET_VENDOR_INFO: Symbol = method(
    "GetVendorInfo",
    &[
        comment("The detected cloud vendor"),
        output("vendor", STRING, NULLABLE),
        comment("The URL to acquire the token from"),
        output("tokenUrl", STRING, NULLABLE),
        comment("The HTTP header to configure the refresh timeout for the token in"),
        output("refreshHeaderName", STRING, NULLABLE),
        comment("The base URL to acquire the data from"),
        output("dataUrl", STRING, NULLABLE),
        comment("A suffix to append to the data URL"),
        output("dataUrlSuffix", STRING, NULLABLE),
        comment("The HTTP header to pass the token in when requesting data"),
        output("tokenHeaderName", STRING, NULLABLE),
        comment("Additional HTTP headers to pass when acquiring data"),
        output("extraHeader", STRING, NULLABLE | ARRAY),
        comment("IPv4 address of IMDS server"),
        output("addressIPv4", INT, NULLABLE | ARRAY),
        comment("IPv6 address of IMDS server"),
        output("addressIPv6", INT, NULLABLE | ARRAY),
        comment("Well-known fields"),
        output("wellKnown", OBJECT, NULLABLE),
    ],
);

pub const ERROR_KEY_NOT_FOUND: Symbol = error("KeyNotFound", &[]);

pub const ERROR_WELL_KNOWN_KEY_UNSET: Symbol = error("WellKnownKeyUnset", &[]);

pub const ERROR_NOT_AVAILABLE: Symbol = error("NotAvailable", &[]);

pub const ERROR_NOT_SUPPORTED: Symbol = error("NotSupported", &[]);

pub const ERROR_COMMUNICATION_FAILURE: Symbol = error("CommunicationFailure", &[]);

pub const ERROR_TIMEOUT: Symbol = error("Timeout", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_INSTANCE_METADATA: Interface = interface(
    "io.systemd.InstanceMetadata",
    &[
        interface_comment("APIs for acquiring cloud IMDS information."),
        symbol_comment("Well known data fields"),
        TYPE_WELL_KNOWN,
        symbol_comment("Acquire data."),
        METHOD_GET,
        symbol_comment("Get information about cloud vendor and IMDS connectivity."),
        METHOD_GET_VENDOR_INFO,
        symbol_comment("The requested key is not found on the IMDS server."),
        ERROR_KEY_NOT_FOUND,
        symbol_comment("IMDS is disabled or otherwise not available."),
        ERROR_NOT_AVAILABLE,
        symbol_comment("IMDS is not supported."),
        ERROR_NOT_SUPPORTED,
        symbol_comment("Well-known key is not set."),
        ERROR_WELL_KNOWN_KEY_UNSET,
        symbol_comment("Communication with IMDS failed."),
        ERROR_COMMUNICATION_FAILURE,
        symbol_comment("Timeout reached"),
        ERROR_TIMEOUT,
    ],
);
