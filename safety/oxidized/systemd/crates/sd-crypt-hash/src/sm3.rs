//! The digest SM3 of GB/T 32905-2016, after `lib/alg-sm3.c` of libxcrypt.

use crate::hash::{Blocks, Compress, Hash};

pub struct Rounds;

impl Compress for Rounds {
    const START: [u32; 8] = [
        0x7380166f, 0x4914b2b9, 0x172442d7, 0xda8a0600, 0xa96f30bc, 0x163138aa, 0xe38dee4d,
        0xb0fb0e4e,
    ];

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut words = [0; 68];
        for (word, bytes) in words.iter_mut().zip(block.as_chunks().0) {
            *word = u32::from_be_bytes(*bytes);
        }
        for i in 16..words.len() {
            let x = words[i - 16] ^ words[i - 9] ^ words[i - 3].rotate_left(15);
            words[i] = x
                ^ x.rotate_left(15)
                ^ x.rotate_left(23)
                ^ words[i - 13].rotate_left(7)
                ^ words[i - 6];
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let (ff, gg, t) = if i < 16 {
                (a ^ b ^ c, e ^ f ^ g, 0x79cc4519u32)
            } else {
                ((a & b) | ((a | b) & c), g ^ (e & (f ^ g)), 0x7a879d8a)
            };
            let a12 = a.rotate_left(12);
            let ss1 = a12
                .wrapping_add(e)
                .wrapping_add(t.rotate_left(i as u32))
                .rotate_left(7);
            let tt1 = ff
                .wrapping_add(d)
                .wrapping_add(ss1 ^ a12)
                .wrapping_add(words[i] ^ words[i + 4]);
            let tt2 = gg.wrapping_add(h).wrapping_add(ss1).wrapping_add(words[i]);
            (d, c, b, a) = (c, b.rotate_left(9), a, tt1);
            (h, g, f) = (g, f.rotate_left(19), e);
            e = tt2 ^ tt2.rotate_left(9) ^ tt2.rotate_left(17);
        }
        for (x, y) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *x ^= y;
        }
    }

    fn length(bits: u64) -> [u8; 8] {
        bits.to_be_bytes()
    }
}

pub type Sm3 = Blocks<Rounds>;

impl Hash for Sm3 {
    type Output = [u8; 32];

    fn update(&mut self, data: &[u8]) {
        self.update(data);
    }

    fn finish(self) -> [u8; 32] {
        let mut result = [0; 32];
        for (bytes, word) in result.as_chunks_mut().0.iter_mut().zip(self.finish()) {
            *bytes = word.to_be_bytes();
        }
        result
    }
}
