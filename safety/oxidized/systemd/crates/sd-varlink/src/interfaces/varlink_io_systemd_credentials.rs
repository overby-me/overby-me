use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};
use crate::idl::*;

pub const TYPE_SCOPE: Symbol = enum_type(
    "Scope",
    &[
        comment("Generate a system-bound credential"),
        enum_value("system"),
        comment("Generate a system and user bound credential"),
        enum_value("user"),
    ],
);

pub const TYPE_WITH_KEY: Symbol = enum_type(
    "WithKey",
    &[
        comment("Automatically pick the key to bind the credential to"),
        enum_value("auto"),
        comment(
            "Automatically pick the key to bind the credential to, but ensure it is accessible in the initrd, thus potentially leaving it unencrypted.",
        ),
        enum_value("auto_initrd"),
        comment("Bind to the host key only, i.e. not the TPM"),
        enum_value("host"),
        comment("Bind to the TPM only, not the host key"),
        enum_value("tpm2"),
        comment("Bind to the TPM only (using a public key identifying the UKI), not the host key"),
        enum_value("tpm2_with_public_key"),
        comment("Bind to both the TPM and the host key"),
        enum_value("host_tpm2"),
        comment("Bind to both the TPM (using a public key identifying the UKI) and the host key"),
        enum_value("host_tpm2_with_public_key"),
        comment(
            "Do not bind to either host key nor the TPM, thus using null encryption (this provides no authenticity nor confidentiality guarantees)",
        ),
        enum_value("null"),
    ],
);

