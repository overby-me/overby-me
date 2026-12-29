//! `src/fundamental/edid.c` and `src/boot/edid.c`: what the screen says about itself.

use crate::efi::*;
use crate::efi_string::CString16;
use crate::firmware::locate_protocol;
use crate::proto::edid_discovered::EFI_EDID_DISCOVERED_PROTOCOL;

/// The first fields, as far as they are needed.
pub struct EdidHeader {
    /// Three letters, of five bits each.
    pub manufacturer_id: u16,
    pub manufacturer_product_code: u16,
}

pub fn edid_parse_blob(blob: &[u8]) -> Option<EdidHeader> {
    // The specification has it that there are at least 128 bytes.
    if blob.len() < 128 || !blob.starts_with(b"\x00\xff\xff\xff\xff\xff\xff\x00") {
        return None;
    }
    Some(EdidHeader {
        manufacturer_id: u16::from_be_bytes([blob[8], blob[9]]),
        manufacturer_product_code: u16::from_le_bytes([blob[10], blob[11]]),
    })
}

/// The manufacturer and the number of the product, for example "BOE095f".
pub fn edid_get_panel_id(header: &EdidHeader) -> Option<CString16> {
    let mut id = [0u16; 3];
    for (i, letter) in id.iter_mut().rev().enumerate() {
        let n = header.manufacturer_id >> (5 * i) & 0b11111;
        if n > 26 {
            return None;
        }
        *letter = n + u16::from(b'A') - 1;
    }
    Some(concat16!(
        id[..],
        format_args!("{:04x}", header.manufacturer_product_code)
    ))
}

pub fn edid_get_discovered_panel_id() -> Result<CString16> {
    let edid = locate_protocol::<EFI_EDID_DISCOVERED_PROTOCOL>()?;
    if edid.Edid.is_null() || edid.SizeOfEdid == 0 {
        return Err(EFI_UNSUPPORTED);
    }
    // SAFETY: the firmware says that it is this long.
    let blob = unsafe { core::slice::from_raw_parts(edid.Edid, edid.SizeOfEdid as usize) };
    let header = edid_parse_blob(blob).ok_or(EFI_INCOMPATIBLE_VERSION)?;
    edid_get_panel_id(&header).ok_or(EFI_INVALID_PARAMETER)
}
