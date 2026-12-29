//! `src/fundamental/chid.c` and `src/boot/chid.c`: hardware IDs, hashes of what the firmware says about the machine. fwupd calls them HWIDs,
//! see <https://github.com/fwupd/fwupd/blob/main/docs/hwids.md>.
//!
//! The section .hwids of an image has a list of devices with their IDs, and what to use for each: a device tree or a firmware.

use crate::edid::edid_get_discovered_panel_id;
use crate::efi::*;
use crate::efi_string::{CString16, cut, xstr8_to_16};
use crate::sha1::Sha1;
use crate::smbios::{RawSmbiosInfo, smbios_raw_info_populate};

/// What goes into the hashes, in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChidSmbiosField {
    Manufacturer,
    Family,
    ProductName,
    ProductSku,
    BaseboardManufacturer,
    BaseboardProduct,
    BiosVendor,
    BiosVersion,
    BiosMajor,
    BiosMinor,
    EnclosureType,
    EdidPanel,
}

use ChidSmbiosField as F;

/// None if the firmware does not say.
pub type ChidSmbiosFields = [Option<CString16>; F::EdidPanel as usize + 1];

pub const CHID_TYPES_MAX: usize = 18;
/// Those from here on are ours alone, and may change or get another number at any time.
pub const EXTRA_CHID_BASE: usize = 15;

/// Which fields each type covers.
const CHID_SMBIOS_TABLE: [&[ChidSmbiosField]; CHID_TYPES_MAX] = [
    &[
        F::Manufacturer,
        F::Family,
        F::ProductName,
        F::ProductSku,
        F::BiosVendor,
        F::BiosVersion,
        F::BiosMajor,
        F::BiosMinor,
    ],
    &[
        F::Manufacturer,
        F::Family,
        F::ProductName,
        F::BiosVendor,
        F::BiosVersion,
        F::BiosMajor,
        F::BiosMinor,
    ],
    &[
        F::Manufacturer,
        F::ProductName,
        F::BiosVendor,
        F::BiosVersion,
        F::BiosMajor,
        F::BiosMinor,
    ],
    &[
        F::Manufacturer,
        F::Family,
        F::ProductName,
        F::ProductSku,
        F::BaseboardManufacturer,
        F::BaseboardProduct,
    ],
    &[F::Manufacturer, F::Family, F::ProductName, F::ProductSku],
    &[F::Manufacturer, F::Family, F::ProductName],
    &[
        F::Manufacturer,
        F::ProductSku,
        F::BaseboardManufacturer,
        F::BaseboardProduct,
    ],
    &[F::Manufacturer, F::ProductSku],
    &[
        F::Manufacturer,
        F::ProductName,
        F::BaseboardManufacturer,
        F::BaseboardProduct,
    ],
    &[F::Manufacturer, F::ProductName],
    &[
        F::Manufacturer,
        F::Family,
        F::BaseboardManufacturer,
        F::BaseboardProduct,
    ],
    &[F::Manufacturer, F::Family],
    &[F::Manufacturer, F::EnclosureType],
    &[
        F::Manufacturer,
        F::BaseboardManufacturer,
        F::BaseboardProduct,
    ],
    &[F::Manufacturer],
    &[F::Manufacturer, F::Family, F::ProductName, F::EdidPanel],
    &[F::Manufacturer, F::Family, F::EdidPanel],
    &[F::Manufacturer, F::ProductSku, F::EdidPanel],
];

