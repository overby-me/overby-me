//! The filters that go before LZMA2, as far as decoding is concerned, from `src/liblzma/simple` and `delta` of liblzma
//! 5.8.4 (0BSD, by Igor Pavlov, Lasse Collin and others).
//!
//! The branch filters turned the relative targets of calls and jumps into absolute ones, which repeat.

/// Decodes the start of a buffer in place and returns its length. The first argument is the position of the buffer. What
/// is left is too short to tell, and stays as it is at the end of the data.
type Branch = fn(u32, &mut [u8]) -> usize;

enum Kind {
    Delta { distance: usize },
    X86(X86),
    Branch(Branch),
}

pub struct Filter {
    kind: Kind,
    /// Of the next byte, modulo 2^32.
    position: u32,
    /// What needs more data. For delta, the last bytes that were decoded.
    kept: Vec<u8>,
}

impl Filter {
    /// `None` for a filter that does not exist, that may not be here, or with invalid properties.
    pub fn new(id: u64, props: &[u8]) -> Option<Self> {
        if id == 3 {
            let [distance] = props else { return None };
            let distance = usize::from(*distance) + 1;
            return Some(Self {
                kind: Kind::Delta { distance },
                position: 0,
                kept: vec![0; distance],
            });
        }
        let position = match props {
            [] => 0,
            [a, b, c, d] => u32::from_le_bytes([*a, *b, *c, *d]),
            _ => return None,
        };
        let (kind, alignment) = match id {
            4 => (Kind::X86(X86::new()), 1),
            5 => (Kind::Branch(powerpc), 4),
            6 => (Kind::Branch(ia64), 16),
            7 => (Kind::Branch(arm), 4),
            8 => (Kind::Branch(arm_thumb), 2),
            9 => (Kind::Branch(sparc), 4),
            10 => (Kind::Branch(arm64), 4),
            11 => (Kind::Branch(riscv), 2),
            _ => return None,
        };
        position.is_multiple_of(alignment).then_some(Self {
            kind,
            position,
            kept: Vec::new(),
        })
    }

    /// Replaces `data` by what can be decoded with it, which is all of it at the end.
    pub fn decode(&mut self, data: &mut Vec<u8>, end: bool) {
        if let Kind::Delta { distance } = self.kind {
            data.splice(..0, self.kept.drain(..));
            for i in distance..data.len() {
                data[i] = data[i].wrapping_add(data[i - distance]);
            }
            self.kept.extend_from_slice(&data[data.len() - distance..]);
            data.drain(..distance);
            return;
        }
        if !self.kept.is_empty() {
            data.splice(..0, self.kept.drain(..));
        }
        let n = match &mut self.kind {
            Kind::X86(x) => x.decode(self.position, data),
            Kind::Branch(f) => f(self.position, data),
            Kind::Delta { .. } => data.len(),
        };
        self.position = self.position.wrapping_add(n as u32);
        if !end {
            self.kept.extend_from_slice(&data[n..]);
            data.truncate(n);
        }
    }
}

struct X86 {
    /// Which of the last bytes looked like the opcode or the highest byte of an address.
    mask: u32,
    /// Of the last opcode.
    position: u32,
}

impl X86 {
    fn new() -> Self {
        Self {
            mask: 0,
            position: 5u32.wrapping_neg(),
        }
    }

