//! `src/fundamental/edid.c`: what a monitor tells about itself.

use crate::{Errno, Result};

/// The beginning of the structure, version 1.4.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdidHeader {
    /// Three letters, of five bits each.
    pub manufacturer_id: u16,
    pub manufacturer_product_code: u16,
    pub serial_number: u32,
    pub week_of_manufacture: u8,
    pub year_of_manufacture: u8,
    pub edid_version: u8,
    pub edid_revision: u8,
}

const EDID_FIXED_HEADER_PATTERN: [u8; 8] = [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0];

pub fn edid_parse_blob(blob: &[u8]) -> Result<EdidHeader> {
    // The specification has it that there are at least 128 bytes.
    if blob.len() < 128 || !blob.starts_with(&EDID_FIXED_HEADER_PATTERN) {
        return Err(Errno::EINVAL);
    }
    Ok(EdidHeader {
        manufacturer_id: u16::from_be_bytes([blob[8], blob[9]]),
        manufacturer_product_code: u16::from_le_bytes([blob[10], blob[11]]),
        serial_number: u32::from_le_bytes([blob[12], blob[13], blob[14], blob[15]]),
        week_of_manufacture: blob[16],
        year_of_manufacture: blob[17],
        edid_version: blob[18],
        edid_revision: blob[19],
    })
}

/// The manufacturer and the number of the product, for example "BOE095f".
pub fn edid_get_panel_id(header: &EdidHeader) -> Result<String> {
    let mut id = String::new();
    for i in (0..3).rev() {
        let letter = (header.manufacturer_id >> (5 * i) & 0b11111) as u8;
        if letter > 0b11010 {
            return Err(Errno::EINVAL);
        }
        id.push(char::from(letter + b'A' - 1));
    }
    Ok(format!("{id}{:04x}", header.manufacturer_product_code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_id() {
        let mut blob = vec![0; 128];
        blob[..8].copy_from_slice(&EDID_FIXED_HEADER_PATTERN);
        blob[8..16].copy_from_slice(&[0x09, 0xe5, 0x5f, 0x09, 1, 0, 0, 0]);
        blob[18] = 1;
        blob[19] = 4;
        let header = edid_parse_blob(&blob).unwrap();
        assert_eq!((header.serial_number, header.edid_revision), (1, 4));
        assert_eq!(edid_get_panel_id(&header).unwrap(), "BOE095f");

        assert_eq!(edid_parse_blob(&blob[..127]), Err(Errno::EINVAL));
        blob[8] = 0x7f;
        let header = edid_parse_blob(&blob).unwrap();
        assert_eq!(edid_get_panel_id(&header), Err(Errno::EINVAL));
        blob[7] = 1;
        assert_eq!(edid_parse_blob(&blob), Err(Errno::EINVAL));
    }
}
