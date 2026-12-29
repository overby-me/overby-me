//! The options of a line in /etc/crypttab: `parse_one_option()` and `parse_crypt_config()` of
//! `src/cryptsetup/cryptsetup.c`.

use sd_basic::ask_password_api::AskPasswordFlags;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::parse_util::{parse_boolean, safe_atoi, safe_atou, safe_atou64};
use sd_basic::path_util::path_is_absolute;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, parse_sec_fix_0};
use sd_basic::{
    Errno, Result, log_error_errno, log_warning, log_warning_errno, log_warning_errno_field,
};
use sd_cryptsetup::cryptsetup_util::CRYPT_ANY_SLOT;
use sd_cryptsetup::libfido2_util::Fido2EnrollFlags;
use sd_cryptsetup::pkcs11_util::pkcs11_uri_valid;
use sd_shared::log_error_synthetic;
use sd_tpm2::tpm2_util::{
    TPM2_PCR_SYSTEM_IDENTITY, TPM2_PCRS_MAX, tpm2_nvpcr_name_is_valid,
    tpm2_parse_pcr_argument_to_mask, tpm2_pcr_index_valid,
};

pub const CRYPT_SECTOR_SIZE: u32 = 512;
const CRYPT_MAX_SECTOR_SIZE: u32 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeType {
    /// Version 1 or 2, whatever it is.
    AnyLuks,
    Tcrypt,
    Bitlk,
    Plain,
}

impl VolumeType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AnyLuks => "LUKS",
            Self::Tcrypt => "TCRYPT",
            Self::Bitlk => "BITLK",
            Self::Plain => "PLAIN",
        }
    }
}

/// Which token: "auto", or this one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TokenChoice {
    #[default]
    None,
    Auto,
    This(String),
}

impl TokenChoice {
    pub fn is_some(&self) -> bool {
        *self != Self::None
    }

    pub fn as_deref(&self) -> Option<&str> {
        match self {
            Self::This(s) => Some(s),
            _ => None,
        }
    }

    fn parse(value: &str) -> Self {
        if value == "auto" {
            Self::Auto
        } else {
            Self::This(value.to_owned())
        }
    }
}