pub const METHOD_ENCRYPT: Symbol = method(
    "Encrypt",
    &[
        comment(
            "The name for the encrypted credential, a string suitable for inclusion in a file name. If not specified no name is encoded in the credential. Typically, if this credential is stored on disk, this is how the file should be called, and permits authentication of the filename.",
        ),
        input("name", STRING, NULLABLE),
        comment(
            "Plaintext to encrypt. Suitable only for textual data. Either this field or 'data' (below) must be provided.",
        ),
        input("text", STRING, NULLABLE),
        comment(
            "Plaintext to encrypt, encoded in Base64. Suitable for binary data. Either this field or 'text' (above) must be provided.",
        ),
        input("data", STRING, NULLABLE),
        comment(
            "Timestamp to store in the credential. In µs since the UNIX epoch, i.e. Jan 1st 1970. If not specified the current time is used.",
        ),
        input("timestamp", INT, NULLABLE),
        comment(
            "Timestamp when to the credential should be considered invalid. In µs since the UNIX epoch. If not specified, the credential remains valid forever.",
        ),
        input("notAfter", INT, NULLABLE),
        comment(
            "The intended scope for the credential. One of 'system' or 'user'. If not specified defaults to 'system', unless an uid is specified (see below), in which case it default to 'user'.",
        ),
        input_by_type("scope", "Scope", NULLABLE),
        comment("Selects the type of key to encrypt this with"),
        input_by_type("withKey", "WithKey", NULLABLE),
        comment(
            "The numeric UNIX UID of the user the credential shall be scoped to. Only relevant if 'user' scope is selected (see above). If not specified and 'user' scope is selected defaults to the UID of the calling user, if that can be determined.",
        ),
        input("uid", INT, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment(
            "Encrypted credential in Base64 encoding. This can be stored in a credential file, for consumption in LoadEncryptedCredential= and similar calls. Note that the Base64 encoding should be retained when copied into a file.",
        ),
        output("blob", STRING, 0),
    ],
);

pub const METHOD_DECRYPT: Symbol = method(
    "Decrypt",
    &[
        comment(
            "The name of the encrypted credential. Must the same string specified when the credential was encrypted, in order to authenticate this. If not specified authentication of the credential name is not done.",
        ),
        input("name", STRING, NULLABLE),
        comment(
            "The encrypted credential in Base64 encoding. This corresponds of the 'blob' field returned by the 'Encrypt' method.",
        ),
        input("blob", STRING, 0),
        comment(
            "The timestamp to use when validating the credential's time validity range. If not specified the current time is used.",
        ),
        input("timestamp", INT, NULLABLE),
        comment(
            "The scope for this credential. If not specified no restrictions on the credential scope are made.",
        ),
        input_by_type("scope", "Scope", NULLABLE),
        comment(
            "If the 'user' scope is selected, specifies the numeric UNIX UID of the user the credential is associated with. If not specified this is automatically derived from the UID of the calling user, if that can be determined.",
        ),
        input("uid", INT, NULLABLE),
        comment(
            "If true allows decryption of credentials encrypted with the null key, if false does not allow it, if unset/null the default depends on whether a TPM device exists and SecureBoot is enabled.",
        ),
        input("allowNull", BOOL, NULLABLE),
        POLKIT_INPUT_COMMENT,
        POLKIT_INPUT,
        comment("The decrypted plaintext data in Base64 encoding."),
        output("data", STRING, 0),
    ],
);

pub const ERROR_BAD_FORMAT: Symbol = error("BadFormat", &[]);

pub const ERROR_NAME_MISMATCH: Symbol = error("NameMismatch", &[]);

pub const ERROR_TIME_MISMATCH: Symbol = error("TimeMismatch", &[]);

pub const ERROR_NO_SUCH_USER: Symbol = error("NoSuchUser", &[]);

pub const ERROR_BAD_SCOPE: Symbol = error("BadScope", &[]);

pub const ERROR_CANT_FIND_PCR_SIGNATURE: Symbol = error("CantFindPCRSignature", &[]);

pub const ERROR_NULL_KEY_NOT_ALLOWED: Symbol = error("NullKeyNotAllowed", &[]);

pub const ERROR_KEY_BELONGS_TO_OTHER_TPM: Symbol = error("KeyBelongsToOtherTPM", &[]);

pub const ERROR_TPM_IN_DICTIONARY_LOCKOUT: Symbol = error("TPMInDictionaryLockout", &[]);

pub const ERROR_UNEXPECTED_PCR_STATE: Symbol = error("UnexpectedPCRState", &[]);

pub const ERROR_PC_RS_KEPT_CHANGING: Symbol = error("PCRsKeptChanging", &[]);

pub const ERROR_NV_INDEX_UNUSABLE: Symbol = error("NVIndexUnusable", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_CREDENTIALS: Interface = interface(
    "io.systemd.Credentials",
    &[
        interface_comment("APIs for encrypting and decrypting service credentials."),
        symbol_comment("The intended scope for the credential."),
        TYPE_SCOPE,
        symbol_comment("Selects the key(s) to encrypt the credentials with."),
        TYPE_WITH_KEY,
        symbol_comment("Encrypts some plaintext data, returns an encrypted credential."),
        METHOD_ENCRYPT,
        symbol_comment("Decrypts an encrypted credential, returns plaintext data."),
        METHOD_DECRYPT,
        symbol_comment(
            "Indicates that a corrupt and unsupported encrypted credential was provided.",
        ),
        ERROR_BAD_FORMAT,
        symbol_comment("The specified name does not match the name stored in the credential."),
        ERROR_NAME_MISMATCH,
        symbol_comment("The credential's is no longer or not yet valid."),
        ERROR_TIME_MISMATCH,
        symbol_comment("The specified user does not exist."),
        ERROR_NO_SUCH_USER,
        symbol_comment("The credential does not match the selected scope."),
        ERROR_BAD_SCOPE,
        symbol_comment("PCR signature required for decryption, but not found."),
        ERROR_CANT_FIND_PCR_SIGNATURE,
        symbol_comment(
            "The key was encrypted with a null key, but that's not allowed during decryption.",
        ),
        ERROR_NULL_KEY_NOT_ALLOWED,
        symbol_comment(
            "The TPM integrity check for this key failed, key probably belongs to another TPM, or was corrupted.",
        ),
        ERROR_KEY_BELONGS_TO_OTHER_TPM,
        symbol_comment("The TPM is in dictionary lockout mode, cannot operate."),
        ERROR_TPM_IN_DICTIONARY_LOCKOUT,
        symbol_comment("Unexpected TPM PCR state of the system."),
        ERROR_UNEXPECTED_PCR_STATE,
        symbol_comment(
            "PCR values kept changing while unsealing the TPM2 secret, something on this system extends a PCR continuously.",
        ),
        ERROR_PC_RS_KEPT_CHANGING,
        symbol_comment(
            "The NV index referenced by the key is missing, unwritten, or unusable, it could be for another system.",
        ),
        ERROR_NV_INDEX_UNUSABLE,
    ],
);
