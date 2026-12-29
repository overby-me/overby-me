//! The token in the header of a LUKS2 volume, the files with signed PCR policies, what a PIN goes through, and which
//! TPMs there are.

use std::fs::read_dir;

use bitflags::bitflags;
use sd_basic::constants::conf_paths;
use sd_basic::errno::errno_of;
use sd_basic::fileio::{ReadFullFileFlags, read_full_fd, search_and_fopen};
use sd_basic::fs_util::readlink_malloc;
use sd_basic::hexdecoct::{base64mem, unbase64mem, unhexmem};
use sd_basic::hmac::hmac_sha256;
use sd_basic::initrd_util::in_initrd;
use sd_basic::limits_util::physical_memory;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::memory_util::Erased;
use sd_basic::parse_util::safe_atoi;
use sd_basic::path_util::{last_path_component, path_join};
use sd_basic::{Errno, Result, log_debug_errno, log_debug_errno_field, log_full_errno, log_info};
use sd_shared::crypto_util::{Argon2IdParameters, kdf_argon2id_derive, kdf_hkdf_sha256};
use sd_shared::format_table::{Cell, Table};
use sd_varlink::json::{self, Builder, Kind, ParseFlags, Value};

use super::*;
use crate::log_debug_synthetic;

pub use sd_basic::tpm2_util::{
    Tpm2Support, tpm2_is_fully_supported, tpm2_is_mostly_supported, tpm2_support, tpm2_support_full,
};
pub use sd_shared::tpm2_util::verb_has_tpm2_generic;

bitflags! {
    /// How a secret is sealed, besides the PCRs.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct TPM2Flags: u32 {
        const USE_PIN = 1 << 0;
        const USE_PCRLOCK = 1 << 1;
        const USE_ARGON2ID = 1 << 2;
    }
}

/// The contents of a "systemd-tpm2" token in a LUKS2 header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tpm2Luks2 {
    pub keyslot: i32,
    pub hash_pcr_mask: u32,
    /// `u16::MAX` if a token does not tell.
    pub pcr_bank: u16,
    pub pubkey: Vec<u8>,
    pub pubkey_policy_ref: Option<String>,
    pub pubkey_pcr_mask: u32,
    /// 0 if a token does not tell.
    pub primary_alg: u16,
    pub blobs: Vec<Vec<u8>>,
    pub policy_hash: Vec<Vec<u8>>,
    pub salt: Vec<u8>,
    pub srk: Vec<u8>,
    pub pcrlock_nv: Vec<u8>,
    pub flags: TPM2Flags,
    pub argon2id_params: Argon2IdParameters,
}

impl Default for Tpm2Luks2 {
    fn default() -> Self {
        Self {
            keyslot: -1,
            hash_pcr_mask: 0,
            pcr_bank: 0,
            pubkey: Vec::new(),
            pubkey_policy_ref: None,
            pubkey_pcr_mask: 0,
            primary_alg: 0,
            blobs: Vec::new(),
            policy_hash: Vec::new(),
            salt: Vec::new(),
            srk: Vec::new(),
            pcrlock_nv: Vec::new(),
            flags: TPM2Flags::empty(),
            argon2id_params: Argon2IdParameters::default(),
        }
    }
}

pub fn tpm2_make_pcr_json_array(mask: u32) -> Value {
    pcrs_in_mask(mask).collect()
}

pub fn tpm2_parse_pcr_json_array(v: &Value) -> Result<u32> {
    let Some(array) = v.as_array() else {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "TPM2 PCR array is not a JSON array."
        ));
    };
    let mut mask = 0;
    for e in array {
        let Some(u) = json::unsigned(e) else {
            return Err(log_debug_synthetic!(
                Errno::EINVAL,
                "TPM2 PCR is not an unsigned integer."
            ));
        };
        if u >= TPM2_PCRS_MAX.into() {
            return Err(log_debug_synthetic!(
                Errno::EINVAL,
                "TPM2 PCR number out of range: {u}"
            ));
        }
        mask |= 1 << u;
    }
    Ok(mask)
}

/// A single item is written without an array around it: that is all older versions understand.
fn tpm2_make_shard_array(data: &[Vec<u8>], encode: fn(&[u8]) -> Value) -> Value {
    match data {
        [single] => encode(single),
        _ => data.iter().map(|d| encode(d)).collect(),
    }
}

