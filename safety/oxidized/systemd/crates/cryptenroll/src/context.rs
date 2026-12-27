//! `src/cryptenroll/cryptenroll.h`: what is to be done, for the command line as well as for Varlink.

use std::fmt;
use std::rc::Rc;

use sd_basic::Result;
use sd_basic::memory_util::Erased;
use sd_basic::string_table;
use sd_basic::time::Usec;
use sd_shared::crypto_util::{ARGON2ID_PARAMETERS_DEFAULT, Argon2IdParameters};
use sd_tpm2::tpm2_util::Tpm2PCRValue;

string_table! {
    pub enum EnrollType {
        Password = "password",
        Recovery = "recovery",
        Pkcs11 = "pkcs11",
        Fido2 = "fido2",
        Tpm2 = "tpm2",
    }
}

impl EnrollType {
    /// Its bit in a mask of types.
    pub fn bit(self) -> u32 {
        1 << self as u32
    }

    /// The type of the token in the header that goes with the slot. A password has none.
    pub fn luks2_token_type(self) -> Option<&'static str> {
        match self {
            Self::Password => None,
            Self::Recovery => Some("systemd-recovery"),
            Self::Pkcs11 => Some("systemd-pkcs11"),
            Self::Fido2 => Some("systemd-fido2"),
            Self::Tpm2 => Some("systemd-tpm2"),
        }
    }

    pub fn from_luks2_token_type(s: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|t| t.luks2_token_type() == Some(s))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnlockType {
    #[default]
    Password,
    Keyfile,
    Fido2,
    Tpm2,
    Empty,
    /// Whatever needs nobody to be there.
    Headless,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WipeScope {
    /// Only what else is selected
    #[default]
    Explicit,
    All,
    EmptyPassphrase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tpm2WithPin {
    No,
    Yes,
    /// Without Argon2id, as up to version 251
    Direct,
}

/// Which gestures a FIDO2 token shall ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fido2LockWith {
    pub client_pin: bool,
    pub user_presence: bool,
    pub user_verification: bool,
}

impl Default for Fido2LockWith {
    fn default() -> Self {
        Self {
            client_pin: true,
            user_presence: true,
            user_verification: false,
        }
    }
}

/// Whoever wants to know how far it is
#[derive(Clone)]
pub struct Progress(pub Rc<dyn Fn(&str) -> Result>);

impl fmt::Debug for Progress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Progress")
    }
}

#[derive(Clone, Debug)]
pub struct EnrollContext {
    pub enroll_type: Option<EnrollType>,
    pub unlock_type: UnlockType,
    pub node: String,

    pub unlock_keyfile: Option<String>,
    /// `None` is any, here and for the devices below.
    pub unlock_fido2_device: Option<String>,
    pub unlock_tpm2_device: Option<String>,
    pub unlock_password: Option<Erased>,

    /// The password to enroll. Without it there is $NEWPASSWORD, or somebody is asked.
    pub passphrase: Option<Erased>,

    pub fido2_device: Option<String>,
    pub fido2_salt_file: Option<String>,
    pub fido2_parameters_in_header: bool,
    pub fido2_lock_with: Fido2LockWith,
    /// A COSE algorithm, `None` for the default
    pub fido2_cred_alg: Option<i32>,
    pub fido2_pin: Option<Erased>,

    pub pkcs11_token_uri: Option<String>,

    pub tpm2_device: Option<String>,
    /// 0 is the storage root key.
    pub tpm2_seal_key_handle: u32,
    pub tpm2_device_key: Option<String>,
    pub tpm2_hash_pcr_values: Vec<Tpm2PCRValue>,
    pub tpm2_pin: Tpm2WithPin,
    /// 0 for what the benchmark shall find out
    pub tpm2_argon2id_params: Argon2IdParameters,
    pub tpm2_argon2id_iter_time: Option<Usec>,
    pub tpm2_public_key: Option<String>,
    /// Whether to look for a public key if none is given
    pub tpm2_load_public_key: bool,
    pub tpm2_public_key_policyref: Option<String>,
    pub tpm2_public_key_pcr_mask: u32,
    pub tpm2_signature: Option<String>,
    pub tpm2_pcrlock: Option<String>,

    pub wipe_slots: Vec<i32>,
    pub wipe_slots_scope: WipeScope,
    /// The bits of the types whose slots to wipe
    pub wipe_slots_mask: u32,
    /// The slot that was just enrolled
    pub wipe_except_slot: Option<i32>,

    /// Without this nobody is asked, and no secrets are printed. If something is missing that fails with `ENOPKG`.
    pub interactive: bool,
    /// A Varlink client that asked for more than one reply
    pub progress: Option<Progress>,
}

impl Default for EnrollContext {
    fn default() -> Self {
        Self {
            enroll_type: None,
            unlock_type: UnlockType::Password,
            node: String::new(),
            unlock_keyfile: None,
            unlock_fido2_device: None,
            unlock_tpm2_device: None,
            unlock_password: None,
            passphrase: None,
            fido2_device: None,
            fido2_salt_file: None,
            fido2_parameters_in_header: true,
            fido2_lock_with: Fido2LockWith::default(),
            fido2_cred_alg: None,
            fido2_pin: None,
            pkcs11_token_uri: None,
            tpm2_device: None,
            tpm2_seal_key_handle: 0,
            tpm2_device_key: None,
            tpm2_hash_pcr_values: Vec::new(),
            tpm2_pin: Tpm2WithPin::No,
            tpm2_argon2id_params: ARGON2ID_PARAMETERS_DEFAULT,
            tpm2_argon2id_iter_time: None,
            tpm2_public_key: None,
            tpm2_load_public_key: true,
            tpm2_public_key_policyref: None,
            tpm2_public_key_pcr_mask: 0,
            tpm2_signature: None,
            tpm2_pcrlock: None,
            wipe_slots: Vec::new(),
            wipe_slots_scope: WipeScope::Explicit,
            wipe_slots_mask: 0,
            wipe_except_slot: None,
            interactive: true,
            progress: None,
        }
    }
}

impl EnrollContext {
    pub fn notify_state(&self, state: &str) -> Result {
        self.progress.as_ref().map_or(Ok(()), |p| (p.0)(state))
    }

    pub fn wipe_requested(&self) -> bool {
        !self.wipe_slots.is_empty()
            || self.wipe_slots_scope != WipeScope::Explicit
            || self.wipe_slots_mask != 0
    }
}
