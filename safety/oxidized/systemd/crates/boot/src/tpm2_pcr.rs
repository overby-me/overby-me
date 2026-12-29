//! `src/fundamental/tpm2-pcr.h`: the PCRs that systemd-boot and the stub measure into, and the tags of `EV_EVENT_TAG` records in the event log.

pub const TPM2_PCR_PLATFORM_CONFIG: u32 = 1;
pub const TPM2_PCR_BOOT_LOADER_CONFIG: u32 = 5;
/// What a unified kernel image consists of. Unlike PCR 4, which has the whole image, this can be calculated in advance.
pub const TPM2_PCR_KERNEL_BOOT: u32 = 11;
/// The kernel command line and the credentials that are passed on
pub const TPM2_PCR_KERNEL_CONFIG: u32 = 12;
/// The system extensions that are passed on
pub const TPM2_PCR_SYSEXTS: u32 = 13;

pub const LOADER_CONF_EVENT_TAG_ID: u32 = 0xf5bc582a;
pub const DEVICETREE_ADDON_EVENT_TAG_ID: u32 = 0x6c46f751;
pub const INITRD_ADDON_EVENT_TAG_ID: u32 = 0x49dffe0f;
pub const UCODE_ADDON_EVENT_TAG_ID: u32 = 0xdac08e1a;
pub const UKI_PROFILE_EVENT_TAG_ID: u32 = 0x13aed6db;
pub const SMBIOS_TYPE1_EVENT_TAG_ID: u32 = 0xd5cb7cbc;
pub const SMBIOS_TYPE2_EVENT_TAG_ID: u32 = 0xe0d47bc8;
pub const SMBIOS_TYPE11_EVENT_TAG_ID: u32 = 0xc0b3bd23;
