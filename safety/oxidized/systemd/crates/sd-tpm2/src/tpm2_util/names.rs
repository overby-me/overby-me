//! The PCRs and algorithms and their names.

use sd_basic::parse_util::safe_atou;
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::{Errno, Result, log_debug};

use crate::log_debug_synthetic;
use crate::tss::*;

pub const TPM2_PCRS_MAX: u32 = 24;
pub const TPM2_PCRS_MASK: u32 = (1 << TPM2_PCRS_MAX) - 1;

pub const TPM2_SRK_HANDLE: TPM2_HANDLE = 0x81000001;
pub const TPM2_EK_HANDLE: TPM2_HANDLE = 0x81010001;
pub const TPM2_MAX_SEALED_DATA: usize = 128;

/// The handles that the "Registry of Reserved TPM 2.0 Handles and Localities" leaves to nobody.
pub const TPM2_NV_INDEX_UNASSIGNED_FIRST: TPM2_HANDLE = 0x01800000;
pub const TPM2_NV_INDEX_UNASSIGNED_LAST: TPM2_HANDLE = 0x01BFFFFF;

// 0 to 7 are named after the "TCG PC Client Specific Platform Firmware Profile Specification", 9 to 15 after the
// "Linux TPM PCR Registry".
pub const TPM2_PCR_PLATFORM_CODE: u32 = 0;
pub const TPM2_PCR_PLATFORM_CONFIG: u32 = 1;
pub const TPM2_PCR_EXTERNAL_CODE: u32 = 2;
pub const TPM2_PCR_EXTERNAL_CONFIG: u32 = 3;
pub const TPM2_PCR_BOOT_LOADER_CODE: u32 = 4;
pub const TPM2_PCR_BOOT_LOADER_CONFIG: u32 = 5;
pub const TPM2_PCR_HOST_PLATFORM: u32 = 6;
pub const TPM2_PCR_SECURE_BOOT_POLICY: u32 = 7;
pub const TPM2_PCR_KERNEL_INITRD: u32 = 9;
pub const TPM2_PCR_IMA: u32 = 10;
/// What sd-stub runs: kernel, initrd and so on. Only static data of the PE image, so it can be calculated in advance.
pub const TPM2_PCR_KERNEL_BOOT: u32 = 11;
/// The kernel command line and credentials passed to sd-stub.
pub const TPM2_PCR_KERNEL_CONFIG: u32 = 12;
/// The system extension images for the initrd.
pub const TPM2_PCR_SYSEXTS: u32 = 13;
pub const TPM2_PCR_SHIM_POLICY: u32 = 14;
/// The root file system's volume key, the machine ID and so on.
pub const TPM2_PCR_SYSTEM_IDENTITY: u32 = 15;
pub const TPM2_PCR_DEBUG: u32 = 16;
pub const TPM2_PCR_APPLICATION_SUPPORT: u32 = 23;

pub const TPM2_PCR_INDEX_DEFAULT_LEGACY: u32 = TPM2_PCR_SECURE_BOOT_POLICY;
pub const TPM2_PCR_MASK_DEFAULT_LEGACY: u32 = 1 << TPM2_PCR_INDEX_DEFAULT_LEGACY;

// The tags of EV_EVENT_TAG records in the event log.
pub const LOADER_CONF_EVENT_TAG_ID: u32 = 0xf5bc582a;
pub const DEVICETREE_ADDON_EVENT_TAG_ID: u32 = 0x6c46f751;
pub const INITRD_ADDON_EVENT_TAG_ID: u32 = 0x49dffe0f;
pub const UCODE_ADDON_EVENT_TAG_ID: u32 = 0xdac08e1a;
pub const UKI_PROFILE_EVENT_TAG_ID: u32 = 0x13aed6db;
pub const SMBIOS_TYPE1_EVENT_TAG_ID: u32 = 0xd5cb7cbc;
pub const SMBIOS_TYPE2_EVENT_TAG_ID: u32 = 0xe0d47bc8;
pub const SMBIOS_TYPE11_EVENT_TAG_ID: u32 = 0xc0b3bd23;

