//! `src/shared/efi-api.c`: what the firmware tells about the TPM, its setup, and its boot entries.

use std::sync::{Mutex, OnceLock, PoisonError};

use nix::sys::stat::{FileStat, stat};
use nix::unistd::{AccessFlags, access};

use crate::efivars::{
    efi_get_variable, efi_get_variable_string, efi_global_variable, efi_loader_variable,
    efi_set_variable, efi_tilt_backslashes, efivar_path, is_efi_boot,
};
use crate::errno::{Errno, Result, errno_of};
use crate::fileio::read_virtual_file;
use crate::id128::Id128;
use crate::parse_util::safe_atou_full;
use crate::stat_util::stat_inode_unmodified;
use crate::utf8::utf16_to_utf8;

/// Bits of the EFI TCG2 protocol, and the algorithm IDs that are the bit numbers of the result.
const HASH_ALGORITHMS: [(u32, u32); 4] = [
    (0x01, 0x04), // SHA1
    (0x02, 0x0b), // SHA256
    (0x04, 0x0c), // SHA384
    (0x08, 0x0d), // SHA512
];

/// The enabled PCR banks as a mask of `TPM2_ALG_*` IDs, `u32::MAX` if the firmware supports a TPM2
/// but is too old to tell.
pub fn efi_get_active_pcr_banks() -> Result<u32> {
    static CACHE: Mutex<Option<u32>> = Mutex::new(None);

    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(banks) = *cache {
        return Ok(banks);
    }
    let text = efi_get_variable_string(&efi_loader_variable("LoaderTpm2ActivePcrBanks"))
        .map_err(|e| log_debug_errno!(e, "Failed to read LoaderTpm2ActivePcrBanks variable"))?;
    let efi_bits = safe_atou_full(&text, 16)
        .map_err(|e| log_debug_errno!(e, "Failed to parse LoaderTpm2ActivePcrBanks variable"))?;
    let banks = if efi_bits == u32::MAX {
        u32::MAX
    } else {
        HASH_ALGORITHMS
            .iter()
            .filter(|(efi, _)| efi_bits & efi != 0)
            .fold(0, |bits, (_, tcg)| bits | 1 << tcg)
    };
    *cache = Some(banks);
    Ok(banks)
}

/// Whether there is a TPM2 the EFI firmware knows about.
pub fn efi_has_tpm2() -> bool {
    static CACHE: OnceLock<bool> = OnceLock::new();
    *CACHE.get_or_init(|| {
        if !is_efi_boot() {
            return false;
        }
        // The most accurate source is the boot loader.
        if let Ok(banks) = efi_get_active_pcr_banks() {
            return banks != 0;
        }

        // The table for the event log, which some firmware has even if TPM2 support is disabled.
        match access("/sys/firmware/acpi/tables/TPM2", AccessFlags::F_OK) {
            Ok(()) => return true,
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Unable to test whether /sys/firmware/acpi/tables/TPM2 exists, assuming it doesn't"
                );
            }
        }

        // The other place for the log may also belong to a TPM 1.2.
        match access("/sys/kernel/security/tpm0/binary_bios_measurements", AccessFlags::F_OK) {
            Ok(()) => match read_virtual_file("/sys/class/tpm/tpm0/tpm_version_major", None) {
                Ok((major, _)) => return major.trim_ascii() == b"2",
                Err(e) => {
                    log_debug_errno!(
                        e,
                        "Unable to read /sys/class/tpm/tpm0/tpm_version_major, assuming TPM does not qualify as TPM2"
                    );
                }
            },
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Unable to test whether /sys/kernel/security/tpm0/binary_bios_measurements exists, \
                     assuming it doesn't"
                );
            }
        }
        false
    })
}

const EFI_OS_INDICATIONS_BOOT_TO_FW_UI: u64 = 1;

/// The value of a variable with 64 bits.
fn efi_get_variable_u64(name: &str) -> Result<u64> {
    let (_, v) = efi_get_variable(&efi_global_variable(name))?;
    v.try_into()
        .map(u64::from_ne_bytes)
        .map_err(|_e| Errno::EINVAL)
}

/// `EOPNOTSUPP` if the firmware cannot be told to show its setup at the next boot.
pub fn efi_reboot_to_firmware_supported() -> Result {
    static CACHE: Mutex<Option<bool>> = Mutex::new(None);

    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let supported = match *cache {
        Some(supported) => supported,
        None if !is_efi_boot() => false,
        None => match efi_get_variable_u64("OsIndicationsSupported") {
            Ok(b) => b & EFI_OS_INDICATIONS_BOOT_TO_FW_UI != 0,
            Err(Errno::ENOENT) => false,
            Err(e) => return Err(e),
        },
    };
    *cache = Some(supported);
    if supported {
        Ok(())
    } else {
        Err(Errno::EOPNOTSUPP)
    }
}

