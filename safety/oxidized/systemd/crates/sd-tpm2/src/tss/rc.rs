//! Return codes, and their text as Tss2_RC_Decode() of tss2-rc has it.

use std::fmt;

use super::constants::*;

/// A TSS2_RC other than success: the layer that failed in the upper half, for layer 0 a TPM2_RC in the lower half.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Tss2Rc(pub u32);

const LAYER_SHIFT: u32 = 16;
const LAYER_ESYS: u32 = 7 << LAYER_SHIFT;
const LAYER_SYS: u32 = 8 << LAYER_SHIFT;
const LAYER_MU: u32 = 9 << LAYER_SHIFT;
const LAYER_TCTI: u32 = 10 << LAYER_SHIFT;

impl Tss2Rc {
    pub const ESYS_GENERAL_FAILURE: Self = Self(LAYER_ESYS + 1);
    pub const ESYS_NOT_IMPLEMENTED: Self = Self(LAYER_ESYS + 2);
    pub const ESYS_BAD_SEQUENCE: Self = Self(LAYER_ESYS + 7);
    pub const ESYS_BAD_VALUE: Self = Self(LAYER_ESYS + 11);
    pub const ESYS_MALFORMED_RESPONSE: Self = Self(LAYER_ESYS + 17);
    pub const ESYS_BAD_TR: Self = Self(LAYER_ESYS + 24);
    pub const ESYS_MULTIPLE_DECRYPT_SESSIONS: Self = Self(LAYER_ESYS + 25);
    pub const ESYS_MULTIPLE_ENCRYPT_SESSIONS: Self = Self(LAYER_ESYS + 26);
    pub const ESYS_RSP_AUTH_FAILED: Self = Self(LAYER_ESYS + 27);
    /// What tss2-mu says about a TPML with too many elements
    pub const SYS_MALFORMED_RESPONSE: Self = Self(LAYER_SYS + 17);
    pub const MU_INSUFFICIENT_BUFFER: Self = Self(LAYER_MU + 6);
    pub const MU_BAD_VALUE: Self = Self(LAYER_MU + 11);
    pub const TCTI_NOT_IMPLEMENTED: Self = Self(LAYER_TCTI + 2);
    pub const TCTI_NO_CONNECTION: Self = Self(LAYER_TCTI + 8);
    pub const TCTI_TRY_AGAIN: Self = Self(LAYER_TCTI + 9);
    pub const TCTI_IO_ERROR: Self = Self(LAYER_TCTI + 10);
    pub const TCTI_MALFORMED_RESPONSE: Self = Self(LAYER_TCTI + 17);

    /// Whether the TPM said so, or the resource manager in front of it.
    pub fn is_answer(self) -> bool {
        matches!(self.0 >> LAYER_SHIFT, 0 | 11 | 12)
    }

    /// Whether the response came from the TPM itself.
    pub fn is_tpm(self) -> bool {
        self.0 >> LAYER_SHIFT == 0
    }

    /// The error without the number of the parameter, handle or session it is about.
    pub fn without_position(self) -> u32 {
        if self.0 & TPM2_RC_FMT1 != 0 {
            self.0 & !(TPM2_RC_N_MASK | 0x040)
        } else {
            self.0
        }
    }
}