    fn decode(&mut self, start: u32, data: &mut [u8]) -> usize {
        let is_sign = |b: u8| b == 0 || b == 0xFF;
        let Some(end) = data.len().checked_sub(4) else {
            return 0;
        };
        if start.wrapping_sub(self.position) > 5 {
            self.position = start.wrapping_sub(5);
        }
        let mut i = 0;
        while i < end {
            let Some(n) = data[i..end].iter().position(|b| b & 0xFE == 0xE8) else {
                return end;
            };
            i += n;
            let here = start.wrapping_add(i as u32);
            let offset = here.wrapping_sub(self.position);
            self.position = here;
            self.mask = if offset > 5 {
                0
            } else {
                (0..offset).fold(self.mask, |m, _| (m & 0x77) << 1)
            };

            let high = data[i + 4];
            if !is_sign(high) || self.mask >> 1 > 4 || self.mask >> 1 == 3 {
                i += 1;
                self.mask |= if is_sign(high) { 0x11 } else { 1 };
                continue;
            }
            let mut address = u32::from_le_bytes([data[i + 1], data[i + 2], data[i + 3], high]);
            let next = here.wrapping_add(5);
            let target = loop {
                let target = address.wrapping_sub(next);
                if self.mask == 0 {
                    break target;
                }
                let bits = 24 - [0, 1, 2, 2, 3][(self.mask >> 1) as usize] * 8;
                if !is_sign((target >> bits) as u8) {
                    break target;
                }
                address = target ^ (u32::MAX >> (24 - bits));
            };
            let [a, b, c, d] = target.to_le_bytes();
            data[i + 1..i + 5].copy_from_slice(&[a, b, c, (d & 1).wrapping_neg()]);
            i += 5;
            self.mask = 0;
        }
        i
    }
}

/// Calls `f` for each aligned instruction of `N` bytes with its position.
fn each<const N: usize>(start: u32, data: &mut [u8], f: impl Fn(u32, &mut [u8; N])) -> usize {
    let (instructions, _) = data.as_chunks_mut::<N>();
    let mut at = start;
    for x in instructions.iter_mut() {
        f(at, x);
        at = at.wrapping_add(N as u32);
    }
    instructions.len() * N
}

fn powerpc(start: u32, data: &mut [u8]) -> usize {
    each(start, data, |at, x| {
        let word = u32::from_be_bytes(*x);
        if word & 0xFC00_0003 == 0x4800_0001 {
            let target = (word & 0x03FF_FFFC).wrapping_sub(at) & 0x03FF_FFFC;
            *x = (0x4800_0001 | target).to_be_bytes();
        }
    })
}

fn arm(start: u32, data: &mut [u8]) -> usize {
    each(start, data, |at, x| {
        let word = u32::from_le_bytes(*x);
        if word >> 24 == 0xEB {
            let target = (word << 2).wrapping_sub(at.wrapping_add(8)) >> 2;
            *x = (0xEB00_0000 | target & 0x00FF_FFFF).to_le_bytes();
        }
    })
}

fn arm64(start: u32, data: &mut [u8]) -> usize {
    each(start, data, |at, x| {
        let word = u32::from_le_bytes(*x);
        if word >> 26 == 0x25 {
            // BL
            *x = (0x9400_0000 | word.wrapping_sub(at >> 2) & 0x03FF_FFFF).to_le_bytes();
        } else if word & 0x9F00_0000 == 0x9000_0000 {
            // ADRP, only up to 512 MiB in both directions
            let source = word >> 29 & 3 | word >> 3 & 0x001F_FFFC;
            if source.wrapping_add(0x0002_0000) & 0x001C_0000 != 0 {
                return;
            }
            let target = source.wrapping_sub(at >> 12);
            *x = (word & 0x9000_001F
                | (target & 3) << 29
                | (target & 0x0003_FFFC) << 3
                | (target & 0x0002_0000).wrapping_neg() & 0x00E0_0000)
                .to_le_bytes();
        }
    })
}

fn sparc(start: u32, data: &mut [u8]) -> usize {
    each(start, data, |at, x| {
        let word = u32::from_be_bytes(*x);
        if matches!(word >> 22, 0x100 | 0x1FF) {
            let target = (word << 2).wrapping_sub(at) >> 2;
            let sign = (target >> 22 & 1).wrapping_neg() << 22 & 0x3FFF_FFFF;
            *x = (0x4000_0000 | sign | target & 0x003F_FFFF).to_be_bytes();
        }
    })
}

