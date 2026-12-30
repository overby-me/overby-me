//! `messages.c`: what the errors of modules mean.

use std::fmt;

use crate::capi::CK_RV;

/// What a function of a module returned, other than `CKR_OK`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Error(pub CK_RV);

impl std::error::Error for Error {}

impl fmt::Display for Error {
    /// `p11_kit_strerror()`
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            0x0 | 0x8 | 0x51 | 0xb4 => "",
            0x1 | 0x50 => "The operation was cancelled",
            0x2 => "Insufficient memory available",
            0x3 => "The specified slot ID is not valid",
            0x5 => "Internal error",
            0x6 => "The operation failed",
            0x7 => "Invalid arguments",
            0x9 => "The module cannot create needed threads",
            0xa => "The module cannot lock data properly",
            0x10 => "The field is read-only",
            0x11 => "The field is sensitive and cannot be revealed",
            0x12 => "The field is invalid or does not exist",
            0x13 => "Invalid value for field",
            0x20 => "The data is not valid or unrecognized",
            0x21 => "The data is too long",
            0x30 => "An error occurred on the device",
            0x31 => "Insufficient memory available on the device",
            0x32 => "The device was removed or unplugged",
            0x40 => "The encrypted data is not valid or unrecognized",
            0x41 => "The encrypted data is too long",
            0x54 => "This operation is not supported",
            0x60 => "The key is missing or invalid",
            0x62 => "The key is the wrong size",
            0x63 => "The key is of the wrong type",
            0x64 => "No key is needed",
            0x65 => "The key is different than before",
            0x66 => "A key is needed",
            0x67 => "Cannot include the key in the digest",
            0x68 => "This operation cannot be done with this key",
            0x69 => "The key cannot be wrapped",
            0x6a => "Cannot export this key",
            0x70 => "The crypto mechanism is invalid or unrecognized",
            0x71 => "The crypto mechanism has an invalid argument",
            0x82 => "The object is missing or invalid",
            0x90 => "Another operation is already taking place",
            0x91 => "No operation is taking place",
            0xa0 => "The password or PIN is incorrect",
            0xa1 => "The password or PIN is invalid",
            0xa2 => "The password or PIN is of an invalid length",
            0xa3 => "The password or PIN has expired",
            0xa4 => "The password or PIN is locked",
            0xb0 => "The session is closed",
            0xb1 => "Too many sessions are active",
            0xb3 => "The session is invalid",
            0xb5 => "The session is read-only",
            0xb6 => "An open session exists",
            0xb7 => "A read-only session exists",
            0xb8 => "An administrator session exists",
            0xc0 => "The signature is bad or corrupted",
            0xc1 => "The signature is unrecognized or corrupted",
            0xd0 => "Certain required fields are missing",
            0xd1 => "Certain fields have invalid values",
            0xe0 => "The device is not present or unplugged",
            0xe1 => "The device is invalid or unrecognizable",
            0xe2 => "The device is write protected",
            0xf0 => "Cannot import because the key is invalid",
            0xf1 => "Cannot import because the key is of the wrong size",
            0xf2 => "Cannot import because the key is of the wrong type",
            0x100 => "You are already logged in",
            0x101 => "No user has logged in",
            0x102 => "The user's password or PIN is not set",
            0x103 => "The user is of an invalid type",
            0x104 => "Another user is already logged in",
            0x105 => "Too many users of different types are logged in",
            0x110 => "Cannot import an invalid key",
            0x112 => "Cannot import a key of the wrong size",
            0x113 => "Cannot export because the key is invalid",
            0x114 => "Cannot export because the key is of the wrong size",
            0x115 => "Cannot export because the key is of the wrong type",
            0x120 => "Unable to initialize the random number generator",
            0x121 => "No random number generator available",
            0x130 => "The crypto mechanism has an invalid parameter",
            0x150 => "Not enough space to store the result",
            0x160 => "The saved state is invalid",
            0x170 => "The information is sensitive and cannot be revealed",
            0x180 => "The state cannot be saved",
            0x190 => "The module has not been initialized",
            0x191 => "The module has already been initialized",
            0x1a0 => "Cannot lock data",
            0x1a1 => "The data cannot be locked",
            0x200 => "The request was rejected by the user",
            _ => "Unknown error",
        })
    }
}

impl Error {
    /// `CKR_OK` is no error.
    pub(crate) fn check(rv: CK_RV) -> crate::Result {
        if rv == 0 { Ok(()) } else { Err(Self(rv)) }
    }
}
