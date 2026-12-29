//! systemd-cryptsetup: `src/cryptsetup/cryptsetup.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcryptsetup.so.12";
    recommended: "libcrypto.so.4";
    suggested: "libfido2.so.1", "libp11-kit.so.0";
}

mod cryptsetup_keyfile;
mod cryptsetup_pkcs11;
mod device_monitor;
mod options;

use std::ffi::{CStr, CString, OsString, c_void};
use std::process::ExitCode;
use std::ptr::null_mut;

use nix::fcntl::AT_FDCWD;
use nix::sys::stat::{Mode, stat, umask};
use sd_basic::ask_password_api::{
    AskPasswordFlags, AskPasswordRequest, Passwords, ask_password_auto,
};
use sd_basic::efi_api::efi_has_tpm2;
use sd_basic::efi_loader::efi_measured_os;
use sd_basic::efivars::is_efi_boot;
use sd_basic::env_util::{getenv_bool, getenv_steal_erase};
use sd_basic::errno::errno_is_not_supported;
use sd_basic::escape::{UnescapeFlags, cescape, cunescape, xescape};
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full, read_one_line_file};
use sd_basic::fs_util::{UnlinkDeallocateFlags, unlinkat_deallocate};
use sd_basic::hexdecoct::base64mem;
use sd_basic::libmount_util::libmount_parse_fstab;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_NOTICE, LOG_WARNING};
use sd_basic::memory_util::Erased;
use sd_basic::parse_util::safe_atou;
use sd_basic::path_util::{filename_is_valid, path_equal, path_is_absolute};
use sd_basic::process_util::safe_mlockall;
use sd_basic::random_util::random_u64;
use sd_basic::string_util::string_has_cc;
use sd_basic::time::{USEC_INFINITY, Usec, now, usec_add};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field,
    log_full_errno_field, log_info, log_notice, log_notice_errno, log_warning, log_warning_errno,
    log_warning_errno_field,
};
use sd_cryptsetup::cryptsetup_fido2::{Fido2Salt, acquire_fido2_key, acquire_fido2_key_auto};
use sd_cryptsetup::cryptsetup_util::*;
use sd_cryptsetup::pkcs11_util::{
    Pkcs11CryptDevice, Pkcs11RsaPadding, systemd_pkcs11_plugin_params,
};
use sd_device::Device;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_shared::{log_error_synthetic, log_full_synthetic};
use sd_tpm2::cryptsetup_tpm2::{
    AcquireTpm2Key, AskPin, KeyFile as Tpm2KeyFile, acquire_tpm2_key, find_tpm2_auto_data,
};
use sd_tpm2::pcrextend_util::{pcrextend_nvpcr_now, pcrextend_pcr_now};
use sd_tpm2::tpm2_util::{
    TPM2_PCR_MASK_DEFAULT_LEGACY, TPM2Flags, Tpm2Luks2, errno_is_tpm2_token_mismatch,
};
use sd_varlink::json::{FormatFlags, Value};

use crate::cryptsetup_keyfile::find_key_file;
use crate::cryptsetup_pkcs11::{decrypt_pkcs11_key, find_pkcs11_auto_data};
use crate::device_monitor::{
    TokenDeviceMonitor, make_security_device_monitor, make_tpm2_device_monitor,
};
use crate::options::{Args, TokenChoice, VolumeType, parse_crypt_config};

bitflags::bitflags! {
    /// What a user can type in to unlock the volume.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct PassphraseType: u32 {
        const REGULAR = 1 << 0;
        const RECOVERY_KEY = 1 << 1;
    }
}

impl PassphraseType {
    fn as_str(self) -> &'static str {
        if self == Self::REGULAR {
            "passphrase"
        } else if self == Self::RECOVERY_KEY {
            "recovery key"
        } else {
            "passphrase or recovery key"
        }
    }
}

sd_basic::string_table! {
    enum TokenType {
        Tpm2 = "tpm2",
        Fido2 = "fido2",
        Pkcs11 = "pkcs11",
    }
}

macro_rules! log_debug_synthetic {
    ($errno:expr, $($arg:tt)+) => { log_full_synthetic!(LOG_DEBUG, $errno, $($arg)+) };
}

/// A key file and which part of it is the key. 0 is no offset and no limit.
pub struct KeyFile<'a> {
    pub path: &'a str,
    pub offset: u64,
    pub size: usize,
}

/// The volume to set up, and what is passed along to every way to do that.
struct Volume<'a> {
    cd: &'a CryptDevice,
    name: &'a str,
    /// `CRYPT_ACTIVATE_*`
    flags: u32,
    /// In `CLOCK_MONOTONIC`, 0 for no limit
    until: Usec,
}

impl Volume<'_> {
    fn device_name(&self) -> String {
        self.cd.device_name().unwrap_or_else(|| "(null)".to_owned())
    }
}

/// The key is what the volume is encrypted with, and no passphrase for a key slot.
type PassVolumeKey = bool;

fn disk_description(path: &str) -> Option<String> {
    let st = stat(path).ok()?;
    if st.st_mode & libc::S_IFMT != libc::S_IFBLK {
        return None;
    }
    let device = Device::new_from_stat_rdev(&st).ok()?;
    if let Ok(name) = device.property_value("ID_PART_ENTRY_NAME") {
        // libblkid escapes this one.
        let unescaped = cunescape(&name, UnescapeFlags::RELAX)
            .map_err(|e| {
                log_debug_errno!(e, "Failed to unescape ID_PART_ENTRY_NAME, skipping device")
            })
            .ok()?;
        if !unescaped.is_empty() && !string_has_cc(&unescaped, "") {
            return Some(unescaped);
        }
    }
    ["DM_NAME", "ID_MODEL_FROM_DATABASE", "ID_MODEL"]
        .iter()
        .filter_map(|field| device.property_value(field).ok())
        .find(|name| !name.is_empty())
}

/// Only /etc/fstab is looked at, native units are not.
fn disk_mount_point(label: &str) -> Option<String> {
    let device = format!("/dev/mapper/{label}");
    libmount_parse_fstab()
        .ok()?
        .into_iter()
        .find(|fs| path_equal(&fs.source, &device))
        .map(|fs| fs.target)
}

fn friendly_disk_name(src: &str, vol: &str) -> String {
    let description = disk_description(src).filter(|d| d != vol);
    match (disk_mount_point(vol), description) {
        (Some(mount_point), Some(description)) => {
            format!("{description} ({vol}) on {mount_point}")
        }
        (Some(mount_point), None) => format!("{vol} on {mount_point}"),
        (None, Some(description)) => format!("{description} ({vol})"),
        (None, None) => vol.to_owned(),
    }
}

