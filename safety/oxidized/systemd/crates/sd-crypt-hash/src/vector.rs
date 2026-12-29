//! Four words of 32 bits at once, as yescrypt uses them: with SSE2, which every x86-64 has, or without.

pub trait Vector: Copy {
    fn from_words(words: [u32; 4]) -> Self;
    fn to_words(self) -> [u32; 4];
    /// The first two words.
    fn low(self) -> u64;
    fn xor(self, other: Self) -> Self;
    /// `self ^= (a + b).rotate_left(LEFT)`, where `RIGHT` is `32 - LEFT`.
    fn mix<const LEFT: i32, const RIGHT: i32>(self, a: Self, b: Self) -> Self;
    fn add(self, other: Self) -> Self;
    /// Every word moves up by one, two or three places.
    fn turn_1(self) -> Self;
    fn turn_2(self) -> Self;
    fn turn_3(self) -> Self;
    /// For each half: its low times its high word, plus the half of `a`, xor the half of `b`.
    fn multiply(self, a: Self, b: Self) -> Self;
}

/// Without any instructions for vectors.
#[cfg(any(test, not(target_arch = "x86_64")))]
#[derive(Clone, Copy)]
pub struct Portable([u32; 4]);

#[cfg(any(test, not(target_arch = "x86_64")))]
impl Portable {
    fn zip(self, other: Self, f: impl Fn(u32, u32) -> u32) -> Self {
        Self(std::array::from_fn(|i| f(self.0[i], other.0[i])))
    }

    fn halves(self) -> [u64; 2] {
        let [a, b, c, d] = self.0.map(u64::from);
        [b << 32 | a, d << 32 | c]
    }
}

#[cfg(any(test, not(target_arch = "x86_64")))]
impl Vector for Portable {
    #[inline(always)]
    fn from_words(words: [u32; 4]) -> Self {
        Self(words)
    }

    #[inline(always)]
    fn to_words(self) -> [u32; 4] {
        self.0
    }

    #[inline(always)]
    fn low(self) -> u64 {
        self.halves()[0]
    }

    #[inline(always)]
    fn xor(self, other: Self) -> Self {
        self.zip(other, |a, b| a ^ b)
    }

    #[inline(always)]
    fn mix<const LEFT: i32, const RIGHT: i32>(self, a: Self, b: Self) -> Self {
        let sum = a.add(b);
        self.zip(sum, |x, y| x ^ (y << LEFT | y >> RIGHT))
    }

    #[inline(always)]
    fn add(self, other: Self) -> Self {
        self.zip(other, u32::wrapping_add)
    }

    #[inline(always)]
    fn turn_1(self) -> Self {
        let [a, b, c, d] = self.0;
        Self([d, a, b, c])
    }

    #[inline(always)]
    fn turn_2(self) -> Self {
        let [a, b, c, d] = self.0;
        Self([c, d, a, b])
    }

    #[inline(always)]
    fn turn_3(self) -> Self {
        let [a, b, c, d] = self.0;
        Self([b, c, d, a])
    }

    #[inline(always)]
    fn multiply(self, a: Self, b: Self) -> Self {
        let (a, b) = (a.halves(), b.halves());
        let [low, high] = std::array::from_fn(|i| {
            let product = u64::from(self.0[2 * i]) * u64::from(self.0[2 * i + 1]);
            product.wrapping_add(a[i]) ^ b[i]
        });
        Self([
            low as u32,
            (low >> 32) as u32,
            high as u32,
            (high >> 32) as u32,
        ])
    }
}

#[cfg(not(target_arch = "x86_64"))]
pub type Native = Portable;

#[cfg(target_arch = "x86_64")]
pub type Native = sse2::Sse2;

#[cfg(target_arch = "x86_64")]
mod sse2 {
    use super::Vector;
    use std::arch::x86_64::*;

    #[derive(Clone, Copy)]
    pub struct Sse2(__m128i);

    macro_rules! sse2 {
        ($call:expr) => {
            // SAFETY: SSE2 is a part of x86-64, and the intrinsic has no other condition.
            unsafe { $call }
        };
    }

    impl Vector for Sse2 {
        #[inline(always)]
        fn from_words([a, b, c, d]: [u32; 4]) -> Self {
            let [a, b, c, d] = [a, b, c, d].map(u32::cast_signed);
            Self(sse2!(_mm_setr_epi32(a, b, c, d)))
        }

        #[inline(always)]
        fn to_words(self) -> [u32; 4] {
            let low = |x| {
                let x = sse2!(_mm_cvtsi128_si64(x)).cast_unsigned();
                [x as u32, (x >> 32) as u32]
            };
            let ([a, b], [c, d]) = (low(self.0), low(self.turn_2().0));
            [a, b, c, d]
        }

        #[inline(always)]
        fn low(self) -> u64 {
            sse2!(_mm_cvtsi128_si64(self.0)).cast_unsigned()
        }

        #[inline(always)]
        fn xor(self, other: Self) -> Self {
            Self(sse2!(_mm_xor_si128(self.0, other.0)))
        }

        #[inline(always)]
        fn mix<const LEFT: i32, const RIGHT: i32>(self, a: Self, b: Self) -> Self {
            let sum = a.add(b);
            let left = Self(sse2!(_mm_slli_epi32(sum.0, LEFT)));
            let right = Self(sse2!(_mm_srli_epi32(sum.0, RIGHT)));
            self.xor(left).xor(right)
        }

        #[inline(always)]
        fn add(self, other: Self) -> Self {
            Self(sse2!(_mm_add_epi32(self.0, other.0)))
        }

        #[inline(always)]
        fn turn_1(self) -> Self {
            Self(sse2!(_mm_shuffle_epi32(self.0, 0x93)))
        }

        #[inline(always)]
        fn turn_2(self) -> Self {
            Self(sse2!(_mm_shuffle_epi32(self.0, 0x4e)))
        }

        #[inline(always)]
        fn turn_3(self) -> Self {
            Self(sse2!(_mm_shuffle_epi32(self.0, 0x39)))
        }

        #[inline(always)]
        fn multiply(self, a: Self, b: Self) -> Self {
            let high = sse2!(_mm_shuffle_epi32(self.0, 0xb1));
            let product = sse2!(_mm_mul_epu32(high, self.0));
            Self(sse2!(_mm_add_epi64(product, a.0))).xor(b)
        }
    }
}
