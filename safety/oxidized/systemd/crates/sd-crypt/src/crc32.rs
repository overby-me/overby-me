//! CRC-32 as in zlib, with which BitLocker and TrueCrypt find damaged headers.

/// `state` is all ones at the beginning, and the result is its complement.
pub fn update(mut state: u32, data: &[u8]) -> u32 {
    for b in data {
        state ^= u32::from(*b);
        for _ in 0..8 {
            state = state >> 1 ^ 0xEDB8_8320 & (state & 1).wrapping_neg();
        }
    }
    state
}

pub fn crc32(data: &[u8]) -> u32 {
    !update(!0, data)
}

#[cfg(test)]
mod tests {
    #[test]
    fn known() {
        assert_eq!(super::crc32(b""), 0);
        assert_eq!(super::crc32(b"123456789"), 0xCBF4_3926);
    }
}