/// Which kinds of passphrases there are, going by the slots that no token of ours is for. Empty if there is none.
fn check_registered_passwords(cd: &CryptDevice) -> PassphraseType {
    if cd.header_type() != Some(CRYPT_LUKS2) {
        log_debug!(
            "{}: not a LUKS2 device, only passphrases are supported",
            cd.device_name().as_deref().unwrap_or("(null)")
        );
        return PassphraseType::REGULAR;
    }
    let slot_max = cd.keyslot_max(CRYPT_LUKS2);
    assert!(slot_max > 0, "the library knows how many slots LUKS2 has");
    let mut slots: Vec<bool> = (0..slot_max).map(|s| cd.keyslot_is_active(s)).collect();
    let mut passphrase_type = PassphraseType::empty();

    for token in 0..cd.token_max(CRYPT_LUKS2) {
        let v = match cryptsetup_get_token_as_json(cd, token, None) {
            Ok(v) => v,
            Err(Errno::ENOENT | Errno::EINVAL) => continue,
            Err(e) => {
                log_warning_errno!(e, "Failed to read JSON token data, ignoring");
                continue;
            }
        };
        let Some(token_type) = v.get("type").and_then(Value::as_str) else {
            log_warning!("Token JSON data lacks type field, ignoring.");
            continue;
        };
        if !matches!(
            token_type,
            "systemd-recovery" | "systemd-pkcs11" | "systemd-fido2" | "systemd-tpm2"
        ) {
            continue;
        }
        if token_type == "systemd-recovery" {
            passphrase_type |= PassphraseType::RECOVERY_KEY;
        }
        let Some(keyslots) = v.get("keyslots").and_then(Value::as_array) else {
            log_warning!("Token JSON data lacks keyslots field, ignoring.");
            continue;
        };
        for z in keyslots {
            let Some(s) = z.as_str() else {
                log_warning!(
                    "Token JSON data's keyslot field is not an array of strings, ignoring."
                );
                continue;
            };
            let u = match safe_atou(s) {
                Ok(v) => v,
                Err(e) => {
                    log_warning_errno_field!(
                        e,
                        "Token JSON data's keyslot field is not an integer formatted as string, ignoring."
                    );
                    continue;
                }
            };
            match slots.get_mut(u as usize) {
                Some(slot) => *slot = false,
                None => log_warning!(
                    "Token JSON data's keyslot field exceeds the maximum value allowed, ignoring."
                ),
            }
        }
    }
    if slots.contains(&true) {
        passphrase_type |= PassphraseType::REGULAR;
    }
    passphrase_type
}

/// `EAGAIN` if the two that have to be entered with `verify` are not the same.
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions that upstream has too"
)]
fn get_password(
    args: &Args,
    vol: &str,
    src: &str,
    until: Usec,
    ignore_cached: bool,
    passphrase_type: PassphraseType,
) -> Result<Passwords> {
    let mut flags = args.ask_password_flags;
    if flags.contains(AskPasswordFlags::HEADLESS) {
        return Err(log_error_synthetic!(
            Errno::ENOPKG,
            "Password querying disabled via 'headless' option."
        ));
    }
    let friendly = friendly_disk_name(src, vol);
    let what = passphrase_type.as_str();
    let disk_path = cescape(src);
    let text = format!("Please enter {what} for disk {friendly}:");
    let id = format!("cryptsetup:{disk_path}");
    let request = AskPasswordRequest {
        message: Some(&text),
        icon: Some("drive-harddisk"),
        id: Some(&id),
        keyring: Some("cryptsetup"),
        credential: Some("cryptsetup.passphrase"),
        until,
        ..Default::default()
    };
    if ignore_cached {
        flags -= AskPasswordFlags::ACCEPT_CACHED;
    }
    let passwords = ask_password_auto(&request, flags)
        .map_err(|e| log_error_errno!(e, "Failed to query password"))?;

    if args.verify {
        assert_eq!(
            passwords.len(),
            1,
            "none were cached, so there is the one that was entered"
        );
        let text = format!("Please enter {what} for disk {friendly} (verification):");
        let id = format!("cryptsetup-verification:{disk_path}");
        let request = AskPasswordRequest {
            message: Some(&text),
            id: Some(&id),
            ..request
        };
        let passwords2 = ask_password_auto(&request, flags)
            .map_err(|e| log_error_errno!(e, "Failed to query verification password"))?;
        assert_eq!(passwords2.len(), 1, "none were cached here either");
        if passwords[0] != passwords2[0] {
            log_warning!("Passwords did not match, retrying.");
            return Err(Errno::EAGAIN);
        }
    }
    Ok(passwords)
}

fn measure_volume_key(args: &Args, v: &Volume<'_>, volume_key: &[u8]) -> Result {
    let Some(pcr) = args.tpm2_measure_pcr else {
        log_debug!("Not measuring volume key, deactivated.");
        return Ok(());
    };
    if !efi_measured_os(LOG_WARNING)? {
        log_debug!(
            "OS measurements not explicitly requested and kernel stub did not measure kernel image into the expected PCR, skipping userspace volume key measurement, too."
        );
        return Ok(());
    }
    // What this makes of the SHA256 bank is what cryptsetup_get_volume_key_id() calculates for fixate-volume-key=.
    let prefix = cryptsetup_get_volume_key_prefix(v.cd, Some(v.name))
        .map_err(|e| log_error_errno!(e, "Failed to get volume key prefix"))?;
    pcrextend_pcr_now(pcr, &prefix, volume_key, "volume_key")
        .map_err(|e| log_error_errno!(e, "Could not extend PCR"))
}

fn measure_keyslot(
    args: &Args,
    v: &Volume<'_>,
    mechanism: Option<TokenType>,
    keyslot: Option<i32>,
) -> Result {
    let Some(nvpcr) = &args.tpm2_measure_keyslot_nvpcr else {
        log_debug!("Not measuring unlock keyslot, deactivated.");
        return Ok(());
    };
    if !efi_measured_os(LOG_WARNING)? {
        log_debug!(
            "OS measurements not explicitly requested and kernel stub did not measure kernel image into the expected PCR, skipping userspace key slot measurement, too."
        );
        return Ok(());
    }
    // The colon separates the parts.
    let s = format!(
        "cryptsetup-keyslot:{}:{}:{}:{}",
        xescape(v.name, ":"),
        v.cd.uuid().unwrap_or_default(),
        mechanism.map_or("", TokenType::as_str),
        keyslot.map_or(String::new(), |k| k.to_string()),
    );
    pcrextend_nvpcr_now(nvpcr, &s, "keyslot")
        .map_err(|e| log_error_errno!(e, "Could not extend NvPCR"))
}

fn log_external_activation(e: Errno, volume: &str) {
    log_full_errno_field!(
        LOG_NOTICE,
        e,
        "Volume '{volume}' has been activated externally while we have been trying to activate it."
    );
}

