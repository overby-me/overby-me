use std::sync::{Mutex, MutexGuard, PoisonError};

/// For each test: one of them forks, which is a deadlock if another thread is loading a library at that time, and two change the environment.
pub fn one_at_a_time() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// xorshift64*
pub struct Random(u64);

impl Random {
    /// The case with this number, of those that `$SEED` stands for
    pub fn new(case: usize) -> Self {
        let seed: u64 = std::env::var("SEED").map_or(1, |s| s.parse().unwrap());
        Self((seed << 32 | case as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    pub fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        ((self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) % n as u64) as usize
    }

    /// In `percent` of all cases
    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

pub fn number_of_cases(default: usize) -> usize {
    std::env::var("N").map_or(default, |n| n.parse().unwrap())
}
