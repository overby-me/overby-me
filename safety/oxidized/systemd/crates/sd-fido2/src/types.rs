//! What both ways have in common

use crate::{Error, Result};

/// A token that is there. The last two are what it says about itself, or empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub path: String,
    pub manufacturer: String,
    pub product: String,
}

/// `authenticatorGetInfo`: what a token says about itself, as far as somebody wants to know it
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pub extensions: Vec<String>,
    pub options: Vec<(String, bool)>,
}

/// What the key pair of a credential is for. systemd does not use it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    /// ECDSA with P-256 and SHA-256
    Es256 = -7,
    /// Ed25519
    EdDsa = -8,
    /// RSA with PKCS#1 v1.5 and SHA-256
    Rs256 = -257,
}

/// A credential that is to be made
#[derive(Clone, Copy, Debug)]
pub struct Credential<'a> {
    pub client_data_hash: &'a [u8; 32],
    pub rp_id: &'a str,
    pub rp_name: &'a str,
    pub user_id: &'a [u8],
    pub user_name: &'a str,
    pub user_display_name: Option<&'a str>,
    pub user_icon: Option<&'a str>,
    pub algorithm: Algorithm,
    /// Whether it can be used for the extension of this name
    pub hmac_secret: bool,
    /// The extension `credProtect`: 3 if it is not even to be found without user verification
    pub protection: Option<u8>,
    /// Resident key. For this and other options `None` leaves it to the token.
    pub rk: Option<bool>,
    /// User verification
    pub uv: Option<bool>,
}

/// What a credential is asked for
#[derive(Clone, Debug)]
pub struct Assertion<'a> {
    pub client_data_hash: &'a [u8; 32],
    pub rp_id: &'a str,
    pub credential_id: &'a [u8],
    pub(crate) salt: Option<&'a [u8]>,
    /// User presence
    pub up: Option<bool>,
    /// User verification
    pub uv: Option<bool>,
}

impl<'a> Assertion<'a> {
    /// `INVALID_ARGUMENT` for an empty ID.
    pub fn new(
        client_data_hash: &'a [u8; 32],
        rp_id: &'a str,
        credential_id: &'a [u8],
    ) -> Result<Self> {
        if credential_id.is_empty() {
            return Err(Error::INVALID_ARGUMENT);
        }
        Ok(Self {
            client_data_hash,
            rp_id,
            credential_id,
            salt: None,
            up: None,
            uv: None,
        })
    }

    /// Asks for the HMAC of this, with a key that the token has for the credential. `INVALID_ARGUMENT` unless it has 32 or 64 bytes.
    pub fn set_salt(&mut self, salt: &'a [u8]) -> Result {
        if !matches!(salt.len(), 32 | 64) {
            return Err(Error::INVALID_ARGUMENT);
        }
        self.salt = Some(salt);
        Ok(())
    }
}