fn measured_crypt_activate_by_volume_key(
    args: &Args,
    v: &Volume<'_>,
    mechanism: Option<TokenType>,
    keyslot: Option<i32>,
    volume_key: &[u8],
) -> Result {
    if let Some(expected) = &args.fixate_volume_key {
        let key_id =
            cryptsetup_get_volume_key_id(v.cd, Some(v.name), volume_key).inspect_err(|e| {
                log_error_errno_field!(e, "Failed to get volume key id.");
            })?;
        if *expected != key_id {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Volume key id: '{key_id}' does not match the expectation: '{expected}'."
            ));
        }
    }
    match v
        .cd
        .activate_by_volume_key(Some(v.name), volume_key, v.flags)
    {
        Err(e @ Errno::EEXIST) => {
            log_external_activation(e, v.name);
            return Ok(());
        }
        r => r?,
    }
    if args.tpm2_measure_pcr.is_none() {
        log_debug!("Not measuring volume key, deactivated.");
        return Ok(());
    }
    // The volume is there, so nothing fails from here on.
    if volume_key.is_empty() {
        log_debug!("Not measuring volume key, none specified.");
    } else {
        let _ = measure_volume_key(args, v, volume_key);
    }
    let _ = measure_keyslot(args, v, mechanism, keyslot);
    Ok(())
}

/// The library activates by passphrase without telling the volume key. So if that is needed, it is retrieved first.
fn measured_crypt_activate_by_passphrase(
    args: &Args,
    v: &Volume<'_>,
    mechanism: Option<TokenType>,
    keyslot: i32,
    passphrase: &[u8],
) -> Result {
    if args.tpm2_measure_pcr.is_some() || args.fixate_volume_key.is_some() {
        if v.cd.volume_key_size().is_ok() {
            let (keyslot, key) = v.cd.volume_key_get(keyslot, passphrase)?;
            return measured_crypt_activate_by_volume_key(args, v, mechanism, Some(keyslot), &key);
        }
        log_debug!("Not measuring volume key, none defined.");
    }
    match v
        .cd
        .activate_by_passphrase(Some(v.name), keyslot, passphrase, v.flags)
    {
        Err(e @ Errno::EEXIST) => log_external_activation(e, v.name),
        keyslot => {
            let _ = measure_keyslot(args, v, mechanism, Some(keyslot?));
        }
    }
    Ok(())
}

fn attach_tcrypt(
    args: &Args,
    v: &Volume<'_>,
    token_type: Option<TokenType>,
    key_file: Option<&str>,
    key_data: Option<&[u8]>,
    passwords: &Passwords,
) -> Result {
    if token_type.is_some() {
        // So that the user is asked for a password.
        return Err(log_error_synthetic!(
            Errno::EAGAIN,
            "Sorry, but tcrypt devices are currently not supported in conjunction with pkcs11/fido2/tpm2 support."
        ));
    }
    let mut flags = CRYPT_TCRYPT_LEGACY_MODES;
    for (set, flag) in [
        (args.tcrypt_hidden, CRYPT_TCRYPT_HIDDEN_HEADER),
        (args.tcrypt_system, CRYPT_TCRYPT_SYSTEM_HEADER),
        (args.tcrypt_veracrypt, CRYPT_TCRYPT_VERA_MODES),
    ] {
        if set {
            flags |= flag;
        }
    }
    let load = |passphrase: &[u8]| {
        v.cd.load_tcrypt(&TcryptParams {
            passphrase,
            keyfiles: &args.tcrypt_keyfiles,
            flags,
            veracrypt_pim: if args.tcrypt_veracrypt {
                args.tcrypt_veracrypt_pim
            } else {
                0
            },
        })
    };
    let r = if let Some(data) = key_data {
        load(data)
    } else if let Some(file) = key_file {
        let passphrase = read_one_line_file(file).map_err(|e| {
            log_error_errno!(e, "Failed to read password file '{file}'");
            Errno::EAGAIN
        })?;
        load(&Erased::from(passphrase.into_bytes()))
    } else {
        let mut r = Err(Errno::EINVAL);
        for p in passwords.iter() {
            r = load(p.as_bytes());
            if r.is_ok() {
                break;
            }
        }
        r
    };
    r.map_err(|e| {
        if e != Errno::EPERM {
            return log_error_errno!(
                e,
                "Failed to load tcrypt superblock on device {}",
                v.device_name()
            );
        }
        match (key_data, key_file) {
            (Some(_), _) => log_error_errno_field!(
                e,
                "Failed to activate using discovered key. (Key not correct?)"
            ),
            (None, Some(file)) => log_error_errno_field!(
                e,
                "Failed to activate using password file '{file}'. (Key data not correct?)"
            ),
            (None, None) => {
                log_error_errno_field!(e, "Failed to activate using supplied passwords.")
            }
        }
    })?;
    measured_crypt_activate_by_volume_key(args, v, None, None, &[])
        .map_err(|e| log_error_errno!(e, "Failed to activate tcrypt device {}", v.device_name()))
}

/// If a key file is a socket, this address tells the service there which volume the key is for.
fn make_bindname(volume: &str, token_type: Option<TokenType>) -> String {
    let token = match token_type {
        Some(TokenType::Fido2) => "-fido2-salt".to_owned(),
        Some(t) => format!("-{t}"),
        None => String::new(),
    };
    format!("@{:x}/cryptsetup{token}/{volume}", random_u64())
}

/// The plugins neither tell us the volume key, nor do they know what is configured by hand.
fn use_token_plugins(args: &Args) -> bool {
    if args.tpm2_measure_pcr.is_some()
        || args.tpm2_measure_keyslot_nvpcr.is_some()
        || args.fixate_volume_key.is_some()
        || args.fido2_cid.is_some()
    {
        return false;
    }
    match getenv_bool("SYSTEMD_CRYPTSETUP_USE_TOKEN_MODULE") {
        Ok(false) => return false,
        Ok(true) | Err(Errno::ENXIO) => {}
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to parse $SYSTEMD_CRYPTSETUP_USE_TOKEN_MODULE env var"
            );
        }
    }
    crypt_token_has_external_path()
}

/// What the user is asked if a plugin wants a PIN.
struct PluginPin {
    message: &'static str,
    keyring: &'static str,
    credential: &'static str,
}

/// # Safety
/// `userdata` is what the plugin for `token_type` expects, or NULL.
unsafe fn crypt_activate_by_token_pin_ask_password(
    args: &Args,
    v: &Volume<'_>,
    token_type: Option<&CStr>,
    userdata: *mut c_void,
    ask: &PluginPin,
) -> Result {
    // `None` if it wants a PIN, or another one
    let activate = |pin: Option<&str>| {
        let pin = pin.map(str::as_bytes);
        // SAFETY: as the caller says.
        match unsafe {
            v.cd.activate_by_token_pin(v.name, token_type, pin, userdata, v.flags)
        } {
            Ok(_) => Some(Ok(())),
            Err(e @ Errno::EEXIST) => {
                log_external_activation(e, v.name);
                Some(Ok(()))
            }
            Err(Errno::ENOANO) => None,
            Err(e) => Some(Err(e)),
        }
    };
    if let Some(r) = activate(None) {
        return r;
    }
    let pin = getenv_steal_erase("PIN")
        .map_err(|e| log_error_errno!(e, "Failed to acquire PIN from environment"))?
        .map(|pin| Passwords::from(vec![pin]));
    if let Some(r) = pin.and_then(|pin| activate(Some(&pin[0]))) {
        return r;
    }
    let mut flags = args.ask_password_flags;
    if flags.contains(AskPasswordFlags::HEADLESS) {
        return Err(log_error_synthetic!(
            Errno::ENOPKG,
            "PIN querying disabled via 'headless' option. Use the '$PIN' environment variable."
        ));
    }
    loop {
        let request = AskPasswordRequest {
            message: Some(ask.message),
            icon: Some("drive-harddisk"),
            keyring: Some(ask.keyring),
            credential: Some(ask.credential),
            until: v.until,
            ..Default::default()
        };
        let pins = ask_password_auto(&request, flags)?;
        if let Some(r) = pins.iter().find_map(|p| activate(Some(p))) {
            return r;
        }
        flags -= AskPasswordFlags::ACCEPT_CACHED;
    }
}

