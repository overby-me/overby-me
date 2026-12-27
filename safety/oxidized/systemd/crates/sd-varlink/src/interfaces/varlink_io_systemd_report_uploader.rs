use crate::idl::*;

pub const METHOD_UPLOAD: Symbol = method(
    "Upload",
    &[
        comment(
            "Report data as JSON variant. Either this field or reportData (below) have to be specified. This mode is used if signing is not used, and hence a precise binary formatting of the JSON data is not relevant.",
        ),
        input("report", OBJECT, NULLABLE),
        comment(
            "Report data in Base64. Either this field or report (above) have to be specified. This mode is used if signing is enabled, as a precise binary formatting of the JSON data is important to authenticate the signature. This data contains a JSON-SEQ compliant stream of objects, the first being the report, the following ones signature objects.",
        ),
        input("reportData", STRING, NULLABLE),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_REPORT_UPLOADER: Interface = interface(
    "io.systemd.Report.Uploader",
    &[
        interface_comment(
            "Backend API for uploading reports. This interface shall be implemented by services linked into /run/systemd/report.upload/",
        ),
        symbol_comment("Upload a report now."),
        METHOD_UPLOAD,
    ],
);
