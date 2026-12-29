//! Whether both ways do the same, with random input and with the vectors of others: docs/TESTING.md, "With other things".

use std::fmt::Debug;

use sd_basic::Result;
use sd_basic::log::LOG_DEBUG;

use super::{library, rust};

mod ciphers;
mod hashes;
mod wycheproof;

const NO_LIBRARY: &str = "libcrypto.so.4 or .3 has to be in $LD_LIBRARY_PATH";

fn need_library() {
    library::dlopen_libcrypto(LOG_DEBUG).expect(NO_LIBRARY);
}

/// xorshift64*, from `$SEED`
struct Random(u64);

impl Random {
    fn new() -> Self {
        let seed = std::env::var("SEED").map_or(1, |s| s.parse().unwrap());
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }

    fn up_to(&mut self, n: usize) -> Vec<u8> {
        let n = self.below(n + 1);
        self.bytes(n)
    }

    /// As many as one of these says
    fn any_of(&mut self, sizes: &[usize]) -> Vec<u8> {
        let n = self.pick(sizes);
        self.bytes(n)
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    /// Damages it in one place.
    fn damage(&mut self, data: &[u8]) -> Vec<u8> {
        let mut data = data.to_vec();
        if data.is_empty() {
            return vec![0];
        }
        let i = self.below(data.len());
        match self.below(6) {
            0 => data.truncate(i),
            1 => drop(data.remove(i)),
            2 => data.insert(i, self.next() as u8),
            3 => data[i] = self.pick(&[0, 1, 0x7f, 0x80, 0xff]),
            _ => data[i] ^= 1 << self.below(8),
        }
        data
    }
}

/// As many rounds as `$N` says.
fn rounds(default: usize) -> usize {
    std::env::var("N").map_or(default, |n| n.parse().unwrap())
}

/// How many cases there were, how many of them succeeded in both, and which errors were not the same. Two that both
/// refuse agree, but if hardly anything succeeds the cases are wrong.
#[derive(Default)]
struct Count {
    cases: usize,
    succeeded: usize,
    other_errno: std::collections::BTreeMap<String, usize>,
}

impl Count {
    #[track_caller]
    fn same<T: PartialEq + Debug>(
        &mut self,
        library: &Result<T>,
        rust: &Result<T>,
        what: impl Debug,
    ) {
        self.cases += 1;
        match (library, rust) {
            (Ok(l), Ok(r)) => {
                assert_eq!(l, r, "{what:?}");
                self.succeeded += 1;
            }
            (Err(l), Err(r)) => {
                if l != r {
                    *self
                        .other_errno
                        .entry(format!("{l:?} / {r:?}"))
                        .or_default() += 1;
                }
            }
            _ => panic!("library: {library:?}, rust: {rust:?}: {what:?}"),
        }
    }

    fn print(&self, what: &str) {
        let (cases, succeeded) = (self.cases, self.succeeded);
        println!(
            "{what}: {cases} cases, {succeeded} of them succeed in both, other errno: {:?}",
            self.other_errno
        );
        assert!(succeeded * 4 > cases, "too few succeed");
    }
}