/// Upstream's `arg_*`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Args {
    pub volume_type: Option<VolumeType>,
    pub cipher: Option<String>,
    /// In bytes, 0 for the default
    pub key_size: u32,
    pub sector_size: u32,
    pub key_slot: i32,
    pub keyfile_size: u32,
    pub keyfile_offset: u64,
    pub keyfile_erase: bool,
    pub try_empty_password: bool,
    pub hash: Option<String>,
    pub header: Option<String>,
    /// 0 for no limit
    pub tries: u32,
    pub readonly: bool,
    pub verify: bool,
    pub password_cache_set: bool,
    pub ask_password_flags: AskPasswordFlags,
    pub discards: bool,
    pub same_cpu_crypt: bool,
    pub submit_from_crypt_cpus: bool,
    pub no_read_workqueue: bool,
    pub no_write_workqueue: bool,
    pub tcrypt_hidden: bool,
    pub tcrypt_system: bool,
    pub tcrypt_veracrypt: bool,
    pub tcrypt_veracrypt_pim: u32,
    pub tcrypt_keyfiles: Vec<String>,
    pub offset: u64,
    pub skip: u64,
    pub timeout: Usec,
    pub pkcs11_uri: TokenChoice,
    pub fido2_device: TokenChoice,
    pub fido2_cid: Option<Vec<u8>>,
    pub fido2_rp_id: Option<String>,
    /// What is asked of a token that has nothing in the header. The default is what version 248 did.
    pub fido2_manual_flags: Fido2EnrollFlags,
    pub tpm2_device: TokenChoice,
    pub tpm2_pcr_mask: Option<u32>,
    pub tpm2_signature: Option<String>,
    pub tpm2_pin: bool,
    pub tpm2_pcrlock: Option<String>,
    pub token_timeout_usec: Usec,
    /// Where the volume key is measured into
    pub tpm2_measure_pcr: Option<u32>,
    pub tpm2_measure_keyslot_nvpcr: Option<String>,
    pub link_keyring: Option<String>,
    pub link_key_type: Option<String>,
    pub link_key_description: Option<String>,
    pub fixate_volume_key: Option<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            volume_type: None,
            cipher: None,
            key_size: 0,
            sector_size: CRYPT_SECTOR_SIZE,
            key_slot: CRYPT_ANY_SLOT,
            keyfile_size: 0,
            keyfile_offset: 0,
            keyfile_erase: false,
            try_empty_password: false,
            hash: None,
            header: None,
            tries: 3,
            readonly: false,
            verify: false,
            password_cache_set: false,
            ask_password_flags: AskPasswordFlags::ACCEPT_CACHED | AskPasswordFlags::PUSH_CACHE,
            discards: false,
            same_cpu_crypt: false,
            submit_from_crypt_cpus: false,
            no_read_workqueue: false,
            no_write_workqueue: false,
            tcrypt_hidden: false,
            tcrypt_system: false,
            tcrypt_veracrypt: false,
            tcrypt_veracrypt_pim: 0,
            tcrypt_keyfiles: Vec::new(),
            offset: 0,
            skip: 0,
            timeout: USEC_INFINITY,
            pkcs11_uri: TokenChoice::None,
            fido2_device: TokenChoice::None,
            fido2_cid: None,
            fido2_rp_id: None,
            fido2_manual_flags: Fido2EnrollFlags::PIN_IF_NEEDED
                | Fido2EnrollFlags::UP_IF_NEEDED
                | Fido2EnrollFlags::UV_OMIT,
            tpm2_device: TokenChoice::None,
            tpm2_pcr_mask: None,
            tpm2_signature: None,
            tpm2_pin: false,
            tpm2_pcrlock: None,
            token_timeout_usec: 30 * USEC_PER_SEC,
            tpm2_measure_pcr: None,
            tpm2_measure_keyslot_nvpcr: None,
            link_keyring: None,
            link_key_type: None,
            link_key_description: None,
            fixate_volume_key: None,
        }
    }
}

/// The value, or `None` with a warning if it cannot be understood.
fn or_ignore<T>(option: &str, r: Result<T>) -> Option<T> {
    r.map_err(|e| log_warning_errno!(e, "Failed to parse {option}, ignoring"))
        .ok()
}

/// Sets the target, or leaves it with a warning.
fn set<T>(target: &mut T, option: &str, r: Result<T>) {
    if let Some(v) = or_ignore(option, r) {
        *target = v;
    }
}

fn parse_link_volume_key(args: &mut Args, value: &str) -> Result {
    let invalid = || {
        log_error_synthetic!(
            Errno::EINVAL,
            "Failed to parse link-volume-key= option value: {value}"
        )
    };
    // As `cryptsetup --link-vk-to-keyring`: KEYRING::%TYPE:DESCRIPTION, where the type can be left out.
    let (keyring, key) = value.split_once("::").ok_or_else(invalid)?;
    let keyring = if keyring.starts_with(['@', '%']) {
        keyring.to_owned()
    } else {
        // The library wants to be told that this is the name of a keyring.
        format!("%:{keyring}")
    };
    let (key_type, description) = match key.strip_prefix('%') {
        Some(k) => {
            let (key_type, description) = k.split_once(':').ok_or_else(invalid)?;
            (Some(key_type.to_owned()), description)
        }
        None => (None, key),
    };
    args.link_keyring = Some(keyring);
    args.link_key_type = key_type;
    args.link_key_description = Some(description.to_owned());
    Ok(())
}

