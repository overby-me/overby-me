//! `src/generate.c` of libpwquality

use sd_basic::memory_util::Erased;
use sd_basic::random_util::crypto_random_bytes;

use crate::error::{Error, Result};
use crate::settings::Settings;

// So many that an index is a whole number of bits: 4, 5 and 6.
const VOWELS: &[u8; 16] = b"a4AeE3iIoO0uUyY@";
const CONSONANTS_1: &[u8; 32] = b"bcdfghjklmnpqrstvwxzBDGHJKLMNPRS";
const CONSONANTS_2: &[u8; 64] = b"bcdfghjklmnpqrstvwxzBCDFGHJKLMNPQRSTVWXZ1256789!#$%^&*()-+=[];.,";

const TRIES: usize = 3;

/// Random bits, the lowest of each byte first.
struct Bits {
    bytes: Erased,
    used: usize,
}

impl Bits {
    fn take(&mut self, bits: usize) -> usize {
        let value = (0..bits).fold(0, |value, i| {
            let at = self.used + i;
            value | (usize::from(self.bytes[at / 8]) >> (at % 8) & 1) << i
        });
        self.used += bits;
        value
    }
}

/// Syllables that somebody can remember: a consonant, a vowel, and mostly a second consonant in front.
fn syllables(entropy_bits: usize, bytes: Erased) -> String {
    let mut bits = Bits { bytes, used: 0 };
    let mut password = String::with_capacity(entropy_bits);
    let mut used = 0;
    while used < entropy_bits {
        // This bit chooses the kind of the syllable and does not count.
        if bits.take(1) == 1 {
            password.push(CONSONANTS_2[bits.take(6)].into());
            used += 6;
            if used > entropy_bits {
                break;
            }
        }
        password.push(VOWELS[bits.take(4)].into());
        used += 4;
        if used > entropy_bits {
            break;
        }
        password.push(CONSONANTS_1[bits.take(5)].into());
        used += 5;
    }
    password
}

impl Settings {
    /// `pwquality_generate()`: a password that is made of so many random bits and passes the checks.
    pub fn generate(&self, entropy_bits: usize) -> Result<String> {
        for _ in 0..TRIES {
            // Every syllable takes a bit more, and the last one may use more than is left.
            let mut bytes = Erased::from(vec![0; entropy_bits.div_ceil(4) + 4]);
            crypto_random_bytes(&mut bytes).map_err(|_e| Error::Rng)?;
            let password = syllables(entropy_bits, bytes);
            if self.check(password.as_bytes(), None, None).is_ok() {
                return Ok(password);
            }
        }
        Err(Error::GenerationFailed)
    }
}

#[cfg(test)]
#[path = "tests/generate.rs"]
mod tests;
