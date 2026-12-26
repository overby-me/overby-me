//! `src/shared/securebits-util.c`

use crate::extract_word::{ExtractFlags, extract_first_word};

/// The bits by number, named, in the order in which they are printed.
const SECURE_BITS: [(u32, &str); 12] = [
    (4, "keep-caps"),
    (5, "keep-caps-locked"),
    (2, "no-setuid-fixup"),
    (3, "no-setuid-fixup-locked"),
    (0, "noroot"),
    (1, "noroot-locked"),
    (6, "no-cap-ambient-raise"),
    (7, "no-cap-ambient-raise-locked"),
    (8, "exec-restrict-file"),
    (9, "exec-restrict-file-locked"),
    (10, "exec-deny-interactive"),
    (11, "exec-deny-interactive-locked"),
];

pub fn secure_bits_is_valid(bits: i32) -> bool {
    bits & !((1 << SECURE_BITS.len()) - 1) == 0
}

pub fn secure_bits_to_strv(bits: i32) -> Vec<&'static str> {
    SECURE_BITS
        .iter()
        .filter(|(bit, _)| bits & (1 << bit) != 0)
        .map(|(_, name)| *name)
        .collect()
}

/// `secure_bits_to_string_alloc()`
pub fn secure_bits_to_string(bits: i32) -> String {
    secure_bits_to_strv(bits).join(" ")
}

/// Unknown names are skipped, and it ends at the first syntax error.
pub fn secure_bits_from_string(s: &str) -> i32 {
    let mut bits = 0;
    let mut p = Some(s);
    while let Ok(Some(word)) = extract_first_word(&mut p, None, ExtractFlags::UNQUOTE) {
        if let Some((bit, _)) = SECURE_BITS.iter().find(|(_, name)| *name == word) {
            bits |= 1 << bit;
        }
    }
    bits
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `test_config_parse_exec_secure_bits()`, `test-secure-bits.c`
    #[test]
    fn known_words_are_picked_out() {
        const KEEP_CAPS: i32 = 1 << 4;
        const NOROOT: i32 = 1 << 0;
        const NOROOT_LOCKED: i32 = 1 << 1;
        assert_eq!(
            secure_bits_from_string("keep-caps keep-caps-locked "),
            KEEP_CAPS | 1 << 5
        );
        assert_eq!(secure_bits_from_string("keep-caps"), KEEP_CAPS);
        assert_eq!(secure_bits_from_string("keep-caps   foo bar"), KEEP_CAPS);
        assert_eq!(secure_bits_from_string("noroot,noroot-locked"), 0);
        assert_eq!(
            secure_bits_from_string("noroot noroot-locked"),
            NOROOT | NOROOT_LOCKED
        );
        assert_eq!(secure_bits_from_string("foo bar baz noroot"), NOROOT);
        assert_eq!(secure_bits_from_string(""), 0);
        for bits in 0..1 << 12 {
            assert_eq!(secure_bits_from_string(&secure_bits_to_string(bits)), bits);
        }
    }
}