// Options of Debian's crypttab that we do not know: check=, checkargs=, noearly, loud, quiet, keyscript=, initramfs
fn parse_one_option(args: &mut Args, option: &str) -> Result {
    let absolute = |what: &str, value: &str| {
        if path_is_absolute(value) {
            Ok(value.to_owned())
        } else {
            Err(log_error_synthetic!(
                Errno::EINVAL,
                "{what} path \"{value}\" is not absolute, refusing."
            ))
        }
    };

    // Without a value
    match option {
        // These are for the generator.
        "noauto" | "auto" | "nofail" | "fail" | "_netdev" | "keyfile-timeout" => return Ok(()),
        "keyfile-erase" => args.keyfile_erase = true,
        "readonly" | "read-only" => args.readonly = true,
        "verify" => args.verify = true,
        "allow-discards" | "discard" => args.discards = true,
        "same-cpu-crypt" => args.same_cpu_crypt = true,
        "submit-from-crypt-cpus" => args.submit_from_crypt_cpus = true,
        "no-read-workqueue" => args.no_read_workqueue = true,
        "no-write-workqueue" => args.no_write_workqueue = true,
        "luks" => args.volume_type = Some(VolumeType::AnyLuks),
        "bitlk" => args.volume_type = Some(VolumeType::Bitlk),
        "tcrypt" => args.volume_type = Some(VolumeType::Tcrypt),
        "tcrypt-hidden" | "tcrypthidden" => {
            args.volume_type = Some(VolumeType::Tcrypt);
            args.tcrypt_hidden = true;
        }
        "tcrypt-system" => {
            args.volume_type = Some(VolumeType::Tcrypt);
            args.tcrypt_system = true;
        }
        "tcrypt-veracrypt" | "veracrypt" => {
            args.volume_type = Some(VolumeType::Tcrypt);
            args.tcrypt_veracrypt = true;
        }
        "plain" | "swap" | "tmp" => args.volume_type = Some(VolumeType::Plain),
        "try-empty-password" => args.try_empty_password = true,
        "headless" => args.ask_password_flags |= AskPasswordFlags::HEADLESS,
        "x-initrd.attach" => {}
        _ => return parse_option_with_value(args, option, absolute),
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "a table: one arm for every option, most of them short"
)]
fn parse_option_with_value(
    args: &mut Args,
    option: &str,
    absolute: impl Fn(&str, &str) -> Result<String>,
) -> Result {
    type A = AskPasswordFlags;
    type F = Fido2EnrollFlags;

    let (name, val) = option.split_once('=').unwrap_or((option, ""));
    let known = option.contains('=');
    match name {
        _ if !known => {
            log_warning!("Encountered unknown /etc/crypttab option '{option}', ignoring.");
        }
        "keyfile-timeout" => {}
        "cipher" => args.cipher = Some(val.to_owned()),
        "size" => match or_ignore(option, safe_atou(val)) {
            Some(size) if size % 8 != 0 => log_warning!("size= not a multiple of 8, ignoring."),
            Some(size) => args.key_size = size / 8,
            None => {}
        },
        "sector-size" => match or_ignore(option, safe_atou(val)) {
            Some(size) if !size.is_power_of_two() => {
                log_warning!("sector-size= not a power of 2, ignoring.");
            }
            Some(size) if !(CRYPT_SECTOR_SIZE..=CRYPT_MAX_SECTOR_SIZE).contains(&size) => {
                log_warning!(
                    "sector-size= is outside of {CRYPT_SECTOR_SIZE} and {CRYPT_MAX_SECTOR_SIZE}, ignoring."
                );
            }
            Some(size) => args.sector_size = size,
            None => {}
        },
        "key-slot" | "keyslot" => {
            args.volume_type = Some(VolumeType::AnyLuks);
            set(&mut args.key_slot, option, safe_atoi(val));
        }
        "tcrypt-keyfile" => {
            args.volume_type = Some(VolumeType::Tcrypt);
            if path_is_absolute(val) {
                args.tcrypt_keyfiles.push(val.to_owned());
            } else {
                log_warning!("Key file path \"{val}\" is not absolute, ignoring.");
            }
        }
        "keyfile-size" => set(&mut args.keyfile_size, option, safe_atou(val)),
        "keyfile-offset" => set(&mut args.keyfile_offset, option, safe_atou64(val)),
        "keyfile-erase" => set(&mut args.keyfile_erase, option, parse_boolean(val)),
        "hash" => args.hash = Some(val.to_owned()),
        "header" => {
            if !matches!(
                args.volume_type,
                Some(VolumeType::AnyLuks | VolumeType::Tcrypt)
            ) {
                args.volume_type = Some(VolumeType::AnyLuks);
            }
            let header = absolute("Header", val)?;
            if args.header.is_some() {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Duplicate header= option, refusing."
                ));
            }
            args.header = Some(header);
        }
        "tries" => set(&mut args.tries, option, safe_atou(val)),
        "password-echo" => {
            if val == "masked" {
                args.ask_password_flags -= A::ECHO | A::SILENT;
                return Ok(());
            }
            match parse_boolean(val) {
                Ok(b) => {
                    args.ask_password_flags.set(A::ECHO, b);
                    args.ask_password_flags.set(A::SILENT, !b);
                }
                Err(e) => {
                    log_warning_errno_field!(
                        e,
                        "Invalid password-echo= option \"{val}\", ignoring."
                    );
                }
            }
        }
        "password-cache" => {
            if val == "read-only" {
                args.ask_password_flags |= A::ACCEPT_CACHED;
                args.ask_password_flags -= A::PUSH_CACHE;
            } else {
                match parse_boolean(val) {
                    Ok(b) => args
                        .ask_password_flags
                        .set(A::ACCEPT_CACHED | A::PUSH_CACHE, b),
                    Err(e) => {
                        log_warning_errno_field!(
                            e,
                            "Invalid password-cache= option \"{val}\", ignoring."
                        );
                        return Ok(());
                    }
                }
            }
            args.password_cache_set = true;
        }
        "veracrypt-pim" => set(&mut args.tcrypt_veracrypt_pim, option, safe_atou(val)),
        "tmp" => args.volume_type = Some(VolumeType::Plain),
        "timeout" => set(&mut args.timeout, option, parse_sec_fix_0(val)),
        "offset" => {
            args.offset =
                safe_atou64(val).map_err(|e| log_error_errno!(e, "Failed to parse {option}"))?;
        }
        "skip" => {
            args.skip =
                safe_atou64(val).map_err(|e| log_error_errno!(e, "Failed to parse {option}"))?;
        }
        "pkcs11-uri" => {
            if val != "auto" && !pkcs11_uri_valid(val) {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "pkcs11-uri= parameter expects a PKCS#11 URI, refusing."
                ));
            }
            args.pkcs11_uri = TokenChoice::parse(val);
        }
        "fido2-device" => args.fido2_device = TokenChoice::parse(val),
        "fido2-cid" => {
            args.fido2_cid = if val == "auto" {
                None
            } else {
                Some(
                    unbase64mem(val)
                        .map_err(|e| log_error_errno!(e, "Failed to decode FIDO2 CID data"))?,
                )
            };
            if !args.fido2_device.is_some() {
                args.fido2_device = TokenChoice::Auto;
            }
        }
        "fido2-rp" => args.fido2_rp_id = Some(val.to_owned()),
        "fido2-pin" | "fido2-up" | "fido2-uv" => {
            let (default, flag) = match name {
                "fido2-pin" => (F::PIN_IF_NEEDED, F::PIN),
                "fido2-up" => (F::UP_IF_NEEDED, F::UP),
                _ => (F::UV_OMIT, F::UV),
            };
            if let Some(b) = or_ignore(option, parse_boolean(val)) {
                args.fido2_manual_flags -= default;
                args.fido2_manual_flags.set(flag, b);
            }
        }
        "tpm2-device" => args.tpm2_device = TokenChoice::parse(val),
        "tpm2-pcrs" => tpm2_parse_pcr_argument_to_mask(val, &mut args.tpm2_pcr_mask)?,
        "tpm2-signature" => args.tpm2_signature = Some(absolute("TPM2 signature", val)?),
        "tpm2-pin" => set(&mut args.tpm2_pin, option, parse_boolean(val)),
        "tpm2-pcrlock" => args.tpm2_pcrlock = Some(absolute("TPM2 pcrlock policy", val)?),
        "tpm2-measure-pcr" => match safe_atou(val) {
            Ok(pcr) if !tpm2_pcr_index_valid(pcr) => {
                log_warning!(
                    "Selected TPM index for measurement {pcr} outside of allowed range 0\u{2026}{}, ignoring.",
                    TPM2_PCRS_MAX - 1
                );
            }
            Ok(pcr) => args.tpm2_measure_pcr = Some(pcr),
            Err(_) => {
                if let Some(b) = or_ignore(option, parse_boolean(val)) {
                    args.tpm2_measure_pcr = b.then_some(TPM2_PCR_SYSTEM_IDENTITY);
                }
            }
        },
        // systemd-pcrextend extends all banks that are suitable.
        "tpm2-measure-bank" => {
            log_warning!("The tpm2-measure-bank= option is deprecated and has no effect, ignoring.")
        }
        "tpm2-measure-keyslot-nvpcr" => match parse_boolean(val) {
            _ if val.is_empty() => args.tpm2_measure_keyslot_nvpcr = None,
            Ok(false) => args.tpm2_measure_keyslot_nvpcr = None,
            Ok(true) => args.tpm2_measure_keyslot_nvpcr = Some("cryptsetup".to_owned()),
            Err(_) if !tpm2_nvpcr_name_is_valid(val) => {
                log_warning!("Invalid NvPCR name, ignoring: {option}");
            }
            Err(_) => args.tpm2_measure_keyslot_nvpcr = Some(val.to_owned()),
        },
        "try-empty-password" => set(&mut args.try_empty_password, option, parse_boolean(val)),
        "headless" => {
            if let Some(b) = or_ignore(option, parse_boolean(val)) {
                args.ask_password_flags.set(A::HEADLESS, b);
            }
        }
        "token-timeout" => set(&mut args.token_timeout_usec, option, parse_sec_fix_0(val)),
        "link-volume-key" => parse_link_volume_key(args, val)?,
        "fixate-volume-key" => args.fixate_volume_key = Some(val.to_owned()),
        _ => log_warning!("Encountered unknown /etc/crypttab option '{option}', ignoring."),
    }
    Ok(())
}