fn attach_luks2_by_fido2_via_plugin(args: &Args, v: &Volume<'_>) -> Result {
    let device = args
        .fido2_device
        .as_deref()
        .map(CString::new)
        .transpose()
        .map_err(|_has_nul| Errno::EINVAL)?;
    let userdata = device
        .as_ref()
        .map_or(null_mut(), |d| d.as_ptr().cast_mut().cast());
    let ask = PluginPin {
        message: "Please enter security token PIN:",
        keyring: "fido2-pin",
        credential: "cryptsetup.fido2-pin",
    };
    // SAFETY: this plugin expects the path of a device, or NULL.
    unsafe {
        crypt_activate_by_token_pin_ask_password(args, v, Some(c"systemd-fido2"), userdata, &ask)
    }
}

/// What a token gave us opens the volume. As a passphrase it is in Base64, because homed needs one that is text.
fn activate_by_token_key(
    args: &Args,
    v: &Volume<'_>,
    mechanism: TokenType,
    name: &str,
    keyslot: i32,
    decrypted_key: &[u8],
    pass_volume_key: PassVolumeKey,
) -> Result {
    let r = if pass_volume_key {
        measured_crypt_activate_by_volume_key(args, v, Some(mechanism), None, decrypted_key)
    } else {
        let passphrase = Erased::from(base64mem(decrypted_key).into_bytes());
        measured_crypt_activate_by_passphrase(args, v, Some(mechanism), keyslot, &passphrase)
    };
    r.map_err(|e| match e {
        Errno::EPERM => {
            log_error_synthetic!(
                e,
                "Failed to activate with {name} decrypted key. (Key incorrect?)"
            );
            Errno::EAGAIN
        }
        e => log_error_errno!(e, "Failed to activate with {name} acquired key"),
    })
}

/// A function that returned `EAGAIN` has not found its device. Waits until something happens that may be about it, the first
/// time only for as long as it takes to say so: it could have appeared since.
fn wait_for_device(
    monitor: &mut Option<TokenDeviceMonitor>,
    make: impl FnOnce() -> Result<TokenDeviceMonitor>,
    announce: impl FnOnce(),
    what: &str,
) -> Result {
    match monitor {
        None => {
            *monitor = Some(make()?);
            announce();
        }
        Some(m) => {
            m.run()?;
            log_debug!("Got one or more potentially relevant udev events, rescanning {what}...");
        }
    }
    Ok(())
}

fn attach_luks_or_plain_or_bitlk_by_fido2(
    args: &Args,
    v: &Volume<'_>,
    key_file: Option<&KeyFile<'_>>,
    key_data: Option<&[u8]>,
    pass_volume_key: PassVolumeKey,
) -> Result {
    let salt = key_data
        .filter(|d| !d.is_empty())
        .map(Fido2Salt::Data)
        .or(key_file.map(|f| Fido2Salt::File {
            path: f.path,
            size: f.size,
            offset: f.offset,
        }));
    if args.fido2_cid.is_some() && salt.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "FIDO2 mode with manual parameters selected, but no keyfile specified, refusing."
        ));
    }
    let friendly = friendly_disk_name(&v.device_name(), v.name);
    let use_plugin = use_token_plugins(args);
    let device = args.fido2_device.as_deref();
    let mut monitor = None;
    let decrypted_key = loop {
        let r = match (&args.fido2_cid, salt) {
            (Some(cid), Some(salt)) => acquire_fido2_key(
                v.name,
                device,
                args.fido2_rp_id.as_deref(),
                cid,
                salt,
                v.until,
                args.fido2_manual_flags,
                args.ask_password_flags,
            ),
            _ if use_plugin => match attach_luks2_by_fido2_via_plugin(args, v) {
                Ok(()) => return Ok(()),
                Err(Errno::ENOTUNIQ | Errno::ENXIO | Errno::ENOENT) => {
                    return Err(log_debug_synthetic!(
                        Errno::EAGAIN,
                        "Automatic FIDO2 metadata discovery was not possible because missing or not unique, falling back to traditional unlocking."
                    ));
                }
                Err(e) => Err(e),
            },
            _ => acquire_fido2_key_auto(v.cd, v.name, device, v.until, args.ask_password_flags),
        };
        match r {
            Ok(key) => break key,
            Err(Errno::EAGAIN) => {}
            Err(e) => return Err(e),
        }
        wait_for_device(
            &mut monitor,
            || make_security_device_monitor(args.token_timeout_usec),
            || {
                log_notice!(
                    "Security token not present for unlocking volume {friendly}, please plug it in."
                );
            },
            "FIDO2",
        )?;
    };
    activate_by_token_key(
        args,
        v,
        TokenType::Fido2,
        "FIDO2",
        args.key_slot,
        &decrypted_key,
        pass_volume_key,
    )
}

fn attach_luks2_by_pkcs11_via_plugin(args: &Args, v: &Volume<'_>, friendly_name: &str) -> Result {
    if v.cd.header_type() != Some(CRYPT_LUKS2) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Automatic PKCS#11 metadata requires LUKS2 device."
        ));
    }
    let friendly_name = CString::new(friendly_name).map_err(|_has_nul| Errno::EINVAL)?;
    let mut params = systemd_pkcs11_plugin_params {
        friendly_name: friendly_name.as_ptr(),
        until: v.until,
        askpw_credential: c"cryptsetup.pkcs11-pin".as_ptr(),
        askpw_flags: args.ask_password_flags.bits() as i32,
    };
    let params = (&raw mut params).cast();
    // SAFETY: this is what the plugin expects. It asks for the PIN itself.
    match unsafe {
        v.cd.activate_by_token_pin(v.name, Some(c"systemd-pkcs11"), None, params, v.flags)
    } {
        Err(e @ Errno::EEXIST) => {
            log_external_activation(e, v.name);
            Ok(())
        }
        r => r.map(drop),
    }
}