/// # Panics
/// Without a blob and a policy hash, and if there is a policy reference but no public key.
#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream has the same assertions, a caller that violates them is broken"
)]
pub fn tpm2_make_luks2_json(p: &Tpm2Luks2) -> Result<Value> {
    assert!(
        p.pubkey_policy_ref.is_none() || !p.pubkey.is_empty(),
        "a policy reference without a public key"
    );
    assert!(!p.blobs.is_empty(), "no blobs");
    assert!(!p.policy_hash.is_empty(), "no policy hashes");

    let string =
        |id: u16, name: fn(u16) -> Option<&'static str>| if id == 0 { None } else { name(id) };
    let argon2id = p.flags.contains(TPM2Flags::USE_ARGON2ID);
    let params = if argon2id {
        p.argon2id_params
    } else {
        Default::default()
    };

    // New fields are to have "_" in their names: "-" was a mistake, it is awkward in other languages.
    Ok(Builder::new()
        .string("type", "systemd-tpm2")
        .strv("keyslots", [p.keyslot.to_string()])
        .pair("tpm2-blob", tpm2_make_shard_array(&p.blobs, json::base64))
        .pair("tpm2-pcrs", tpm2_make_pcr_json_array(p.hash_pcr_mask))
        .non_null("tpm2-pcr-bank", string(p.pcr_bank, tpm2_hash_alg_to_string))
        .non_null(
            "tpm2-primary-alg",
            string(p.primary_alg, tpm2_asym_alg_to_string),
        )
        .pair(
            "tpm2-policy-hash",
            tpm2_make_shard_array(&p.policy_hash, json::hex),
        )
        .pair_condition(p.flags.contains(TPM2Flags::USE_PIN), "tpm2-pin", true)
        .pair_condition(
            p.flags.contains(TPM2Flags::USE_PCRLOCK),
            "tpm2_pcrlock",
            true,
        )
        .pair_condition(
            p.pubkey_pcr_mask != 0,
            "tpm2_pubkey_pcrs",
            tpm2_make_pcr_json_array(p.pubkey_pcr_mask),
        )
        .base64_non_empty("tpm2_pubkey", &p.pubkey)
        .non_null("tpm2_pubkey_ref", p.pubkey_policy_ref.as_deref())
        .base64_non_empty("tpm2_salt", &p.salt)
        .base64_non_empty("tpm2_srk", &p.srk)
        .base64_non_empty("tpm2_pcrlock_nv", &p.pcrlock_nv)
        .pair_condition(argon2id, "tpm2_argon2id_memcost", params.memcost_bytes)
        .pair_condition(argon2id, "tpm2_argon2id_iterations", params.iterations)
        .pair_condition(argon2id, "tpm2_argon2id_lanes", params.lanes)
        .build())
}

fn decode(v: &Value, decode: fn(&str) -> Result<Vec<u8>>) -> Result<Vec<u8>> {
    decode(v.as_str().ok_or(Errno::EINVAL)?)
}

fn unbase64(v: &Value) -> Result<Vec<u8>> {
    decode(v, |s| unbase64mem(s))
}

fn unhex(v: &Value) -> Result<Vec<u8>> {
    decode(v, |s| unhexmem(s))
}

fn tpm2_parse_shard_array(
    v: &Value,
    name: &str,
    decode: fn(&Value) -> Result<Vec<u8>>,
) -> Result<Vec<Vec<u8>>> {
    let items = match v.kind() {
        Kind::Array(a) if a.is_empty() => {
            return Err(log_debug_synthetic!(
                Errno::EINVAL,
                "TPM2 token data contains empty '{name}' array."
            ));
        }
        Kind::Array(a) => a.as_slice(),
        _ => std::slice::from_ref(v),
    };
    items
        .iter()
        .map(|i| {
            decode(i).inspect_err(|e| {
                log_debug_errno_field!(e, "Invalid data in '{name}' field.");
            })
        })
        .collect()
}

/// The keyslot of a LUKS2 token. We never make a token for more than one.
fn cryptsetup_get_keyslot_from_token(v: &Value) -> Result<i32> {
    let slots = v.get("keyslots").ok_or(Errno::ENOENT)?;
    let Some([slot]) = slots.as_array().map(Vec::as_slice) else {
        return Err(Errno::EMEDIUMTYPE);
    };
    let keyslot = safe_atoi(slot.as_str().ok_or(Errno::EMEDIUMTYPE)?)?;
    if keyslot < 0 {
        Err(Errno::EINVAL)
    } else {
        Ok(keyslot)
    }
}