fn get_os_indications() -> Result<u64> {
    static CACHE: Mutex<Option<(FileStat, u64)>> = Mutex::new(None);

    efi_reboot_to_firmware_supported()?;

    // Some firmware removes the variable when it is unset, so its absence is a value.
    let new_stat = match stat(efivar_path(&efi_global_variable("OsIndications")).as_str()) {
        Ok(st) => st,
        Err(Errno::ENOENT) => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((cache_stat, b)) = &*cache
        && stat_inode_unmodified(&new_stat, cache_stat)
    {
        return Ok(*b);
    }
    let b = match efi_get_variable_u64("OsIndications") {
        Ok(b) => b,
        Err(Errno::ENOENT) => return Ok(0),
        Err(e) => return Err(e),
    };
    *cache = Some((new_stat, b));
    Ok(b)
}

/// Whether the next boot goes to the setup of the firmware. `EOPNOTSUPP` as above.
pub fn efi_get_reboot_to_firmware() -> Result<bool> {
    Ok(get_os_indications()? & EFI_OS_INDICATIONS_BOOT_TO_FW_UI != 0)
}

pub fn efi_set_reboot_to_firmware(value: bool) -> Result {
    let b = get_os_indications()?;
    let b_new = if value {
        b | EFI_OS_INDICATIONS_BOOT_TO_FW_UI
    } else {
        b & !EFI_OS_INDICATIONS_BOOT_TO_FW_UI
    };
    // There is firmware with bugs in writing variables, so only do that if it changes anything.
    if b == b_new {
        return Ok(());
    }
    efi_set_variable(&efi_global_variable("OsIndications"), &b_new.to_ne_bytes())
}

// `EFI_LOAD_OPTION`: attributes, size of the device path, title, device path
const LOAD_OPTION_ACTIVE: u32 = 0x0000_0001;
const LOAD_OPTION_TITLE: usize = 6;

// Every node of a device path has type, sub-type and size in front.
const DEVICE_PATH_HEADER: usize = 4;
const MEDIA_DEVICE_PATH: u8 = 0x04;
const MEDIA_HARDDRIVE_DP: u8 = 0x01;
const MEDIA_FILEPATH_DP: u8 = 0x04;
const END_DEVICE_PATH_TYPE: u8 = 0x7f;
const END_ENTIRE_DEVICE_PATH_SUBTYPE: u8 = 0xff;
/// Number, start and size of the partition, its UUID, and the kinds of partition table and UUID
const DRIVE_PATH_SIZE: usize = 38;
const MBR_TYPE_EFI_PARTITION_TABLE_HEADER: u8 = 0x02;
const SIGNATURE_TYPE_GUID: u8 = 0x02;

/// A GUID has its first three fields in little endian. This goes both ways.
pub fn efi_id128_to_guid(id: Id128) -> [u8; 16] {
    let mut b = id.bytes;
    b[..4].reverse();
    b[4..6].reverse();
    b[6..8].reverse();
    b
}

pub fn efi_guid_to_id128(guid: [u8; 16]) -> Id128 {
    Id128::from_bytes(efi_id128_to_guid(Id128::from_bytes(guid)))
}

/// An entry in the boot menu of the firmware.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EfiBootOption {
    pub title: String,
    /// Null if it is not on a GPT partition.
    pub partition: Id128,
    pub path: Option<String>,
    pub active: bool,
}

fn boot_variable(id: u16) -> String {
    efi_global_variable(&format!("Boot{id:04X}"))
}