fn attach_luks_or_plain_or_bitlk_by_pkcs11(
    args: &Args,
    v: &Volume<'_>,
    key_file: Option<&KeyFile<'_>>,
    key_data: Option<&[u8]>,
    pass_volume_key: PassVolumeKey,
) -> Result {
    let use_plugin = use_token_plugins(args) && args.pkcs11_uri == TokenChoice::Auto;
    let mut keyslot = args.key_slot;
    let mut rsa_padding = Pkcs11RsaPadding::Pkcs1V15;
    let mut encrypted_key = key_data.unwrap_or_default().to_vec();
    let mut uri = args.pkcs11_uri.as_deref().map(str::to_owned);
    if uri.is_some() {
        if key_file.is_none() && encrypted_key.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "PKCS#11 mode selected but no key file specified, refusing."
            ));
        }
    } else if !use_plugin {
        let found = find_pkcs11_auto_data(v.cd).map_err(|e| match e {
            Errno::ENOTUNIQ | Errno::ENXIO => log_debug_synthetic!(
                Errno::EAGAIN,
                "Automatic PKCS#11 metadata discovery was not possible because missing or not unique, falling back to traditional unlocking."
            ),
            e => e,
        })?;
        uri = Some(found.uri);
        encrypted_key = found.encrypted_key;
        rsa_padding = found.rsa_padding;
        keyslot = found.keyslot;
    }

    let friendly = friendly_disk_name(&v.device_name(), v.name);
    let mut monitor = None;
    let decrypted_key = loop {
        let r = match &uri {
            Some(uri) => decrypt_pkcs11_key(
                v.name,
                uri,
                key_file,
                Pkcs11CryptDevice {
                    friendly_name: &friendly,
                    until: v.until,
                    encrypted_key: &encrypted_key,
                    askpw_credential: None,
                    askpw_flags: args.ask_password_flags,
                    rsa_padding,
                },
            ),
            None => match attach_luks2_by_pkcs11_via_plugin(args, v, &friendly) {
                Ok(()) => return Ok(()),
                Err(e) => Err(e),
            },
        };
        match r {
            Ok(key) => break key,
            Err(Errno::EAGAIN) => {}
            Err(e) => return Err(e),
        }
        wait_for_device(
            &mut monitor,
            || make_security_device_monitor(args.token_timeout_usec),
            || {
                let uri = uri.as_ref().map_or(String::new(), |u| format!(" {u}"));
                log_notice!(
                    "Security token{uri} not present for unlocking volume {friendly}, please plug it in."
                );
            },
            "PKCS#11",
        )?;
    };
    activate_by_token_key(
        args,
        v,
        TokenType::Pkcs11,
        "PKCS#11",
        keyslot,
        &decrypted_key,
        pass_volume_key,
    )
}

/// What systemd-cryptsetup passes to the token plugin through libcryptsetup: `systemd_tpm2_plugin_params` of
/// `src/shared/tpm2-util.h`.
#[repr(C)]
struct Tpm2PluginParams {
    search_pcr_mask: u32,
    device: *const std::ffi::c_char,
    signature_path: *const std::ffi::c_char,
    pcrlock_path: *const std::ffi::c_char,
}

fn attach_luks2_by_tpm2_via_plugin(args: &Args, v: &Volume<'_>) -> Result {
    if !use_token_plugins(args) {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "libcryptsetup has external plugins support disabled."
        ));
    }
    let strings = [
        args.tpm2_device.as_deref(),
        args.tpm2_signature.as_deref(),
        args.tpm2_pcrlock.as_deref(),
    ]
    .map(|s| s.map(|s| CString::new(s).unwrap_or_default()));
    let [device, signature_path, pcrlock_path] = strings
        .each_ref()
        .map(|s| s.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()));
    let mut params = Tpm2PluginParams {
        search_pcr_mask: args.tpm2_pcr_mask.unwrap_or(u32::MAX),
        device,
        signature_path,
        pcrlock_path,
    };
    let params = (&raw mut params).cast();
    let ask = PluginPin {
        message: "Please enter TPM2 PIN:",
        keyring: "tpm2-pin",
        credential: "cryptsetup.tpm2-pin",
    };
    // SAFETY: this is what the plugin expects.
    unsafe {
        crypt_activate_by_token_pin_ask_password(args, v, Some(c"systemd-tpm2"), params, &ask)
    }
}

/// Without a plugin the tokens of the header are tried here, since after an upgrade there may be one for the software before
/// and one for that of now. Returns the key and its slot.
fn acquire_tpm2_key_from_header(
    args: &Args,
    v: &Volume<'_>,
    ask_pin: AskPin<'_>,
) -> Result<(Erased, i32)> {
    const FALLBACK: &str = "falling back to traditional unlocking.";
    let mut found_some = false;
    let mut token = 0;
    loop {
        let (index, data) =
            find_tpm2_auto_data(v.cd, args.tpm2_pcr_mask, token).map_err(|e| match e {
                Errno::ENXIO if found_some => {
                    log_notice!(
                        "No TPM2 metadata matching the current system state found in LUKS2 header, {FALLBACK}"
                    );
                    Errno::EAGAIN
                }
                Errno::ENXIO => log_debug_synthetic!(
                    Errno::EAGAIN,
                    "No TPM2 metadata enrolled in LUKS2 header, {FALLBACK}"
                ),
                e if errno_is_not_supported(e) => log_debug_synthetic!(
                    Errno::EAGAIN,
                    "TPM2 support not available, {FALLBACK}"
                ),
                e => e,
            })?;
        found_some = true;
        let r = acquire_tpm2_key(&AcquireTpm2Key {
            volume_name: v.name,
            device: args.tpm2_device.as_deref(),
            token: &data,
            signature_path: args.tpm2_signature.as_deref(),
            pcrlock_path: args.tpm2_pcrlock.as_deref(),
            key_file: None,
            ask_pin,
        });
        match r {
            Err(Errno::EACCES | Errno::ENOLCK) => {
                log_notice!("TPM2 PIN unlock failed, {FALLBACK}");
                return Err(Errno::EAGAIN);
            }
            // The next one may be for the state that the system is in.
            Err(e) if errno_is_tpm2_token_mismatch(e) => token = index + 1,
            Err(Errno::EAGAIN) => return Err(Errno::ENODEV),
            Err(e) => {
                log_notice_errno!(
                    e,
                    "TPM2 operation failed, falling back to traditional unlocking"
                );
                return Err(Errno::EAGAIN);
            }
            Ok(key) => return Ok((key, data.keyslot)),
        }
    }
}