/// `tpm2_hash_algorithms[]`
pub const TPM2_HASH_ALGORITHMS: [TPM2_ALG_ID; 4] = [
    TPM2_ALG_SHA1,
    TPM2_ALG_SHA256,
    TPM2_ALG_SHA384,
    TPM2_ALG_SHA512,
];

/// The PCR banks to bind policies to, the best first. SHA256 stays at the top because existing secrets are bound to it,
/// SHA384 is before SHA512 because its digests take less room in the event log.
pub(super) const TPM2_PCR_BANK_PREFERENCE: [TPM2_ALG_ID; 4] = [
    TPM2_ALG_SHA256,
    TPM2_ALG_SHA384,
    TPM2_ALG_SHA512,
    TPM2_ALG_SHA1,
];

/// For enrollments that did not record their bank: the code that made them knew these two only.
pub(super) const TPM2_PCR_BANK_PREFERENCE_LEGACY: [TPM2_ALG_ID; 2] =
    [TPM2_ALG_SHA256, TPM2_ALG_SHA1];

pub(super) fn pcr_bank_from_efi_active(
    banks: &[TPM2_ALG_ID],
    active_banks: u32,
) -> Result<TPM2_ALG_ID> {
    banks
        .iter()
        .copied()
        .find(|b| active_banks & (1 << b) != 0)
        .ok_or(Errno::EOPNOTSUPP)
}

pub fn tpm2_pcr_bank_from_efi_active(active_banks: u32) -> Result<TPM2_ALG_ID> {
    pcr_bank_from_efi_active(&TPM2_PCR_BANK_PREFERENCE, active_banks)
}

pub fn tpm2_pcr_bank_from_efi_active_legacy(active_banks: u32) -> Result<TPM2_ALG_ID> {
    pcr_bank_from_efi_active(&TPM2_PCR_BANK_PREFERENCE_LEGACY, active_banks)
}

pub fn tpm2_pcr_index_valid(pcr: u32) -> bool {
    pcr < TPM2_PCRS_MAX
}

pub fn tpm2_pcr_mask_valid(mask: u64) -> bool {
    mask <= u64::from(TPM2_PCRS_MASK)
}

/// `FOREACH_PCR_IN_MASK()`
pub fn pcrs_in_mask(mask: u32) -> impl Iterator<Item = u32> {
    (0..TPM2_PCRS_MAX).filter(move |i| mask & (1 << i) != 0)
}

const TPM2_PCR_INDEX_TABLE: [(u32, &str); 17] = [
    (TPM2_PCR_PLATFORM_CODE, "platform-code"),
    (TPM2_PCR_PLATFORM_CONFIG, "platform-config"),
    (TPM2_PCR_EXTERNAL_CODE, "external-code"),
    (TPM2_PCR_EXTERNAL_CONFIG, "external-config"),
    (TPM2_PCR_BOOT_LOADER_CODE, "boot-loader-code"),
    (TPM2_PCR_BOOT_LOADER_CONFIG, "boot-loader-config"),
    (TPM2_PCR_HOST_PLATFORM, "host-platform"),
    (TPM2_PCR_SECURE_BOOT_POLICY, "secure-boot-policy"),
    (TPM2_PCR_KERNEL_INITRD, "kernel-initrd"),
    (TPM2_PCR_IMA, "ima"),
    (TPM2_PCR_KERNEL_BOOT, "kernel-boot"),
    (TPM2_PCR_KERNEL_CONFIG, "kernel-config"),
    (TPM2_PCR_SYSEXTS, "sysexts"),
    (TPM2_PCR_SHIM_POLICY, "shim-policy"),
    (TPM2_PCR_SYSTEM_IDENTITY, "system-identity"),
    (TPM2_PCR_DEBUG, "debug"),
    (TPM2_PCR_APPLICATION_SUPPORT, "application-support"),
];

