//! `src/boot/efi-firmware.c`: firmware for the machine in the section .efifw of a unified kernel image.
//!
//! It begins with four little-endian numbers: a magic one, the size of the header with everything that later versions may add, that of the
//! name with its NUL, and that of the firmware. The name follows behind the header, and the firmware behind that.

use crate::efi::*;
use crate::memory_util::is_aligned;

pub const FWHEADERMAGIC: u32 = 0xfeeddead;
const HEADER_SIZE: usize = 16;

/// The name and the firmware.
fn efifw_validate_header(blob: &[u8]) -> Option<(&[u8], &[u8])> {
    if !is_aligned(blob, 8) {
        return None;
    }
    let field = |i: usize| {
        let bytes = blob.get(i * 4..)?.first_chunk()?;
        usize::try_from(u32::from_le_bytes(*bytes)).ok()
    };
    let (magic, header_len, fwid_len, payload_len) = (field(0)?, field(1)?, field(2)?, field(3)?);
    if magic != FWHEADERMAGIC as usize || header_len < HEADER_SIZE {
        return None;
    }
    let payload = header_len.checked_add(fwid_len)?;
    let end = payload.checked_add(payload_len)?;
    let fwid = blob.get(..end)?.get(header_len..payload)?;
    // The only NUL is the last byte.
    let nul = fwid.iter().position(|b| *b == 0)?;
    (nul + 1 == fwid.len()).then(|| (&fwid[..nul], &blob[payload..end]))
}

/// `EFI_NOT_FOUND` if it is for another device, `EFI_INVALID_PARAMETER` if it is bad.
pub fn efi_firmware_match_by_fwid(blob: &[u8], fwid: &[u8]) -> Result {
    let (blob_fwid, _) = efifw_validate_header(blob).ok_or(EFI_INVALID_PARAMETER)?;
    if blob_fwid == fwid {
        Ok(())
    } else {
        Err(EFI_NOT_FOUND)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(align(8))]
    struct Aligned([u8; 32]);

    #[test]
    fn fwid() {
        let mut blob = Aligned([0; 32]);
        for (i, n) in [FWHEADERMAGIC, 16, 4, 8].iter().enumerate() {
            blob.0[i * 4..][..4].copy_from_slice(&n.to_le_bytes());
        }
        blob.0[16..20].copy_from_slice(b"abc\0");
        assert_eq!(efi_firmware_match_by_fwid(&blob.0, b"abc"), Ok(()));
        assert_eq!(efi_firmware_match_by_fwid(&blob.0[..28], b"abc"), Ok(()));
        assert_eq!(
            efi_firmware_match_by_fwid(&blob.0, b"ab"),
            Err(EFI_NOT_FOUND)
        );
        let bad = Err(EFI_INVALID_PARAMETER);
        // Too short, and not aligned
        assert_eq!(efi_firmware_match_by_fwid(&blob.0[..27], b"abc"), bad);
        assert_eq!(efi_firmware_match_by_fwid(&blob.0[..15], b"abc"), bad);
        assert_eq!(efi_firmware_match_by_fwid(&blob.0[1..], b"abc"), bad);
        // A NUL that is not at the end, and none
        for name in [b"a\0c\0", b"abcd"] {
            blob.0[16..20].copy_from_slice(name);
            assert_eq!(efi_firmware_match_by_fwid(&blob.0, b"a"), bad);
        }
        blob.0[16..20].copy_from_slice(b"abc\0");
        // Sizes that do not fit
        for i in 1..4 {
            for n in [0u32, u32::MAX, 0x7fff_fff0] {
                let saved = blob.0;
                blob.0[i * 4..][..4].copy_from_slice(&n.to_le_bytes());
                let ok = i == 3 && n == 0;
                assert_eq!(efi_firmware_match_by_fwid(&blob.0, b"abc").is_ok(), ok);
                blob.0 = saved;
            }
        }
    }
}