pub fn parse_crypt_config(args: &mut Args, options: &str) -> Result {
    let mut rest = Some(options);
    let flags = ExtractFlags::DONT_COALESCE_SEPARATORS | ExtractFlags::UNESCAPE_SEPARATORS;
    while let Some(word) = extract_first_word(&mut rest, Some(","), flags)
        .map_err(|e| log_error_errno!(e, "Failed to parse options"))?
    {
        parse_one_option(args, &word)?;
    }

    if let Some(t) = args.volume_type.filter(|t| *t != VolumeType::Plain) {
        let t = t.as_str();
        if args.offset != 0 {
            log_warning!("offset= ignored with type {t}");
        }
        if args.skip != 0 {
            log_warning!("skip= ignored with type {t}");
        }
    }
    if args.pkcs11_uri.is_some() {
        // There may be a cache for these PINs one day, so nobody shall rely on the option being ignored.
        if !args.password_cache_set {
            args.ask_password_flags -=
                AskPasswordFlags::ACCEPT_CACHED | AskPasswordFlags::PUSH_CACHE;
        }
        if args
            .ask_password_flags
            .contains(AskPasswordFlags::ACCEPT_CACHED)
        {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Password cache is not supported for PKCS#11 security tokens."
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/options.rs"]
mod tests;
