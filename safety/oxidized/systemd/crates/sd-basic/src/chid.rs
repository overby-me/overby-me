// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2019, Linaro. All rights reserved.
// Copyright (c) 2024 Nikita Travkin <nikita@trvn.ru>

//! `src/fundamental/chid.c`: computer hardware IDs, hashes of what the firmware says about the machine. fwupd calls them
//! HWIDs, see <https://github.com/fwupd/fwupd/blob/main/docs/hwids.md>.

use crate::sha1::Sha1;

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

impl ChidSmbiosField {
    pub const ALL: [Self; 12] = [
        F::Manufacturer,
        F::Family,
        F::ProductName,
        F::ProductSku,
        F::BaseboardManufacturer,
        F::BaseboardProduct,
        F::BiosVendor,
        F::BiosVersion,
        F::BiosMajor,
        F::BiosMinor,
        F::EnclosureType,
        F::EdidPanel,
    ];
}

/// In UTF-16. None if the firmware does not say.
pub type ChidSmbiosFields = [Option<Vec<u16>>; ChidSmbiosField::ALL.len()];

pub const CHID_TYPES_MAX: usize = 18;
/// Those from here on are ours alone, and may change or get another number at any time.
pub const EXTRA_CHID_BASE: usize = 15;

const fn mask(fields: &[ChidSmbiosField]) -> u32 {
    let (mut m, mut i) = (0, 0);
    while i < fields.len() {
        m |= 1 << fields[i] as u32;
        i += 1;
    }
    m
}

/// Which fields each type covers, as bits.
pub const CHID_SMBIOS_TABLE: [u32; CHID_TYPES_MAX] = [
    mask(&[
        F::Manufacturer,
        F::Family,
        F::ProductName,
        F::ProductSku,
        F::BiosVendor,
        F::BiosVersion,
        F::BiosMajor,
        F::BiosMinor,
    ]),
    mask(&[
        F::Manufacturer,
        F::Family,
        F::ProductName,
        F::BiosVendor,
        F::BiosVersion,
        F::BiosMajor,
        F::BiosMinor,
    ]),
    mask(&[
        F::Manufacturer,
        F::ProductName,
        F::BiosVendor,
        F::BiosVersion,
        F::BiosMajor,
        F::BiosMinor,
    ]),
    mask(&[
        F::Manufacturer,
        F::Family,
        F::ProductName,
        F::ProductSku,
        F::BaseboardManufacturer,
        F::BaseboardProduct,
    ]),
    mask(&[F::Manufacturer, F::Family, F::ProductName, F::ProductSku]),
    mask(&[F::Manufacturer, F::Family, F::ProductName]),
    mask(&[
        F::Manufacturer,
        F::ProductSku,
        F::BaseboardManufacturer,
        F::BaseboardProduct,
    ]),
    mask(&[F::Manufacturer, F::ProductSku]),
    mask(&[
        F::Manufacturer,
        F::ProductName,
        F::BaseboardManufacturer,
        F::BaseboardProduct,
    ]),
    mask(&[F::Manufacturer, F::ProductName]),
    mask(&[
        F::Manufacturer,
        F::Family,
        F::BaseboardManufacturer,
        F::BaseboardProduct,
    ]),
    mask(&[F::Manufacturer, F::Family]),
    mask(&[F::Manufacturer, F::EnclosureType]),
    mask(&[
        F::Manufacturer,
        F::BaseboardManufacturer,
        F::BaseboardProduct,
    ]),
    mask(&[F::Manufacturer]),
    mask(&[F::Manufacturer, F::Family, F::ProductName, F::EdidPanel]),
    mask(&[F::Manufacturer, F::Family, F::EdidPanel]),
    mask(&[F::Manufacturer, F::ProductSku, F::EdidPanel]),
];

/// `None` if one of the fields is missing.
fn get_chid(smbios_fields: &ChidSmbiosFields, mask: u32) -> Option<[u8; 16]> {
    let mut ctx = Sha1::new();
    // The namespace, in big-endian.
    ctx.process_bytes([
        0x70, 0xff, 0xd8, 0x12, 0x4c, 0x7f, 0x4c, 0x7d, 0, 0, 0, 0, 0, 0, 0, 0,
    ]);
    for (i, field) in smbios_fields.iter().enumerate() {
        if mask & (1 << i) == 0 {
            continue;
        }
        let field = field.as_ref()?;
        if i > 0 {
            ctx.process_bytes(b"&\0");
        }
        for unit in field.iter().take_while(|u| **u != 0) {
            ctx.process_bytes(unit.to_le_bytes());
        }
    }

    let mut id = [0; 16];
    id.copy_from_slice(&ctx.finish()[..16]);
    // Version and variant, RFC 4122 section 4.1.3.
    id[6] = id[6] & 0x0f | 0x50;
    id[8] = id[8] & 0x3f | 0x80;
    Some(crate::efi_api::efi_id128_to_guid(
        crate::id128::Id128::from_bytes(id),
    ))
}

/// The IDs as EFI GUIDs, which are zero if the firmware does not say enough.
pub fn chid_calculate(smbios_fields: &ChidSmbiosFields) -> [[u8; 16]; CHID_TYPES_MAX] {
    CHID_SMBIOS_TABLE.map(|mask| get_chid(smbios_fields, mask).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::efi_api::efi_guid_to_id128;
    use crate::utf8::utf8_to_utf16;

    /// The output of `fwupdtool hwids` for the same machine.
    #[test]
    fn chid() {
        let fields = ChidSmbiosField::ALL.map(|f| {
            let s = match f {
                F::Manufacturer | F::BaseboardManufacturer => "Micro-Star International Co., Ltd.",
                F::ProductName => "MS-7D70",
                F::ProductSku | F::Family => "To be filled by O.E.M.",
                F::BaseboardProduct => "MPG X670E CARBON WIFI (MS-7D70)",
                F::EnclosureType => "3",
                _ => return None,
            };
            Some(utf8_to_utf16(s))
        });
        let expected = [
            "00000000000000000000000000000000",
            "00000000000000000000000000000000",
            "00000000000000000000000000000000",
            "01e09b32de0556cab9d19486ad5f381d",
            "cad87a111813507b9aab9a5f457b649c",
            "377c823d60d155b0967876cd2af9d086",
            "28ac9cf25bde59f7aebe4b3d008090fe",
            "e821e0e2e11a5e94bf5dffe53c5e5048",
            "1c092f1ddc7b564f8a3d128d7292fab8",
            "c12c1f4a332d5d72aa367a3d413b479a",
            "28ac9cf25bde59f7aebe4b3d008090fe",
            "e821e0e2e11a5e94bf5dffe53c5e5048",
            "bdd76d3e147f58a9a0b242136454ed07",
            "b2e58e8bfb105cd08fb05bd931f1871a",
            "50af5797a2f258b19a1a453bcbb2e025",
            "00000000000000000000000000000000",
            "00000000000000000000000000000000",
            "00000000000000000000000000000000",
        ];
        for (i, (chid, expected)) in chid_calculate(&fields).iter().zip(expected).enumerate() {
            assert_eq!(efi_guid_to_id128(*chid).to_string(), expected, "type {i}");
        }
    }
}
