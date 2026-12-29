//! Which code an input has reached: the counters that LLVM adds to each branch with `-Cpasses=sancov-module`. Without that flag there are
//! none, and no input is better than another.

use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};

static START: AtomicUsize = AtomicUsize::new(0);
static STOP: AtomicUsize = AtomicUsize::new(0);

/// Called before `main()`, for each object file with the counters of the whole program.
#[unsafe(no_mangle)]
extern "C" fn __sanitizer_cov_8bit_counters_init(start: *mut u8, stop: *mut u8) {
    START.store(start as usize, Ordering::Relaxed);
    STOP.store(stop as usize, Ordering::Relaxed);
}

fn counters() -> &'static mut [u8] {
    let start = START.load(Ordering::Relaxed);
    let len = STOP.load(Ordering::Relaxed) - start;
    if len == 0 {
        return &mut [];
    }
    // SAFETY: LLVM's own section of the program, which other threads only write to as bytes. A count that is lost does not matter.
    unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) }
}

pub struct Coverage {
    /// For each branch, which numbers of times were seen, as powers of two.
    seen: Vec<u8>,
}

impl Coverage {
    pub fn new() -> Self {
        let counters = counters();
        counters.fill(0);
        Self {
            seen: vec![0; counters.len()],
        }
    }

    /// Whether the round reached a branch that no other did, or one much more often. Begins to count for the next one.
    pub fn is_new(&mut self) -> bool {
        const WORD: usize = 16;
        let mut new = false;
        for (counts, seen) in counters().chunks_mut(WORD).zip(self.seen.chunks_mut(WORD)) {
            if counts.iter().fold(0, |a, c| a | c) == 0 {
                continue;
            }
            for (count, seen) in counts.iter_mut().zip(seen) {
                let class = match *count {
                    0 => 0,
                    1 => 1,
                    2 => 2,
                    3 => 4,
                    4..=7 => 8,
                    8..=15 => 16,
                    16..=31 => 32,
                    32..=127 => 64,
                    128.. => 128,
                };
                new |= class & !*seen != 0;
                *seen |= class;
            }
            counts.fill(0);
        }
        new
    }
}

impl fmt::Display for Coverage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.seen.is_empty() {
            return write!(f, "branches not counted");
        }
        let reached = self.seen.iter().filter(|s| **s != 0).count();
        write!(f, "{reached} of {} branches", self.seen.len())
    }
}