fn ia64(start: u32, data: &mut [u8]) -> usize {
    /// Which of the three slots of a bundle can be a branch, by its template.
    const SLOTS: [u8; 32] = [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 6, 6, 0, 0, 7, 7, 4, 4, 0, 0, 4, 4,
        0, 0,
    ];
    each(start, data, |at, x: &mut [u8; 16]| {
        let slots = SLOTS[usize::from(x[0] & 0x1F)];
        for slot in (0..3).filter(|s| slots >> s & 1 != 0) {
            let shift = 5 + 41 * slot;
            let bundle = u128::from_le_bytes(*x);
            let word = (bundle >> shift) as u64;
            if word >> 37 & 0xF != 5 || word >> 9 & 7 != 0 {
                continue;
            }
            let source = (word >> 13 & 0xF_FFFF | word >> 16 & 0x10_0000) as u32;
            let target = (source << 4).wrapping_sub(at) >> 4;
            let field = u64::from(target & 0xF_FFFF) << 13 | u64::from(target >> 20 & 1) << 36;
            let mask = u128::from(0x8F_FFFFu64 << 13) << shift;
            *x = (bundle & !mask | u128::from(field) << shift).to_le_bytes();
        }
    })
}

fn arm_thumb(start: u32, data: &mut [u8]) -> usize {
    let mut i = 0;
    while let Some(x) = data.get_mut(i..).and_then(|d| d.first_chunk_mut::<4>()) {
        let word = u32::from_le_bytes(*x);
        if word & 0xF800_F800 != 0xF800_F000 {
            i += 2;
            continue;
        }
        let source = (word & 0x7FF) << 11 | word >> 16 & 0x7FF;
        let next = start.wrapping_add(i as u32 + 4);
        let target = (source << 1).wrapping_sub(next) >> 1;
        *x = (0xF800_F000 | target >> 11 & 0x7FF | (target & 0x7FF) << 16).to_le_bytes();
        i += 4;
    }
    i
}

fn riscv(start: u32, data: &mut [u8]) -> usize {
    let mut i = 0;
    while let Some(x) = data.get_mut(i..).and_then(|d| d.first_chunk_mut::<8>()) {
        let at = start.wrapping_add(i as u32);
        let [first, second] = [
            u32::from_le_bytes([x[0], x[1], x[2], x[3]]),
            u32::from_le_bytes([x[4], x[5], x[6], x[7]]),
        ];
        if first & 0xFF == 0xEF {
            // JAL, if it is to x1 or x5
            if first & 0x0D00 != 0 {
                i += 2;
                continue;
            }
            let address =
                (first >> 12 & 0xF) << 17 | (first >> 16 & 0xFF) << 9 | (first >> 24) << 1;
            let offset = address.wrapping_sub(at);
            let word = first & 0xFFF
                | offset & 0x000F_F000
                | (offset >> 11 & 1) << 20
                | (offset >> 1 & 0x3FF) << 21
                | (offset >> 20 & 1) << 31;
            x[..4].copy_from_slice(&word.to_le_bytes());
            i += 4;
        } else if first & 0x7F == 0x17 {
            // AUIPC and an instruction that uses its result. One that uses x2 stands for a converted pair, so the
            // encoder has replaced those that were there before by something else.
            let pair = if first & 0xE80 != 0 {
                if (first << 8 ^ second.wrapping_sub(3)) & 0xF8003 != 0 {
                    i += 6;
                    continue;
                }
                let address = (first & 0xFFFF_F000).wrapping_add(second >> 20);
                [0x17 | 2 << 7 | second << 12, address]
            } else {
                let register = first >> 27;
                if first.wrapping_sub(0x3117) << 18 >= register & 0x1D {
                    i += 4;
                    continue;
                }
                let address = second.swap_bytes().wrapping_sub(at);
                [
                    0x17 | register << 7 | address.wrapping_add(0x800) & 0xFFFF_F000,
                    first >> 12 | address << 20,
                ]
            };
            x[..4].copy_from_slice(&pair[0].to_le_bytes());
            x[4..].copy_from_slice(&pair[1].to_le_bytes());
            i += 8;
        } else {
            i += 2;
        }
    }
    i
}