fn parse_boot_option(buf: &[u8]) -> Result<EfiBootOption> {
    let Some((header, rest)) = buf.split_at_checked(LOAD_OPTION_TITLE) else {
        return Err(Errno::ENOENT);
    };
    let attr = u32::from_ne_bytes([header[0], header[1], header[2], header[3]]);
    let path_len = usize::from(u16::from_ne_bytes([header[4], header[5]]));
    let title_size = rest
        .as_chunks::<2>()
        .0
        .iter()
        .position(|c| *c == [0, 0])
        .ok_or(Errno::EINVAL)?
        * 2
        + 2;
    let mut option = EfiBootOption {
        title: utf16_to_utf8(&rest[..title_size - 2]),
        active: attr & LOAD_OPTION_ACTIVE != 0,
        ..Default::default()
    };

    // Firmware writes strange things here, so stop at what does not fit.
    let mut nodes = &rest[title_size..];
    nodes = &nodes[..path_len.min(nodes.len())];
    while nodes.len() >= DEVICE_PATH_HEADER {
        let (kind, sub_type) = (nodes[0], nodes[1]);
        let length = usize::from(u16::from_ne_bytes([nodes[2], nodes[3]]));
        if length < DEVICE_PATH_HEADER || length > nodes.len() {
            break;
        }
        if kind == END_DEVICE_PATH_TYPE && sub_type == END_ENTIRE_DEVICE_PATH_SUBTYPE {
            break;
        }
        let data = &nodes[DEVICE_PATH_HEADER..length];
        nodes = &nodes[length..];
        match (kind, sub_type) {
            (MEDIA_DEVICE_PATH, MEDIA_HARDDRIVE_DP) => {
                if data.len() < DRIVE_PATH_SIZE {
                    break;
                }
                if data[36..DRIVE_PATH_SIZE]
                    == [MBR_TYPE_EFI_PARTITION_TABLE_HEADER, SIGNATURE_TYPE_GUID]
                {
                    let mut guid = [0; 16];
                    guid.copy_from_slice(&data[20..36]);
                    option.partition = efi_guid_to_id128(guid);
                }
            }
            (MEDIA_DEVICE_PATH, MEDIA_FILEPATH_DP) if option.path.is_none() => {
                let end = data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .position(|c| *c == [0, 0])
                    .map_or(data.len(), |n| n * 2);
                option.path = Some(efi_tilt_backslashes(&utf16_to_utf8(&data[..end])));
            }
            _ => {}
        }
    }
    Ok(option)
}

pub fn efi_get_boot_option(id: u16) -> Result<EfiBootOption> {
    if !is_efi_boot() {
        return Err(Errno::EOPNOTSUPP);
    }
    parse_boot_option(&efi_get_variable(&boot_variable(id))?.1)
}

/// The partition that a boot option is on, in sectors.
#[derive(Clone, Copy, Debug)]
pub struct EfiPartition {
    pub part: u32,
    pub start: u64,
    pub size: u64,
    pub uuid: Id128,
}

fn build_boot_option(title: &str, partition: &EfiPartition, path: &str) -> Result<Vec<u8>> {
    // Byte by byte, as upstream does it: these are not meant to have anything but ASCII.
    let to_utf16 = |s: &str| -> Vec<u8> {
        s.bytes()
            .chain([0])
            .flat_map(|b| i16::from(b.cast_signed()).to_ne_bytes())
            .collect()
    };
    let node = |kind: u8, sub_type: u8, data: &[u8]| -> Result<Vec<u8>> {
        let length = u16::try_from(DEVICE_PATH_HEADER + data.len()).map_err(|_e| Errno::E2BIG)?;
        Ok([&[kind, sub_type][..], &length.to_ne_bytes(), data].concat())
    };

    let drive = [
        &partition.part.to_ne_bytes()[..],
        &partition.start.to_ne_bytes(),
        &partition.size.to_ne_bytes(),
        &efi_id128_to_guid(partition.uuid),
        &[MBR_TYPE_EFI_PARTITION_TABLE_HEADER, SIGNATURE_TYPE_GUID],
    ]
    .concat();
    let nodes = [
        node(MEDIA_DEVICE_PATH, MEDIA_HARDDRIVE_DP, &drive)?,
        node(
            MEDIA_DEVICE_PATH,
            MEDIA_FILEPATH_DP,
            &to_utf16(&path.replace('/', "\\")),
        )?,
        node(END_DEVICE_PATH_TYPE, END_ENTIRE_DEVICE_PATH_SUBTYPE, &[])?,
    ]
    .concat();
    let path_len = u16::try_from(nodes.len()).map_err(|_e| Errno::E2BIG)?;
    Ok([
        &LOAD_OPTION_ACTIVE.to_ne_bytes()[..],
        &path_len.to_ne_bytes(),
        &to_utf16(title),
        &nodes,
    ]
    .concat())
}

pub fn efi_add_boot_option(id: u16, title: &str, partition: &EfiPartition, path: &str) -> Result {
    if !is_efi_boot() {
        return Err(Errno::EOPNOTSUPP);
    }
    efi_set_variable(
        &boot_variable(id),
        &build_boot_option(title, partition, path)?,
    )
}

