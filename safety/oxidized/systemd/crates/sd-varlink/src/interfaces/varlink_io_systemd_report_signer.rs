use crate::idl::*;

pub const METHOD_SIGN: Symbol = method(
    "Sign",
    &[
        comment("The digest of the data to sign."),
        input("digest", STRING, 0),
        comment(
            "The digest algorithm used for the digest field above. For now this is always SHA256, but this might be changed eventually.",
        ),
        input("algorithm", STRING, 0),
        comment("An array of signature objects"),
        output("data", OBJECT, ARRAY),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_REPORT_SIGNER: Interface = interface(
    "io.systemd.Report.Signer",
    &[
        interface_comment(
            "Backend API for signing reports. This interface shall be implemented by services linked into /run/systemd/report.sign/.",
        ),
        symbol_comment(
            "Sign a report, identified by a digest. This may return zero, one or more signatures, as appropriate. For example some backend might have multiple keys or algorithms available, that are appropriate, in which case it can generate multiple signatures.",
        ),
        METHOD_SIGN,
    ],
);