/// Fails with `EUCLEAN` if the keyslot cannot be told: that field belongs to LUKS2 and not to us, so callers may
/// want to go on.
pub fn tpm2_parse_luks2_json(v: &Value) -> Result<Tpm2Luks2> {
    let keyslot = cryptsetup_get_keyslot_from_token(v).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to extract keyslot index from TPM2 JSON data token, skipping"
        );
        Errno::EUCLEAN
    })?;
    Ok(Tpm2Luks2 {
        keyslot,
        ..tpm2_parse_luks2_json_no_keyslot(v)?
    })
}

/// For who does not care about the keyslot, which is left at -1.
pub fn tpm2_parse_luks2_json_no_keyslot(v: &Value) -> Result<Tpm2Luks2> {
    let mut p = Tpm2Luks2 {
        pcr_bank: u16::MAX,
        ..Default::default()
    };

    let field = |name: &str| {
        v.get(name).ok_or_else(|| {
            log_debug_synthetic!(Errno::EINVAL, "TPM2 token data lacks '{name}' field.")
        })
    };
    let not_a =
        |what: &str, kind: &str| log_debug_synthetic!(Errno::EINVAL, "{what} is not {kind}.");
    let base64_field = |name: &str| {
        v.get(name)
            .map(|w| {
                unbase64(w).map_err(|e| {
                    log_debug_errno_field!(e, "Invalid base64 data in '{name}' field.")
                })
            })
            .transpose()
            .map(Option::unwrap_or_default)
    };

    p.hash_pcr_mask = tpm2_parse_pcr_json_array(field("tpm2-pcrs")?)
        .map_err(|e| log_debug_errno!(e, "Failed to parse TPM2 PCR mask"))?;

    // Before systemd 250 there was neither this field nor the next: it was always SHA256 and ECC.
    if let Some(w) = v.get("tpm2-pcr-bank") {
        let s = w
            .as_str()
            .ok_or_else(|| not_a("TPM2 PCR bank", "a string"))?;
        p.pcr_bank = tpm2_hash_alg_from_string(s).inspect_err(|e| {
            log_debug_errno_field!(e, "TPM2 PCR bank invalid or not supported: {s}");
        })?;
    }
    if let Some(w) = v.get("tpm2-primary-alg") {
        let s = w
            .as_str()
            .ok_or_else(|| not_a("TPM2 primary key algorithm", "a string"))?;
        p.primary_alg = tpm2_asym_alg_from_string(s).inspect_err(|e| {
            log_debug_errno_field!(e, "TPM2 asymmetric algorithm invalid or not supported: {s}");
        })?;
    }

    p.blobs = tpm2_parse_shard_array(field("tpm2-blob")?, "tpm2-blob", unbase64)?;
    p.policy_hash = tpm2_parse_shard_array(field("tpm2-policy-hash")?, "tpm2-policy-hash", unhex)?;

    if let Some(w) = v.get("tpm2-pin") {
        let b = w
            .as_bool()
            .ok_or_else(|| not_a("TPM2 PIN policy", "a boolean"))?;
        p.flags.set(TPM2Flags::USE_PIN, b);
    }
    if let Some(w) = v.get("tpm2_pcrlock") {
        let b = w
            .as_bool()
            .ok_or_else(|| not_a("TPM2 pclock policy", "a boolean"))?;
        p.flags.set(TPM2Flags::USE_PCRLOCK, b);
    }

    p.salt = base64_field("tpm2_salt")?;
    if let Some(w) = v.get("tpm2_pubkey_pcrs") {
        p.pubkey_pcr_mask = tpm2_parse_pcr_json_array(w)?;
    }
    if let Some(w) = v.get("tpm2_pubkey") {
        p.pubkey = unbase64(w).inspect_err(|e| {
            log_debug_errno_field!(e, "Failed to decode PCR public key.");
        })?;
    } else if p.pubkey_pcr_mask != 0 {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Public key PCR mask set, but not public key included in JSON data, refusing."
        ));
    }
    if let Some(w) = v.get("tpm2_pubkey_ref") {
        let s = w
            .as_str()
            .ok_or_else(|| not_a("Public key policy reference", "a string"))?;
        if p.pubkey.is_empty() {
            return Err(log_debug_synthetic!(
                Errno::EINVAL,
                "Public key policy reference set, but no public key included in JSON data, refusing."
            ));
        }
        p.pubkey_policy_ref = Some(s.to_owned());
    }
    p.srk = base64_field("tpm2_srk")?;
    p.pcrlock_nv = base64_field("tpm2_pcrlock_nv")?;

    let unsigned = |name: &str| {
        v.get(name)
            .map(|w| json::unsigned(w).ok_or_else(|| not_a(name, "an unsigned integer")))
            .transpose()
    };
    let unsigned32 = |name: &str| match unsigned(name)? {
        None => Ok(0),
        Some(raw) => u32::try_from(raw)
            .ok()
            .filter(|u| *u != 0)
            .ok_or_else(|| log_debug_synthetic!(Errno::EUCLEAN, "{name} value out of range.")),
    };
    let ap = &mut p.argon2id_params;
    if let Some(memcost) = unsigned("tpm2_argon2id_memcost")? {
        if memcost == 0 {
            return Err(log_debug_synthetic!(
                Errno::EUCLEAN,
                "tpm2_argon2id_memcost must be non-zero."
            ));
        }
        ap.memcost_bytes = memcost;
    }
    ap.iterations = unsigned32("tpm2_argon2id_iterations")?;
    ap.lanes = unsigned32("tpm2_argon2id_lanes")?;
    if ap.memcost_bytes > 0 && ap.iterations > 0 && ap.lanes > 0 {
        if p.salt.is_empty() {
            return Err(log_debug_synthetic!(
                Errno::EINVAL,
                "Argon2id PIN requires salt in LUKS2 token."
            ));
        }
        if ap.memcost_bytes > physical_memory() {
            return Err(log_debug_synthetic!(
                Errno::EUCLEAN,
                "Argon2id memory cost exceeds physical memory."
            ));
        }
        p.flags |= TPM2Flags::USE_ARGON2ID;
    } else if ap.memcost_bytes > 0 || ap.iterations > 0 || ap.lanes > 0 {
        return Err(log_debug_synthetic!(
            Errno::EUCLEAN,
            "Incomplete Argon2id parameters in LUKS2 token."
        ));
    }
    Ok(p)
}