pub fn efi_remove_boot_option(id: u16) -> Result {
    if !is_efi_boot() {
        return Err(Errno::EOPNOTSUPP);
    }
    efi_set_variable(&boot_variable(id), &[])
}

/// `ENOENT` also if it is empty.
pub fn efi_get_boot_order() -> Result<Vec<u16>> {
    if !is_efi_boot() {
        return Err(Errno::EOPNOTSUPP);
    }
    let (_, buf) = efi_get_variable(&efi_global_variable("BootOrder"))?;
    if buf.is_empty() {
        return Err(Errno::ENOENT);
    }
    if buf.len() % 2 != 0 {
        return Err(Errno::EINVAL);
    }
    Ok(buf
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_ne_bytes(*c))
        .collect())
}

pub fn efi_set_boot_order(order: &[u16]) -> Result {
    if !is_efi_boot() {
        return Err(Errno::EOPNOTSUPP);
    }
    let buf: Vec<_> = order.iter().flat_map(|id| id.to_ne_bytes()).collect();
    efi_set_variable(&efi_global_variable("BootOrder"), &buf)
}

/// The number in the name of a variable like `Boot0001-...`.
fn boot_option_id(name: &str) -> Option<u16> {
    let hex = name
        .strip_prefix("Boot")?
        .strip_suffix(&efi_global_variable(""))?;
    let valid = hex.len() == 4 && hex.bytes().all(|c| matches!(c, b'0'..=b'9' | b'A'..=b'F'));
    valid.then(|| u16::from_str_radix(hex, 16).ok())?
}

/// All that are there, sorted by number.
pub fn efi_get_boot_options() -> Result<Vec<u16>> {
    if !is_efi_boot() {
        return Err(Errno::EOPNOTSUPP);
    }
    let mut list = Vec::new();
    for de in std::fs::read_dir(efivar_path(".")).map_err(|e| errno_of(&e))? {
        let name = de.map_err(|e| errno_of(&e))?.file_name();
        list.extend(name.to_str().and_then(boot_option_id));
    }
    list.sort_unstable();
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_setup_needs_support() {
        match efi_reboot_to_firmware_supported() {
            Ok(()) => assert!(efi_get_reboot_to_firmware().is_ok()),
            Err(e) => assert_eq!(efi_get_reboot_to_firmware(), Err(e)),
        }
    }

    #[test]
    fn boot_option_survives_the_round_trip() {
        let uuid = Id128::from_bytes(0xc12a7328_f81f_11d2_ba4b_00a0c93ec93b_u128.to_be_bytes());
        let partition = EfiPartition {
            part: 1,
            start: 2048,
            size: 1 << 20,
            uuid,
        };
        let path = "/EFI/systemd/systemd-bootx64.efi";
        let b = build_boot_option("Linux Boot Manager", &partition, path).unwrap();
        // The size of the device path is right, and the UUID in the order of the firmware.
        assert_eq!(
            b.len(),
            6 + 19 * 2 + usize::from(u16::from_ne_bytes([b[4], b[5]]))
        );
        assert!(b.windows(4).any(|w| w == [0x28, 0x73, 0x2a, 0xc1]));

        let option = EfiBootOption {
            title: "Linux Boot Manager".to_owned(),
            partition: uuid,
            path: Some(path.to_owned()),
            active: true,
        };
        assert_eq!(parse_boot_option(&b), Ok(option.clone()));

        // What is cut off is not there, but no error.
        let short = parse_boot_option(&b[..6 + 19 * 2 + 10]).unwrap();
        assert_eq!((short.partition, short.path), (Id128::NULL, None));
        assert_eq!(parse_boot_option(&b[..10]), Err(Errno::EINVAL));
        assert_eq!(parse_boot_option(&b[..5]), Err(Errno::ENOENT));
    }

    #[test]
    fn names_of_boot_options() {
        let guid = "-8be4df61-93ca-11d2-aa0d-00e098032b8c";
        assert_eq!(boot_option_id(&format!("Boot0001{guid}")), Some(1));
        assert_eq!(boot_option_id(&format!("BootABCD{guid}")), Some(0xabcd));
        for bad in ["Bootabcd", "BootOrder", "Boot001", "Boot00010"] {
            assert_eq!(boot_option_id(&format!("{bad}{guid}")), None, "{bad}");
        }
        assert_eq!(
            boot_option_id("Boot0001-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f"),
            None
        );
    }
}