/// One attempt, `Ok(None)` if a plugin has activated the volume. `ENODEV` if there is no TPM2 yet, and `EAGAIN` for whatever
/// else goes wrong with it: then something else is tried.
fn try_tpm2(
    args: &Args,
    v: &Volume<'_>,
    key_file: Option<&KeyFile<'_>>,
    key_data: Option<&[u8]>,
) -> Result<Option<(Erased, i32)>> {
    let ask_pin = AskPin {
        until: v.until,
        credential: Some("cryptsetup.tpm2-pin"),
        flags: args.ask_password_flags,
    };
    let key_data = key_data.filter(|d| !d.is_empty());
    let failed = |e| {
        log_notice_errno!(
            e,
            "TPM2 operation failed, falling back to traditional unlocking"
        );
        Errno::EAGAIN
    };
    if key_file.is_some() || key_data.is_some() {
        let token = Tpm2Luks2 {
            hash_pcr_mask: args.tpm2_pcr_mask.unwrap_or(TPM2_PCR_MASK_DEFAULT_LEGACY),
            pcr_bank: u16::MAX,
            blobs: key_data.map(<[u8]>::to_vec).into_iter().collect(),
            flags: if args.tpm2_pin {
                TPM2Flags::USE_PIN
            } else {
                TPM2Flags::empty()
            },
            ..Default::default()
        };
        return acquire_tpm2_key(&AcquireTpm2Key {
            volume_name: v.name,
            device: args.tpm2_device.as_deref(),
            token: &token,
            signature_path: None,
            pcrlock_path: None,
            key_file: key_file.map(|f| Tpm2KeyFile {
                path: f.path,
                offset: f.offset,
                size: f.size,
            }),
            ask_pin,
        })
        .map(|key| Some((key, args.key_slot)))
        .map_err(|e| match e {
            Errno::EACCES | Errno::ENOLCK => log_error_synthetic!(
                Errno::EAGAIN,
                "TPM2 PIN unlock failed, falling back to traditional unlocking."
            ),
            e if errno_is_not_supported(e) => log_debug_synthetic!(
                Errno::EAGAIN,
                "TPM2 support not available, falling back to traditional unlocking."
            ),
            Errno::EAGAIN => Errno::ENODEV,
            e => failed(e),
        });
    }
    match attach_luks2_by_tpm2_via_plugin(args, v) {
        Ok(()) => Ok(None),
        Err(Errno::ENXIO) => {
            log_notice!(
                "No TPM2 metadata matching the current system state found in LUKS2 header, falling back to traditional unlocking."
            );
            Err(Errno::EAGAIN)
        }
        Err(Errno::ENOENT) => Err(log_debug_synthetic!(
            Errno::EAGAIN,
            "No TPM2 metadata enrolled in LUKS2 header or TPM2 support not available, falling back to traditional unlocking."
        )),
        Err(Errno::EAGAIN) => Err(Errno::ENODEV),
        Err(Errno::EOPNOTSUPP) => acquire_tpm2_key_from_header(args, v, ask_pin).map(Some),
        Err(e) => Err(failed(e)),
    }
}

fn attach_luks_or_plain_or_bitlk_by_tpm2(
    args: &Args,
    v: &Volume<'_>,
    key_file: Option<&KeyFile<'_>>,
    key_data: Option<&[u8]>,
    pass_volume_key: PassVolumeKey,
) -> Result {
    let friendly = friendly_disk_name(&v.device_name(), v.name);
    let mut monitor = None;
    let (decrypted_key, keyslot) = loop {
        match try_tpm2(args, v, key_file, key_data) {
            Ok(None) => return Ok(()),
            Ok(Some(key)) => break key,
            Err(Errno::ENODEV) => {}
            Err(e) => return Err(e),
        }
        if monitor.is_none() && is_efi_boot() && !efi_has_tpm2() {
            log_notice!(
                "No TPM2 hardware discovered and EFI firmware does not see it either, falling back to traditional unlocking."
            );
            return Err(Errno::EAGAIN);
        }
        wait_for_device(
            &mut monitor,
            || make_tpm2_device_monitor(args.token_timeout_usec),
            || {
                log_info!(
                    "TPM2 device not present for unlocking {friendly}, waiting for it to become available."
                );
            },
            "for TPM2",
        )?;
    };
    activate_by_token_key(
        args,
        v,
        TokenType::Tpm2,
        "TPM2",
        keyslot,
        &decrypted_key,
        pass_volume_key,
    )
}

/// With a key that is there, whatever it is.
fn activate_by_key(
    args: &Args,
    v: &Volume<'_>,
    key: &[u8],
    pass_volume_key: PassVolumeKey,
) -> Result {
    if pass_volume_key {
        measured_crypt_activate_by_volume_key(args, v, None, None, key)
    } else {
        measured_crypt_activate_by_passphrase(args, v, None, args.key_slot, key)
    }
}

fn attach_luks_or_plain_or_bitlk_by_key_data(
    args: &Args,
    v: &Volume<'_>,
    key_data: &[u8],
    pass_volume_key: PassVolumeKey,
) -> Result {
    activate_by_key(args, v, key_data, pass_volume_key).map_err(|e| match e {
        Errno::EPERM => {
            log_error_errno_field!(e, "Failed to activate. (Key incorrect?)");
            Errno::EAGAIN
        }
        e => log_error_errno!(e, "Failed to activate"),
    })
}

fn attach_luks_or_plain_or_bitlk_by_key_file(
    args: &Args,
    v: &Volume<'_>,
    key_file: &KeyFile<'_>,
    pass_volume_key: PassVolumeKey,
) -> Result {
    type F = ReadFullFileFlags;
    let path = key_file.path;
    let key = read_full_file_full(
        AT_FDCWD,
        path,
        Some(key_file.offset).filter(|o| *o != 0),
        Some(key_file.size).filter(|s| *s != 0),
        F::SECURE | F::WARN_WORLD_READABLE | F::CONNECT_SOCKET,
        Some(&make_bindname(v.name, None)),
    )
    .map(Erased::from)
    .map_err(|e| match e {
        Errno::E2BIG => {
            log_error_errno_field!(e, "Failed to activate, key file '{path}' too large.");
            Errno::EAGAIN
        }
        Errno::ENOENT => {
            log_error_errno_field!(e, "Failed to activate, key file '{path}' missing.");
            Errno::EAGAIN
        }
        e => log_error_errno!(e, "Failed to read key file '{path}'"),
    })?;
    activate_by_key(args, v, &key, pass_volume_key).map_err(|e| match e {
        Errno::EPERM => {
            log_error_errno_field!(
                e,
                "Failed to activate with key file '{path}'. (Key data incorrect?)"
            );
            Errno::EAGAIN
        }
        e => log_error_errno!(e, "Failed to activate with key file '{path}'"),
    })
}

fn attach_luks_or_plain_or_bitlk_by_passphrase(
    args: &Args,
    v: &Volume<'_>,
    passwords: &Passwords,
    pass_volume_key: PassVolumeKey,
) -> Result {
    let mut r = Err(Errno::EINVAL);
    for p in passwords.iter() {
        let mut key = Erased::from(p.as_bytes().to_vec());
        if pass_volume_key {
            // The size of a volume key is fixed.
            let mut padded = vec![0; args.key_size as usize];
            let n = key.len().min(padded.len());
            padded[..n].copy_from_slice(&key[..n]);
            key = Erased::from(padded);
        }
        r = activate_by_key(args, v, &key, pass_volume_key);
        if r.is_ok() {
            break;
        }
    }
    r.map_err(|e| match e {
        Errno::EPERM => {
            log_error_errno_field!(
                e,
                "Failed to activate with specified passphrase. (Passphrase incorrect?)"
            );
            Errno::EAGAIN
        }
        e => log_error_errno!(e, "Failed to activate with specified passphrase"),
    })
}