/// The first half of the derived key, and the second one in Base64, which is the PIN for the TPM.
pub fn tpm2_argon2id_derive_split(
    pin: &str,
    salt: &[u8],
    params: &Argon2IdParameters,
) -> Result<(Erased, Erased)> {
    let derived = kdf_argon2id_derive(pin.as_bytes(), salt, params, 64)?;
    let (key1, pin) = derived.split_at(32);
    Ok((
        Erased::from(key1.to_vec()),
        Erased::from(base64mem(pin).into_bytes()),
    ))
}

/// The volume key, from what `tpm2_argon2id_derive_split()` returned first and what the TPM unsealed.
pub fn tpm2_argon2id_hkdf(key1: &[u8], unsealed: &[u8]) -> Result<Erased> {
    kdf_hkdf_sha256(key1, unsealed, b"systemd-tpm2-argon2id-lock", 32)
}

const PBKDF2_HMAC_SHA256_ITERATIONS: usize = 10000;

/// PBKDF2 (RFC 2898, section 5.2) for a key of 32 bytes. That is the size of the digest, so there is one block only.
///
/// # Panics
/// If either argument is empty.
pub fn tpm2_util_pbkdf2_hmac_sha256(pass: &[u8], salt: &[u8]) -> Erased {
    assert!(!pass.is_empty(), "no password");
    assert!(!salt.is_empty(), "no salt");
    let block = Erased::from([salt, &1u32.to_be_bytes()].concat());
    let mut u = Erased::from(hmac_sha256(pass, &block).to_vec());
    let mut key = u.clone();
    for _ in 1..PBKDF2_HMAC_SHA256_ITERATIONS {
        u = Erased::from(hmac_sha256(pass, &u).to_vec());
        for (k, u) in key.iter_mut().zip(u.iter()) {
            *k ^= u;
        }
    }
    key
}

const TPMRM: &str = "/sys/class/tpmrm";