pub fn tpm2_pcr_index_to_string(pcr: u32) -> Option<&'static str> {
    TPM2_PCR_INDEX_TABLE
        .iter()
        .find(|(i, _)| *i == pcr)
        .map(|(_, name)| *name)
}

/// The number of a PCR, given by its name or as a number.
pub fn tpm2_pcr_index_from_string(s: &str) -> Result<u32> {
    if let Some((i, _)) = TPM2_PCR_INDEX_TABLE.iter().find(|(_, name)| *name == s) {
        return Ok(*i);
    }
    safe_atou(s)
        .ok()
        .filter(|u| tpm2_pcr_index_valid(*u))
        .ok_or(Errno::EINVAL)
}

/// The name of an NvPCR must not be that of a PCR.
pub fn tpm2_nvpcr_name_is_valid(name: &str) -> bool {
    string_is_safe(name, StringSafeFlags::FILENAME) && tpm2_pcr_index_from_string(name).is_err()
}

pub fn tpm2_hash_alg_to_size(alg: u16) -> Result<usize> {
    hash::digest_size(alg)
        .ok_or_else(|| log_debug_synthetic!(Errno::EINVAL, "Unknown hash algorithm id {alg:#x}"))
}

type Names = [(TPM2_ALG_ID, &'static str)];

const HASH_ALGS: &Names = &[
    (TPM2_ALG_SHA1, "sha1"),
    (TPM2_ALG_SHA256, "sha256"),
    (TPM2_ALG_SHA384, "sha384"),
    (TPM2_ALG_SHA512, "sha512"),
];
const ASYM_ALGS: &Names = &[(TPM2_ALG_ECC, "ecc"), (TPM2_ALG_RSA, "rsa")];
const SYM_ALGS: &Names = &[(TPM2_ALG_AES, "aes")];
const SYM_MODES: &Names = &[
    (TPM2_ALG_CTR, "ctr"),
    (TPM2_ALG_OFB, "ofb"),
    (TPM2_ALG_CBC, "cbc"),
    (TPM2_ALG_CFB, "cfb"),
    (TPM2_ALG_ECB, "ecb"),
];

fn to_string(names: &Names, what: &str, id: u16) -> Option<&'static str> {
    let name = names.iter().find(|(i, _)| *i == id).map(|(_, name)| *name);
    if name.is_none() {
        log_debug!("Unknown {what} id 0x{id:x}");
    }
    name
}

fn from_string(names: &Names, what: &str, s: &str) -> Result<u16> {
    names
        .iter()
        .find(|(_, name)| name.eq_ignore_ascii_case(s))
        .map(|(id, _)| *id)
        .ok_or_else(|| log_debug_synthetic!(Errno::EINVAL, "Unknown {what} name '{s}'"))
}

pub fn tpm2_hash_alg_to_string(alg: u16) -> Option<&'static str> {
    to_string(HASH_ALGS, "hash algorithm", alg)
}

pub fn tpm2_hash_alg_from_string(alg: &str) -> Result<u16> {
    from_string(HASH_ALGS, "hash algorithm", alg)
}

pub fn tpm2_asym_alg_to_string(alg: u16) -> Option<&'static str> {
    to_string(ASYM_ALGS, "asymmetric algorithm", alg)
}

pub fn tpm2_asym_alg_from_string(alg: &str) -> Result<u16> {
    from_string(ASYM_ALGS, "asymmetric algorithm", alg)
}

pub fn tpm2_sym_alg_to_string(alg: u16) -> Option<&'static str> {
    to_string(SYM_ALGS, "symmetric algorithm", alg)
}

pub fn tpm2_sym_mode_to_string(mode: u16) -> Option<&'static str> {
    to_string(SYM_MODES, "symmetric mode", mode)
}

pub fn tpm2_sym_mode_from_string(mode: &str) -> Result<u16> {
    from_string(SYM_MODES, "symmetric mode", mode)
}

pub fn tpm2_pcr_mask_to_string(mask: u32) -> String {
    pcrs_in_mask(mask)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join("+")
}