#[rustfmt::skip]
static FMT1_ERR_STRS: &[Option<&str>] = &[
    None,
    Some("asymmetric algorithm not supported or not correct"),
    Some("inconsistent attributes"),
    Some("hash algorithm not supported or not appropriate"),
    Some("value is out of range or is not correct for the context"),
    Some("hierarchy is not enabled or is not correct for the use"),
    None,
    Some("key size is not supported"),
    Some("mask generation function not supported"),
    Some("mode of operation not supported"),
    Some("the type of the value is not appropriate for the use"),
    Some("the handle is not correct for the use"),
    Some("unsupported key derivation function or function not appropriate for use"),
    Some("value was out of allowed range"),
    Some("the authorization HMAC check failed and DA counter incremented"),
    Some("invalid nonce size or nonce value mismatch"),
    Some("authorization requires assertion of PP"),
    None,
    Some("unsupported or incompatible scheme"),
    None,
    None,
    Some("structure is the wrong size"),
    Some("unsupported symmetric algorithm or key size or not appropriate for instance"),
    Some("incorrect structure tag"),
    Some("union selector is incorrect"),
    None,
    Some("the TPM was unable to unmarshal a value because there were not enough octets in the input buffer"),
    Some("the signature is not valid"),
    Some("key fields are not compatible with the selected use"),
    Some("a policy check failed"),
    None,
    Some("integrity check failed"),
    Some("invalid ticket"),
    Some("reserved bits not set to zero as required"),
    Some("authorization failure without DA implications"),
    Some("the policy has expired"),
    Some("the commandCode in the policy is not the commandCode of the command or the command code in a policy command references a command that is not implemented"),
    Some("public and sensitive portions of an object are not cryptographically bound"),
    Some("curve not supported"),
    Some("point is not on the required curve"),
    Some("the command requires the firmware secret but the firmware secret is unavailable"),
    Some("the command requires the firmware SVN secret but the firmware SVN secret is unavailable"),
];

#[rustfmt::skip]
static FMT0_WARN_STRS: &[Option<&str>] = &[
    None,
    Some("gap for context ID is too large"),
    Some("out of memory for object contexts"),
    Some("out of memory for session contexts"),
    Some("out of shared objectsession memory or need space for internal operations"),
    Some("out of session handles"),
    Some("out of object handles"),
    Some("bad locality"),
    Some("the TPM has suspended operation on the command forward progress was made and the command may be retried"),
    Some("the command was canceled"),
    Some("TPM is performing selftests"),
    None,
    None,
    None,
    None,
    None,
    Some("the 1st handle in the handle area references a transient object or session that is not loaded"),
    Some("the 2nd handle in the handle area references a transient object or session that is not loaded"),
    Some("the 3rd handle in the handle area references a transient object or session that is not loaded"),
    Some("the 4th handle in the handle area references a transient object or session that is not loaded"),
    Some("the 5th handle in the handle area references a transient object or session that is not loaded"),
    Some("the 6th handle in the handle area references a transient object or session that is not loaded"),
    Some("the 7th handle in the handle area references a transient object or session that is not loaded"),
    None,
    Some("the 1st authorization session handle references a session that is not loaded"),
    Some("the 2nd authorization session handle references a session that is not loaded"),
    Some("the 3rd authorization session handle references a session that is not loaded"),
    Some("the 4th authorization session handle references a session that is not loaded"),
    Some("the 5th session handle references a session that is not loaded"),
    Some("the 6th session handle references a session that is not loaded"),
    Some("the 7th authorization session handle references a session that is not loaded"),
    None,
    Some("the TPM is rate limiting accesses to prevent wearout of NV"),
    Some("authorizations for objects subject to DA protection are not allowed at this time because the TPM is in DA lockout mode"),
    Some("the TPM was not able to start the command"),
    Some("the command may require writing of NV and NV is not current accessible"),
];