/// None if one of the fields is missing.
fn get_chid(smbios_fields: &ChidSmbiosFields, fields: &[ChidSmbiosField]) -> Option<EFI_GUID> {
    let mut ctx = Sha1::new();
    // The namespace, in big-endian.
    ctx.process_bytes(&[
        0x70, 0xff, 0xd8, 0x12, 0x4c, 0x7f, 0x4c, 0x7d, 0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    for field in fields {
        let value = smbios_fields[*field as usize].as_ref()?;
        if *field != F::Manufacturer {
            ctx.process_bytes(b"&\0");
        }
        for unit in value.iter() {
            ctx.process_bytes(&unit.to_le_bytes());
        }
    }
    let [a0, a1, a2, a3, b0, b1, c0, c1, d @ ..]: [u8; 16] = *ctx.finish().first_chunk()?;
    // Version and variant, RFC 4122 section 4.1.3.
    let mut chid = EFI_GUID::new(
        u32::from_be_bytes([a0, a1, a2, a3]),
        u16::from_be_bytes([b0, b1]),
        u16::from_be_bytes([c0, c1]) & 0x0fff | 5 << 12,
        d,
    );
    chid.Data4[0] = chid.Data4[0] & 0x3f | 0x80;
    Some(chid)
}

/// They are zero if the firmware does not say enough.
pub fn chid_calculate(smbios_fields: &ChidSmbiosFields) -> [EFI_GUID; CHID_TYPES_MAX] {
    CHID_SMBIOS_TABLE.map(|fields| get_chid(smbios_fields, fields).unwrap_or_default())
}

/// Without spaces around it and zeros in front of it, see fwupd/libfwupdplugin/fu-hwids-smbios.c. Empty if the firmware does not say.
fn smbios_to_hashable_string(s: Option<&[u8]>) -> CString16 {
    let mut s = cut(s.unwrap_or_default());
    while let [b' ', rest @ ..] = s {
        s = rest;
    }
    while let [b'0', rest @ ..] = s {
        s = rest;
    }
    while let [rest @ .., b' '] = s {
        s = rest;
    }
    xstr8_to_16(s)
}

fn populate_board_chids(
    raw: &RawSmbiosInfo<'_>,
    panel: Option<CString16>,
) -> [EFI_GUID; CHID_TYPES_MAX] {
    let mut fields = ChidSmbiosFields::default();
    for (field, value) in [
        (F::Manufacturer, raw.manufacturer),
        (F::ProductName, raw.product_name),
        (F::ProductSku, raw.product_sku),
        (F::Family, raw.family),
        (F::BaseboardProduct, raw.baseboard_product),
        (F::BaseboardManufacturer, raw.baseboard_manufacturer),
    ] {
        fields[field as usize] = Some(smbios_to_hashable_string(value));
    }
    fields[F::EdidPanel as usize] = panel;
    chid_calculate(&fields)
}

pub const DEVICE_TYPE_DEVICETREE: u32 = 1;
pub const DEVICE_TYPE_UEFI_FW: u32 = 2;

const DEVICE_SIZE: usize = 28;

/// One entry of .hwids: the type in the highest four bits with the size in the others, the ID, and two offsets of strings in the section. 0 is
/// no string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device {
    pub kind: u32,
    pub chid: EFI_GUID,
    pub name_offset: u32,
    /// What a device tree is compatible with, or the name of a firmware.
    pub second_offset: u32,
}

impl Device {
    /// None for the end of the list.
    pub(crate) fn parse(entry: &[u8; DEVICE_SIZE]) -> Option<Self> {
        let field = |at: usize| {
            u32::from_le_bytes([entry[at], entry[at + 1], entry[at + 2], entry[at + 3]])
        };
        Some(Self {
            kind: Some(field(0)).filter(|d| *d != 0)? >> 28,
            chid: EFI_GUID::from_bytes(entry[4..].first_chunk()?),
            name_offset: field(20),
            second_offset: field(24),
        })
    }
}

fn string_at(hwids: &[u8], offset: u32) -> Option<&[u8]> {
    if offset == 0 {
        return None;
    }
    let s = hwids.get(offset as usize..)?;
    Some(&s[..s.iter().position(|b| *b == 0)?])
}

pub fn device_get_name<'a>(hwids: &'a [u8], device: &Device) -> Option<&'a [u8]> {
    string_at(hwids, device.name_offset)
}

pub fn device_get_compatible<'a>(hwids: &'a [u8], device: &Device) -> Option<&'a [u8]> {
    string_at(hwids, device.second_offset).filter(|_| device.kind == DEVICE_TYPE_DEVICETREE)
}

pub fn device_get_fwid<'a>(hwids: &'a [u8], device: &Device) -> Option<&'a [u8]> {
    string_at(hwids, device.second_offset).filter(|_| device.kind == DEVICE_TYPE_UEFI_FW)
}

/// The entry of a section .hwids for this machine that has the most specific ID.
pub fn chid_match(hwids: &[u8], match_type: u32) -> Result<Device> {
    chid_match_board(
        hwids,
        match_type,
        &smbios_raw_info_populate(),
        edid_get_discovered_panel_id().ok(),
    )
}

pub(crate) fn chid_match_board(
    hwids: &[u8],
    match_type: u32,
    raw: &RawSmbiosInfo<'_>,
    panel: Option<CString16>,
) -> Result<Device> {
    /// From the most specific to the least.
    const PRIORITY: [usize; 12] = [
        EXTRA_CHID_BASE + 2,
        EXTRA_CHID_BASE + 1,
        EXTRA_CHID_BASE,
        3,
        6,
        8,
        10,
        4,
        5,
        7,
        9,
        11,
    ];
    let chids = populate_board_chids(raw, panel);

    let mut devices = alloc::vec::Vec::new();
    // Like upstream: an entry that ends with the section does not count.
    let mut entries = hwids.as_chunks::<DEVICE_SIZE>().0;
    if hwids.len().is_multiple_of(DEVICE_SIZE) {
        entries = entries.split_last().map_or(&[], |(_, rest)| rest);
    }
    for device in entries.iter().map_while(Device::parse) {
        if ![DEVICE_TYPE_UEFI_FW, DEVICE_TYPE_DEVICETREE].contains(&device.kind) {
            return Err(EFI_UNSUPPORTED);
        }
        let good =
            |offset: u32| offset == 0 && !hwids.is_empty() || string_at(hwids, offset).is_some();
        if !good(device.second_offset) || !good(device.name_offset) {
            return Err(EFI_INVALID_PARAMETER);
        }
        devices.push(device);
    }
    PRIORITY
        .iter()
        .find_map(|p| {
            devices
                .iter()
                .find(|d| d.kind == match_type && d.chid == chids[*p])
        })
        .copied()
        .ok_or(EFI_NOT_FOUND)
}

#[cfg(test)]
#[path = "tests/chid.rs"]
pub(crate) mod tests;