/// The names in /sys/class/tpmrm. Without that directory there are none.
fn tpmrm_devices(log_level: i32) -> Result<Vec<String>> {
    let entries = read_dir(TPMRM).map_err(|e| errno_of(&e)).and_then(|d| {
        d.map(|e| {
            e.map(|e| e.file_name().to_string_lossy().into_owned())
                .map_err(|e| errno_of(&e))
        })
        .collect()
    });
    entries.or_else(|e| {
        let level = if e == Errno::ENOENT {
            LOG_DEBUG
        } else {
            log_level
        };
        log_full_errno!(level, e, "Failed to open {TPMRM}");
        if e == Errno::ENOENT {
            Ok(Vec::new())
        } else {
            Err(e)
        }
    })
}

/// Prints a table of all TPMs.
pub fn tpm2_list_devices(legend: bool, quiet: bool) -> Result<()> {
    let mut t = Table::new(&["path", "device", "driver"]);
    t.set_header(legend);
    for name in tpmrm_devices(LOG_ERR)? {
        let device_path = path_join(&[TPMRM, &name, "device"]);
        let device = readlink_malloc(&device_path)
            .inspect_err(|e| {
                log_debug_errno!(e, "Failed to read device symlink {device_path}, ignoring");
            })
            .ok();
        let driver = device.as_ref().and_then(|_| {
            let driver_path = path_join(&[&device_path, "driver"]);
            readlink_malloc(&driver_path)
                .inspect_err(|e| {
                    log_debug_errno!(e, "Failed to read driver symlink {driver_path}, ignoring");
                })
                .ok()
        });
        t.add_many([
            Cell::path(path_join(&["/dev", &name])),
            Cell::opt_string(device.as_deref().map(last_path_component)),
            Cell::opt_string(driver.as_deref().map(last_path_component)),
        ]);
    }
    if t.is_empty() && !quiet {
        log_info!("No suitable TPM2 devices found.");
        return Ok(());
    }
    t.print_or_warn()
}

/// The device node of the only TPM. `ENOTUNIQ` if there are more, `ENODEV` if there is none.
pub fn tpm2_find_device_auto() -> Result<String> {
    match tpmrm_devices(LOG_DEBUG)?.as_slice() {
        [] => Err(log_debug_synthetic!(
            Errno::ENODEV,
            "No TPM2 (tpmrm) device found."
        )),
        [name] => Ok(path_join(&["/dev", name])),
        _ => Err(log_debug_synthetic!(
            Errno::ENOTUNIQ,
            "More than one TPM2 (tpmrm) device found."
        )),
    }
}

/// An absolute path is taken as is, the name of a file is looked for in /etc/systemd and so on. Without one that is
/// `default`, in the initrd in /.extra/ as well. That directory is not trustworthy, so it does not count otherwise.
fn open_pcr_file(path: Option<&str>, default: &str, what: &str) -> Result<(std::fs::File, String)> {
    let mut search = conf_paths("systemd");
    if path.is_none() && in_initrd() {
        search.push("/.extra".to_owned());
    }
    let path = path.unwrap_or(default);
    search_and_fopen(path, None, &search)
        .map_err(|e| log_debug_errno!(e, "Failed to find {what} file '{path}'"))
}

/// The JSON file with signatures of PCR policies.
pub fn tpm2_load_pcr_signature(path: Option<&str>) -> Result<Value> {
    let (mut f, path) = open_pcr_file(path, "tpm2-pcr-signature.json", "TPM PCR signature")?;
    json::parse_file(&mut f, Some(&path), ParseFlags::empty()).map_err(|e| {
        log_debug_errno!(
            e.errno,
            "Failed to parse TPM PCR signature JSON object '{path}'"
        );
        // Not the error of the parser: that may be EUCLEAN, which tells our callers that a PCR was extended meanwhile.
        Errno::EBADMSG
    })
}

/// The public key for such signatures, in PEM format.
pub fn tpm2_load_pcr_public_key(path: Option<&str>) -> Result<Vec<u8>> {
    use std::os::fd::AsFd;
    let (f, path) = open_pcr_file(path, "tpm2-pcr-public-key.pem", "TPM PCR public key")?;
    read_full_fd(f.as_fd(), None, None, ReadFullFileFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to load TPM PCR public key PEM file '{path}'"))
}
