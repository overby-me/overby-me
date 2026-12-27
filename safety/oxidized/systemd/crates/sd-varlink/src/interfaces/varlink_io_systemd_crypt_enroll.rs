use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const TYPE_ENROLL_MECHANISM: Symbol = enum_type(
    "EnrollMechanism",
    &[
        comment("A regular passphrase"),
        enum_value("password"),
        comment("A randomly generated recovery key"),
        enum_value("recovery"),
        comment("A PKCS#11 security token (not enrollable via this interface)"),
        enum_value("pkcs11"),
        comment("A FIDO2 security token"),
        enum_value("fido2"),
        comment("A TPM2 device (not enrollable via this interface)"),
        enum_value("tpm2"),
    ],
);

pub const METHOD_ENROLL: Symbol = method_full(
    "Enroll",
    SUPPORTS_MORE,
    &[
        comment("Path to the LUKS2 block device or image to operate on."),
        input("node", STRING, 0),
        comment(
            "Which kind of credential to enroll. Only 'password', 'recovery' and 'fido2' may be enrolled via this interface for now; 'pkcs11' and 'tpm2' are rejected with an InvalidParameter error, currently.",
        ),
        input_by_type("mechanism", "EnrollMechanism", 0),
        comment(
            "How to unlock the volume for the enrollment operation is inferred from which of the following fields are set: setting unlockPassword unlocks via that password, unlockKeyFile/unlockKeyFileDescriptor via a key file, unlockFido2Device via FIDO2, unlockTpm2Device via TPM2. Exactly one must be set.",
        ),
        input("unlockPassword", STRING, NULLABLE),
        comment("Path to a key file to unlock the volume with."),
        input("unlockKeyFile", STRING, NULLABLE),
        comment(
            "Index into the file descriptors passed along with this call, identifying a key file to unlock the volume with.",
        ),
        input("unlockKeyFileDescriptor", INT, NULLABLE),
        comment(
            "Path to a FIDO2 device to unlock the volume with. Leave the path empty to automatically discover a suitable device.",
        ),
        input("unlockFido2Device", STRING, NULLABLE),
        comment(
            "Path to a TPM2 device to unlock the volume with. Leave the path empty to automatically discover a suitable device.",
        ),
        input("unlockTpm2Device", STRING, NULLABLE),
        comment("The passphrase to enroll, when mechanism is 'password'. Contains key material."),
        input("password", STRING, NULLABLE),
        comment(
            "Path to the FIDO2 device to enroll, when mechanism is 'fido2'. Leave empty to automatically discover a suitable device.",
        ),
        input("fido2Device", STRING, NULLABLE),
        comment("The FIDO2 token PIN to use for enrollment. Contains key material."),
        input("fido2Pin", STRING, NULLABLE),
        comment(
            "Whether unlocking the FIDO2 enrollment shall require a client PIN. Defaults to true.",
        ),
        input("fido2WithClientPin", BOOL, NULLABLE),
        comment(
            "Whether unlocking the FIDO2 enrollment shall require user presence (touch). Defaults to true.",
        ),
        input("fido2WithUserPresence", BOOL, NULLABLE),
        comment(
            "Whether unlocking the FIDO2 enrollment shall require user verification. Defaults to false.",
        ),
        input("fido2WithUserVerification", BOOL, NULLABLE),
        comment("Explicit list of keyslot indexes to wipe after enrolling."),
        input("wipeSlots", INT, ARRAY | NULLABLE),
        comment("Wipe all already-enrolled slots of these types after enrolling."),
        input_by_type("wipeTypes", "EnrollMechanism", ARRAY | NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment(
            "The keyslot the new credential was enrolled into. Set on the terminating reply only.",
        ),
        output("slot", INT, NULLABLE),
        comment("The keyslots wiped as part of this call, if any."),
        output("wipedSlots", INT, ARRAY | NULLABLE),
        comment(
            "The generated recovery key, when mechanism is 'recoveryKey'. Contains key material.",
        ),
        output("recoveryKey", STRING, NULLABLE),
        comment(
            "Progress indicator, only sent on intermediate replies when 'more' was set. Currently the only value is 'touch', signalling that the FIDO2 token is waiting for a touch. Unset on the terminating reply.",
        ),
        output("state", STRING, NULLABLE),
    ],
);

pub const METHOD_LIST_SLOTS: Symbol = method_full(
    "ListSlots",
    REQUIRES_MORE,
    &[
        comment("Path to the LUKS2 block device or image to operate on."),
        input("node", STRING, 0),
        comment("A currently enrolled keyslot index."),
        output("slot", INT, NULLABLE),
        comment("The type of the keyslot."),
        output_by_type("type", "EnrollMechanism", NULLABLE),
    ],
);

pub const ERROR_VOLUME_UNDER_FOREIGN_MANAGEMENT: Symbol =
    error("VolumeUnderForeignManagement", &[]);

pub const ERROR_PASSWORD_REQUIRED: Symbol = error("PasswordRequired", &[]);

pub const ERROR_PASSWORD_INCORRECT: Symbol = error("PasswordIncorrect", &[]);

pub const ERROR_FIDO_DEVICE_NOT_FOUND: Symbol = error("FidoDeviceNotFound", &[]);

pub const ERROR_FIDO_ACTION_TIMEOUT: Symbol = error("FidoActionTimeout", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_CRYPT_ENROLL: Interface = interface(
    "io.systemd.CryptEnroll",
    &[
        interface_comment(
            "API for enrolling credentials into LUKS2 volumes via systemd-cryptenroll.",
        ),
        symbol_comment(
            "The credential types this interface knows about, used both as the enrollment mechanism and as the slot type reported by ListSlots.",
        ),
        TYPE_ENROLL_MECHANISM,
        symbol_comment(
            "Enroll a credential into a LUKS2 volume. When enrolling a FIDO2 token that requires user presence, the call must be made with the 'more' flag, so that the server can report when a touch is required via a 'touch' state notification.",
        ),
        METHOD_ENROLL,
        symbol_comment(
            "Enumerate the keyslots currently enrolled in a LUKS2 volume, one per reply. Must be called with the 'more' flag.",
        ),
        METHOD_LIST_SLOTS,
        symbol_comment(
            "The volume is managed by another subsystem (e.g. systemd-homed) and may not be enrolled into directly.",
        ),
        ERROR_VOLUME_UNDER_FOREIGN_MANAGEMENT,
        symbol_comment("A password is required to unlock the volume, but none was provided."),
        ERROR_PASSWORD_REQUIRED,
        symbol_comment("The provided password did not unlock the volume."),
        ERROR_PASSWORD_INCORRECT,
        symbol_comment("No matching FIDO2 device was found."),
        ERROR_FIDO_DEVICE_NOT_FOUND,
        symbol_comment("The FIDO2 token was not interacted with in time."),
        ERROR_FIDO_ACTION_TIMEOUT,
    ],
);