fn attach_luks_or_plain_or_bitlk(
    args: &mut Args,
    v: &Volume<'_>,
    token_type: Option<TokenType>,
    key_file: Option<&str>,
    key_data: Option<&[u8]>,
    passwords: &Passwords,
) -> Result {
    let mut pass_volume_key = false;
    if (args.volume_type.is_none() && v.cd.header_type().is_none())
        || args.volume_type == Some(VolumeType::Plain)
    {
        let hash = match args.hash.as_deref() {
            // This is what "no hash" is called.
            Some("plain") => None,
            Some(hash) => Some(hash),
            // As the cryptsetup package does it.
            None if key_file.is_none() => Some("ripemd160"),
            None => None,
        };
        let (cipher, cipher_mode) = match args.cipher.as_deref() {
            Some(c) => c.split_once('-').unwrap_or((c, "plain")),
            None => ("aes", "cbc-essiv:sha256"),
        };
        // No more is read from the key file than the key needs, whatever keyfile-size= says.
        args.keyfile_size = args.key_size;
        v.cd.format_plain(&PlainParams {
            cipher,
            cipher_mode,
            hash,
            volume_key_size: args.key_size as usize,
            offset: args.offset,
            skip: args.skip,
            sector_size: args.sector_size,
        })
        .map_err(|e| log_error_errno!(e, "Loading of cryptographic parameters failed"))?;
        pass_volume_key = hash.is_none();
    }

    log_info!(
        "Set cipher {}, mode {}, key size {} bits for device {}.",
        v.cd.cipher().as_deref().unwrap_or("(null)"),
        v.cd.cipher_mode().as_deref().unwrap_or("(null)"),
        v.cd.volume_key_size().unwrap_or(0) * 8,
        v.device_name()
    );

    let args = &*args;
    let file = key_file.map(|path| KeyFile {
        path,
        offset: args.keyfile_offset,
        size: args.keyfile_size as usize,
    });
    let file = file.as_ref();
    match (token_type, key_data, file) {
        (Some(TokenType::Tpm2), ..) => {
            attach_luks_or_plain_or_bitlk_by_tpm2(args, v, file, key_data, pass_volume_key)
        }
        (Some(TokenType::Fido2), ..) => {
            attach_luks_or_plain_or_bitlk_by_fido2(args, v, file, key_data, pass_volume_key)
        }
        (Some(TokenType::Pkcs11), ..) => {
            attach_luks_or_plain_or_bitlk_by_pkcs11(args, v, file, key_data, pass_volume_key)
        }
        (None, Some(data), _) => {
            attach_luks_or_plain_or_bitlk_by_key_data(args, v, data, pass_volume_key)
        }
        (None, None, Some(file)) => {
            attach_luks_or_plain_or_bitlk_by_key_file(args, v, file, pass_volume_key)
        }
        (None, None, None) => {
            attach_luks_or_plain_or_bitlk_by_passphrase(args, v, passwords, pass_volume_key)
        }
    }
}

fn determine_flags(args: &Args) -> u32 {
    // Volumes whose passphrases take a lot of memory are unlocked one after the other, against running out of it:
    // https://gitlab.com/cryptsetup/cryptsetup/issues/446/
    let mut flags = CRYPT_ACTIVATE_SERIALIZE_MEMORY_HARD_PBKDF;
    for (set, flag) in [
        (args.readonly, CRYPT_ACTIVATE_READONLY),
        (args.discards, CRYPT_ACTIVATE_ALLOW_DISCARDS),
        (args.same_cpu_crypt, CRYPT_ACTIVATE_SAME_CPU_CRYPT),
        (
            args.submit_from_crypt_cpus,
            CRYPT_ACTIVATE_SUBMIT_FROM_CRYPT_CPUS,
        ),
        (args.no_read_workqueue, CRYPT_ACTIVATE_NO_READ_WORKQUEUE),
        (args.no_write_workqueue, CRYPT_ACTIVATE_NO_WRITE_WORKQUEUE),
    ] {
        if set {
            flags |= flag;
        }
    }
    flags
}

/// Overwrites and removes the key file at the end, whatever that is.
struct RemoveAndErase(String);

impl Drop for RemoveAndErase {
    fn drop(&mut self) {
        match unlinkat_deallocate(AT_FDCWD, &self.0, UnlinkDeallocateFlags::ERASE) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => {
                log_warning_errno!(e, "Unable to erase key file '{}', ignoring", self.0);
            }
        }
    }
}

fn determine_token_type(args: &Args) -> Option<TokenType> {
    if args.tpm2_device.is_some() {
        Some(TokenType::Tpm2)
    } else if args.fido2_device.is_some() {
        Some(TokenType::Fido2)
    } else if args.pkcs11_uri.is_some() {
        Some(TokenType::Pkcs11)
    } else {
        None
    }
}

fn discover_key(
    key_file: &str,
    volume: &str,
    token_type: Option<TokenType>,
) -> Result<Option<Erased>> {
    let key = find_key_file(
        key_file,
        &["/etc/cryptsetup-keys.d", "/run/cryptsetup-keys.d"],
        &make_bindname(volume, token_type),
    )?;
    if key.is_some() {
        match token_type {
            Some(t) => log_debug!(
                "Automatically discovered encrypted key for volume '{volume}' (token type: {t})."
            ),
            None => log_debug!("Automatically discovered key for volume '{volume}'."),
        }
    }
    Ok(key)
}

fn check_volume_name(volume: &str) -> Result {
    if filename_is_valid(volume) {
        return Ok(());
    }
    Err(log_error_synthetic!(
        Errno::EINVAL,
        "Volume name '{volume}' is not valid."
    ))
}

/// Reads a LUKS header, and has the plugins try its tokens. Returns whether the volume is active now.
fn load_luks(args: &Args, v: &Volume<'_>, source: &str, key_file: Option<&str>) -> Result<bool> {
    v.cd.load(None).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to load LUKS superblock on device {}",
            v.device_name()
        )
    })?;
    if let Some(description) = &args.link_key_description {
        match v.cd.set_keyring_to_link(
            description,
            args.link_key_type.as_deref(),
            args.link_keyring.as_deref(),
        ) {
            Ok(()) => {}
            Err(Errno::ENOSYS) => log_warning!(
                "Loaded libcryptsetup does not support linking volume keys in user specified kernel keyrings upon device activation, ignoring."
            ),
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to set keyring or key description to link volume key in, ignoring"
                );
            }
        }
    }
    if args.header.is_some() {
        v.cd.set_data_device(source)
            .map_err(|e| log_error_errno!(e, "Failed to set LUKS data device {source}"))?;
    }
    // Version 1 has no tokens. Then this fails, which does no harm.
    if key_file.is_none() && use_token_plugins(args) {
        let ask = PluginPin {
            message: "Please enter LUKS2 token PIN:",
            keyring: "luks2-pin",
            credential: "cryptsetup.luks2-pin",
        };
        // SAFETY: nothing is passed to the plugins.
        match unsafe { crypt_activate_by_token_pin_ask_password(args, v, None, null_mut(), &ask) } {
            Ok(()) => {
                log_debug!("Volume {} activated with a LUKS token.", v.name);
                return Ok(true);
            }
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Token activation unsuccessful for device {}",
                    v.device_name()
                );
            }
        }
    }
    Ok(false)
}

