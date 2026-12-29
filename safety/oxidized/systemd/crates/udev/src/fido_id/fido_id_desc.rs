// SPDX-License-Identifier: LGPL-2.1-or-later

//! `src/udev/fido_id/fido_id_desc.c`

use sd_basic::{Errno, Result};

const HID_RPTDESC_FIRST_BYTE_LONG_ITEM: u8 = 0xfe;
const HID_RPTDESC_TYPE_GLOBAL: u8 = 0x1;
const HID_RPTDESC_TYPE_LOCAL: u8 = 0x2;
const HID_RPTDESC_TAG_USAGE_PAGE: u8 = 0x0;
const HID_RPTDESC_TAG_USAGE: u8 = 0x0;

/// HID usage for FIDO CTAP1 ("U2F") and CTAP2 security tokens.
/// <https://fidoalliance.org/specs/fido-u2f-v1.0-ps-20141009/fido-u2f-u2f_hid.h-v1.0-ps-20141009.txt>
/// <https://fidoalliance.org/specs/fido-v2.0-ps-20190130/fido-client-to-authenticator-protocol-v2.0-ps-20190130.html#usb-discovery>
/// <https://www.usb.org/sites/default/files/hutrr48.pdf>
const FIDO_FULL_USAGE_CTAPHID: u32 = 0xf1d00001;

/// Parses a HID report descriptor, see <https://www.usb.org/sites/default/files/documents/hid1_11.pdf> section 6.2.2,
/// and returns whether the usage it declares is that of a FIDO security token.
pub fn is_fido_security_token_desc(desc: &[u8]) -> Result<bool> {
    let mut usage = 0;
    let mut pos = 0;
    while let Some(&first) = desc.get(pos) {
        if first == HID_RPTDESC_FIRST_BYTE_LONG_ITEM {
            // The spec defines no long items. The header has the length of the data and the actual tag.
            pos += usize::from(*desc.get(pos + 1).ok_or(Errno::EINVAL)?) + 3;
            continue;
        }

        // The first byte of a short item encodes tag, type and size.
        let (tag, type_) = (first >> 4, first >> 2 & 0x3);
        let size = [0, 1, 2, 4][usize::from(first & 0x3)];
        pos += 1;
        let data = desc.get(pos..pos + size).ok_or(Errno::EINVAL)?;
        let value = data.iter().rev().fold(0, |v, b| v << 8 | u32::from(*b));
        pos += size;

        if type_ == HID_RPTDESC_TYPE_GLOBAL && tag == HID_RPTDESC_TAG_USAGE_PAGE {
            if size > 2 {
                return Err(Errno::EINVAL);
            }
            // The upper 16 bits of the usages that follow.
            usage = value << 16;
        }
        if type_ == HID_RPTDESC_TYPE_LOCAL && tag == HID_RPTDESC_TAG_USAGE {
            usage = if size == 4 {
                value
            } else {
                usage & 0xffff0000 | value
            };
            if usage == FIDO_FULL_USAGE_CTAPHID {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// `src/udev/fido_id/test-fido-id-desc.c`
#[cfg(test)]
mod tests {
    use super::*;

    const KEYBOARD: [u8; 71] = [
        0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25,
        0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x05,
        0x75, 0x01, 0x05, 0x08, 0x19, 0x01, 0x29, 0x05, 0x91, 0x02, 0x95, 0x01, 0x75, 0x03, 0x91,
        0x01, 0x95, 0x06, 0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65,
        0x81, 0x00, 0x09, 0x03, 0x75, 0x08, 0x95, 0x08, 0xb1, 0x02, 0xc0,
    ];

    /// The descriptor of a token, with this usage page and usage.
    fn token(page: u16, usage: u8) -> Vec<u8> {
        let [low, high] = page.to_le_bytes();
        [
            &[0x06, low, high, 0x09, usage][..],
            &[
                0xa1, 0x01, 0x09, 0x20, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x40, 0x81,
                0x02, 0x09,
            ],
            &[
                0x21, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x40, 0x91, 0x02, 0xc0,
            ],
        ]
        .concat()
    }

    /// Upstream's fuzz-fido-id-desc.c.
    #[test]
    #[ignore = "needs $FUZZ_CORPUS"]
    fn fuzz_fido_id_desc() {
        const HID_MAX_DESCRIPTOR_SIZE: usize = 4096;
        fuzz_harness::Target::new("fuzz-fido-id-desc")
            .max_len(HID_MAX_DESCRIPTOR_SIZE)
            .run(|data| {
                let _ = is_fido_security_token_desc(data);
            });
    }

    #[test]
    fn is_fido_security_token_desc_fido() {
        assert_eq!(is_fido_security_token_desc(&token(0xf1d0, 0x01)), Ok(true));
        assert_eq!(
            is_fido_security_token_desc(&[&KEYBOARD, &token(0xf1d0, 0x01)[..]].concat()),
            Ok(true)
        );
    }

    #[test]
    fn is_fido_security_token_desc_non_fido() {
        assert_eq!(is_fido_security_token_desc(&token(0xf0d0, 0x01)), Ok(false));
        assert_eq!(is_fido_security_token_desc(&token(0xf1d0, 0x02)), Ok(false));
        assert_eq!(is_fido_security_token_desc(&KEYBOARD), Ok(false));
        // A long item may claim to have more data than there is.
        assert_eq!(is_fido_security_token_desc(&[0xfe, 0xff]), Ok(false));
    }

    #[test]
    fn is_fido_security_token_desc_invalid() {
        for desc in [
            // Size coded on 1 byte, but no byte given
            &[0x01][..],
            // Size coded on 2 bytes, but only 1 byte given
            &[0x02, 0x01],
            // Size coded on 4 bytes, but only 3 bytes given
            &[0x03, 0x01, 0x02, 0x03],
            // Long item without a size byte
            &[0xfe],
            // Usage pages are coded on at most 2 bytes
            &[0x07, 0x01, 0x02, 0x03, 0x04],
        ] {
            assert_eq!(
                is_fido_security_token_desc(desc),
                Err(Errno::EINVAL),
                "{desc:x?}"
            );
        }
    }
}