#[rustfmt::skip]
static FMT0_ERR_STRS: &[Option<&str>] = &[
    Some("TPM not initialized by TPM2_Startup or already initialized"),
    Some("commands not being accepted because of a TPM failure"),
    None,
    Some("improper use of a sequence handle"),
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some("not currently used"),
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some("not currently used"),
    None,
    None,
    None,
    None,
    None,
    None,
    Some("the command is disabled"),
    Some("command failed because audit sequence required exclusivity"),
    None,
    None,
    Some("authorization handle is not correct for command"),
    Some("command requires an authorization session for handle and it is not present"),
    Some("policy failure in math operation or an invalid authPolicy value"),
    Some("PCR check fail"),
    Some("PCR have changed since checked"),
    None,
    None,
    None,
    None,
    Some("For all commands, other than TPM2_FieldUpgradeData, this code indicates that the TPM is in field upgrade mode. For TPM2_FieldUpgradeData, this code indicates that the TPM is not in field upgrade mode"),
    Some("context ID counter is at maximum"),
    Some("authValue or authPolicy is not available for selected entity"),
    Some("a _TPM_Init and StartupCLEAR is required before the TPM can resume operation"),
    Some("the protection algorithms hash and symmetric are not reasonably balanced. The digest size of the hash must be larger than the key size of the symmetric algorithm."),
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    None,
    Some("command commandSize value is inconsistent with contents of the command buffer. Either the size is not the same as the octets loaded by the hardware interface layer or the value is not large enough to hold a command header"),
    Some("command code not supported"),
    Some("the value of authorizationSize is out of range or the number of octets in the Authorization Area is greater than required"),
    Some("use of an authorization session with a context command or another command that cannot have an authorization session"),
    Some("NV offset+size is out of range"),
    Some("Requested allocation size is larger than allowed"),
    Some("NV access locked"),
    Some("NV access authorization fails in command actions"),
    Some("an NV Index is used before being initialized or the state saved by TPM2_ShutdownSTATE could not be restored"),
    Some("insufficient space for NV allocation"),
    Some("NV Index or persistent object already defined"),
    None,
    None,
    None,
    Some("context in TPM2_ContextLoad is not valid"),
    Some("cpHash value already set or not correct for use"),
    Some("handle for parent is not a valid parent"),
    Some("some function needs testing"),
    Some("returned when an internal function cannot process a request due to an unspecified problem. This code is usually related to invalid parameters that are not properly filtered by the input unmarshaling code"),
    Some("the sensitive area did not unmarshal correctly after decryption"),
];

#[rustfmt::skip]
static TSS_ERR_STRS: &[Option<&str>] = &[
    Some("Catch all for all errors not otherwise specified"),
    Some("If called functionality isn't implemented"),
    Some("A context structure is bad"),
    Some("Passed in ABI version doesn't match called module's ABI version"),
    Some("A pointer is NULL that isn't allowed to be NULL."),
    Some("A buffer isn't large enough"),
    Some("Function called in the wrong order"),
    Some("Fails to connect to next lower layer"),
    Some("Operation timed out; function must be called again to be completed"),
    Some("IO failure"),
    Some("A parameter has a bad value"),
    Some("Operation not permitted."),
    Some("Session structures were sent, but command doesn't use them or doesn't use the specified number of them"),
    Some("If function called that uses decrypt parameter, but command doesn't support decrypt parameter."),
    Some("If function called that uses encrypt parameter, but command doesn't support decrypt parameter."),
    Some("If size of a parameter is incorrect"),
    Some("Response is malformed"),
    Some("Context not large enough"),
    Some("Response is not long enough"),
    Some("Unknown or unusable TCTI version"),
    Some("Functionality not supported"),
    Some("TCTI context is bad"),
    Some("Failed to allocate memory"),
    Some("The ESYS_TR resource object is bad"),
    Some("Multiple sessions were marked with attribute decrypt"),
    Some("Multiple sessions were marked with attribute encrypt"),
    Some("Authorizing the TPM response failed"),
    Some("No config is available"),
    Some("The provided path is bad"),
    Some("The object is not deletable"),
    Some("The provided path already exists"),
    Some("The key was not found"),
    Some("Signature verification failed"),
    Some("Hashes mismatch"),
    Some("Key is not duplicatable"),
    Some("The path was not found"),
    Some("No certificate"),
    Some("No PCR"),
    Some("PCR not resettable"),
    Some("The template is bad"),
    Some("Authorization failed"),
    Some("Authorization is unknown"),
    Some("NV is not readable"),
    Some("NV is too small"),
    Some("NV is not writable"),
    Some("The policy is unknown"),
    Some("The NV type is wrong"),
    Some("The name already exists"),
    Some("No TPM available"),
    Some("The key is bad"),
    Some("No handle provided"),
    Some("Provisioning was not executed."),
    Some("Already provisioned"),
];

