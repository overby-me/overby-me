use crate::idl::*;

pub const TYPE_SIGN_MODE: Symbol = enum_type(
    "SignMode",
    &[
        comment("Emit whatever signatures are available, never fail on signing."),
        enum_value("bestEffort"),
        comment("Require at least one signature; tolerate individual signer failures. (Default.)"),
        enum_value("requireOne"),
        comment("Require every signing mechanism to succeed with a signature."),
        enum_value("requireAll"),
    ],
);

pub const METHOD_GENERATE: Symbol = method(
    "Generate",
    &[
        comment(
            "Selects which metrics to include in the report, as an array of metric family names or prefixes thereof. If unset or empty all available metrics are included. This matches the [MATCH…] arguments of the systemd-report command line tool.",
        ),
        input("matches", STRING, ARRAY | NULLABLE),
        comment(
            "The generated report as a JSON object. This mode does not sign the report, hence a precise binary formatting of the JSON data is not relevant.",
        ),
        output("report", OBJECT, 0),
    ],
);

pub const METHOD_GENERATE_SIGNED: Symbol = method(
    "GenerateSigned",
    &[
        comment(
            "Selects which metrics to include in the report, as an array of metric family names or prefixes thereof. If unset or empty all available metrics are included. This matches the [MATCH…] arguments of the systemd-report command line tool.",
        ),
        input("matches", STRING, ARRAY | NULLABLE),
        comment("How to handle multiple signers. Defaults to requireOne if unset."),
        input_by_type("mode", "SignMode", NULLABLE),
        comment(
            "The generated, signed report in Base64. A precise binary formatting of the JSON data is important to authenticate the signature. This data contains a JSON-SEQ compliant stream of objects, the first being the report, the following ones signature objects.",
        ),
        output("reportData", STRING, 0),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_REPORT: Interface = interface(
    "io.systemd.Report",
    &[
        interface_comment(
            "Frontend API for generating system reports. This interface is implemented by systemd-report, which aggregates the metrics exposed by the io.systemd.Metrics services linked into /run/systemd/report/.",
        ),
        symbol_comment("Policy for how multiple signers are aggregated."),
        TYPE_SIGN_MODE,
        symbol_comment("Generate a report and return it as a JSON object."),
        METHOD_GENERATE,
        symbol_comment("Generate a signed report and return it Base64 encoded."),
        METHOD_GENERATE_SIGNED,
    ],
);