fn verb_attach(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let (volume, source) = (argv[1].as_str(), argv[2].as_str());
    let mut key_file = mangle_none(argv.get(3).map(String::as_str));
    let config = mangle_none(argv.get(4).map(String::as_str));
    check_volume_name(volume)?;

    if let Some(file) = key_file.filter(|f| !path_is_absolute(f)) {
        log_warning!("Password file path '{file}' is not absolute. Ignoring.");
        key_file = None;
    }
    if let Some(config) = config {
        parse_crypt_config(args, config)?;
    }
    log_debug!(
        "verb_attach {volume} \u{2190} {source} type={} cipher={}",
        args.volume_type.map_or("", VolumeType::as_str),
        args.cipher.as_deref().unwrap_or_default()
    );

    // A delicious drop of snake oil
    let _ = safe_mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE | libc::MCL_ONFAULT);

    // Not the ones that we find by ourselves, which may be there for other volumes as well.
    let _destroy_key_file = key_file
        .filter(|_| args.keyfile_erase)
        .map(|f| RemoveAndErase(f.to_owned()));

    let cd = match &args.header {
        Some(header) if args.volume_type == Some(VolumeType::Tcrypt) => {
            log_debug!("tcrypt header: {header}");
            CryptDevice::init_data_device(header, source)
        }
        Some(header) => {
            log_debug!("LUKS header: {header}");
            CryptDevice::init(header)
        }
        None => CryptDevice::init(source),
    }
    .map_err(|e| log_error_errno!(e, "crypt_init() failed"))?;

    if cd.is_active(volume) {
        log_info!("Volume {volume} already active.");
        return Ok(0);
    }

    let until = usec_add(now(libc::CLOCK_MONOTONIC), args.timeout);
    let v = Volume {
        cd: &cd,
        name: volume,
        flags: determine_flags(args),
        until: if until == USEC_INFINITY { 0 } else { until },
    };
    if args.key_size == 0 {
        args.key_size = 256 / 8;
    }
    if let Some(file) = key_file
        && stat(file)
            .is_ok_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_mode & 0o005 != 0)
    {
        log_warning!("Key file {file} is world-readable. This is not a good idea!");
    }

    if matches!(args.volume_type, None | Some(VolumeType::AnyLuks))
        && load_luks(args, &v, source, key_file)?
    {
        return Ok(0);
    }
    if args.volume_type == Some(VolumeType::Bitlk) {
        cd.load(CRYPT_BITLK).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to load Bitlocker superblock on device {}",
                v.device_name()
            )
        })?;
    }

    let mut use_cached_passphrase = true;
    let mut try_discover_key = key_file.is_none();
    let mut passphrase_type = PassphraseType::empty();
    let mut passwords = Passwords::default();
    let mut tries = 0;
    while args.tries == 0 || tries < args.tries {
        let token_type = determine_token_type(args);
        log_debug!("Beginning attempt {tries} to unlock.");
        tries += 1;

        // What is tried, one after the other: a key from a security token or TPM2; the key file, or one that was discovered;
        // the empty password, if wanted; and a password that the user is asked for.
        let mut key_data = None;
        if try_discover_key {
            key_data = discover_key(&format!("{volume}.key"), volume, token_type)?;
            try_discover_key = key_data.is_some();
        }
        if token_type.is_none() && key_file.is_none() && key_data.is_none() && passwords.is_empty()
        {
            if args.try_empty_password {
                args.try_empty_password = false;
                key_data = Some(Erased::default());
            } else {
                if passphrase_type.is_empty() {
                    passphrase_type = check_registered_passwords(&cd);
                    if passphrase_type.is_empty() {
                        return Err(log_error_synthetic!(
                            Errno::EINVAL,
                            "No passphrase or recovery key registered."
                        ));
                    }
                }
                let ignore_cached = !use_cached_passphrase || args.verify;
                use_cached_passphrase = false;
                match get_password(
                    args,
                    volume,
                    source,
                    v.until,
                    ignore_cached,
                    passphrase_type,
                ) {
                    Err(Errno::EAGAIN) => continue,
                    p => passwords = p?,
                }
            }
        }

        let key_data = key_data.as_deref();
        let r = if args.volume_type == Some(VolumeType::Tcrypt) {
            attach_tcrypt(args, &v, token_type, key_file, key_data, &passwords)
        } else {
            attach_luks_or_plain_or_bitlk(args, &v, token_type, key_file, key_data, &passwords)
        };
        match r {
            Ok(()) => return Ok(0),
            Err(Errno::EAGAIN) => {}
            Err(e) => return Err(e),
        }

        // It was not that, so go on with the next best thing.
        match token_type {
            Some(TokenType::Tpm2) => args.tpm2_device = TokenChoice::None,
            Some(TokenType::Fido2) => args.fido2_device = TokenChoice::None,
            Some(TokenType::Pkcs11) => args.pkcs11_uri = TokenChoice::None,
            None if try_discover_key => try_discover_key = false,
            None if key_file.is_some() => key_file = None,
            None if !passwords.is_empty() => passwords = Passwords::default(),
            None => log_debug!("Prepared for next attempt to unlock."),
        }
    }
    Err(log_error_synthetic!(
        Errno::EPERM,
        "Too many attempts to activate; giving up."
    ))
}

fn verb_detach(argv: &[String], _: usize, _: &mut Args) -> Result<i32> {
    let volume = argv[1].as_str();
    check_volume_name(volume)?;
    let cd = match CryptDevice::init_by_name(volume) {
        Err(Errno::ENODEV) => {
            log_info!("Volume {volume} already inactive.");
            return Ok(0);
        }
        cd => cd.map_err(|e| {
            log_error_errno!(e, "crypt_init_by_name() for volume '{volume}' failed")
        })?,
    };
    cd.deactivate(volume)
        .map_err(|e| log_error_errno!(e, "Failed to deactivate '{volume}'"))?;
    Ok(0)
}

fn verb_help(_: &[String], _: usize, _: &mut Args) -> Result<i32> {
    CLI.command_print_help(None)
}

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-cryptsetup"],
            abstract_: "Attach or detach an encrypted block device.",
            man_pages: &["systemd-cryptsetup(8)"],
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_help,
            "help",
            &[],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::empty(),
            "",
        ),
        verb(
            verb_attach,
            "attach",
            &["VOLUME SOURCE-DEVICE [KEY-FILE] [CONFIG]"],
            3,
            5,
            VerbFlags::empty(),
            "Attach an encrypted block device",
        ),
        verb(
            verb_detach,
            "detach",
            &["VOLUME"],
            2,
            2,
            VerbFlags::empty(),
            "Detach an encrypted block device",
        ),
    ],
    options: &[HELP, VERSION, INTROSPECT_CLI],
};

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    let mut parser = CLI.option_parser(argv);
    match parser.option_parse()? {
        None => {}
        Some("version") => {
            sd_shared::build::version();
            return Ok(0);
        }
        Some("introspect-cli") => return CLI.introspect_cli(FormatFlags::OFF),
        Some(_) => return CLI.command_print_help(None),
    }
    dlopen_cryptsetup(LOG_ERR)?;
    CLI.dispatch_verb(&parser.args(), &mut Args::default())
}

fn main() -> ExitCode {
    main_function(run)
}