fn table(strings: &[Option<&'static str>], n: u32) -> Option<&'static str> {
    strings.get(n as usize).copied().flatten()
}

fn tpm2_err_handler_fmt1(rc: u32) -> String {
    let n = (rc >> 8) & 0xf;
    let what = if rc & 0x40 != 0 {
        "parameter"
    } else if n & 0x8 == 0 {
        "handle"
    } else {
        "session"
    };
    let position = match n & 0x7 {
        0 => "unk".to_owned(),
        index => index.to_string(),
    };
    let error = rc & 0x3f;
    match table(FMT1_ERR_STRS, error) {
        Some(m) => format!("{what}({position}):{m}"),
        None => format!("{what}({position}):unknown error num: 0x{error:X}"),
    }
}

fn tpm2_err_handler_fmt0(rc: u32) -> Option<String> {
    let warning = rc & (1 << 11) != 0;
    let e = if warning { "warn" } else { "error" };
    let error = rc & 0x7f;
    if rc & (1 << 8) == 0 {
        return Some(format!("{e}(1.2): unknown version 1.2 error code"));
    }
    if rc & (1 << 10) != 0 {
        return Some(format!("{e}(2.0): Vendor specific error: 0x{error:X}"));
    }
    let m = table(
        if warning {
            FMT0_WARN_STRS
        } else {
            FMT0_ERR_STRS
        },
        error,
    )?;
    Some(format!("{e}(2.0): {m}"))
}

fn tpm2_ehandler(rc: u32) -> Option<String> {
    if rc & (1 << 7) != 0 {
        Some(tpm2_err_handler_fmt1(rc))
    } else {
        tpm2_err_handler_fmt0(rc)
    }
}

impl fmt::Display for Tss2Rc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let layer = (self.0 >> LAYER_SHIFT) & 0xff;
        let error = self.0 & 0xffff;
        let (name, text) = match layer {
            0 => ("tpm", tpm2_ehandler(error)),
            11 => ("rmt", tpm2_ehandler(error)),
            6..=10 | 13 => {
                let name = match layer {
                    6 => "fapi",
                    7 => "esapi",
                    8 => "sys",
                    9 => "mu",
                    10 => "tcti",
                    _ => "policy",
                };
                (
                    name,
                    error
                        .checked_sub(1)
                        .and_then(|n| table(TSS_ERR_STRS, n))
                        .map(str::to_owned),
                )
            }
            12 => return write!(f, "rm:0x{:X}", self.0),
            _ => return write!(f, "{layer}:0x{:X}", self.0),
        };
        match text {
            _ if error == 0 => write!(f, "{name}:success"),
            Some(t) => write!(f, "{name}:{t}"),
            None => write!(f, "{name}:0x{error:X}"),
        }
    }
}

impl fmt::Debug for Tss2Rc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:08x} ({self})", self.0)
    }
}

impl std::error::Error for Tss2Rc {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode() {
        assert_eq!(
            Tss2Rc(0x98e).to_string(),
            "tpm:session(1):the authorization HMAC check failed and DA counter incremented"
        );
        assert_eq!(
            Tss2Rc(0x1d5).to_string(),
            "tpm:parameter(1):structure is the wrong size"
        );
        assert_eq!(
            Tss2Rc(0x18b).to_string(),
            "tpm:handle(1):the handle is not correct for the use"
        );
        assert_eq!(
            Tss2Rc(0x922).to_string(),
            "tpm:warn(2.0): the TPM was not able to start the command"
        );
        assert_eq!(
            Tss2Rc(0x128).to_string(),
            "tpm:error(2.0): PCR have changed since checked"
        );
        assert_eq!(Tss2Rc(0xa000a).to_string(), "tcti:IO failure");
        assert_eq!(
            Tss2Rc::ESYS_RSP_AUTH_FAILED.to_string(),
            "esapi:Authorizing the TPM response failed"
        );
        assert_eq!(Tss2Rc(0x1df).without_position(), TPM2_RC_INTEGRITY);
    }
}
