//! How expensive it is to try a passphrase: the parameters of key derivation, and how many iterations take a given time here.
//!
//! The measurements are a translation of libcryptsetup's `lib/crypto_backend/pbkdf_check.c`, LGPL-2.1-or-later: Copyright (C)
//! 2010-2026 Red Hat, Inc., Copyright (C) 2012-2026 Milan Broz, Copyright (C) 2016-2020 Ondrej Mosnacek

use std::time::Instant;

use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_error};

use sd_crypt::hash::Hash;

use crate::argon::{Argon2Cost, argon2};
use sd_crypt::params::{CRYPT_PBKDF_NO_BENCHMARK, PbkdfType};

/// The recommendation of NIST SP 800-132
pub const PBKDF2_MIN_ITERATIONS: u32 = 1000;
const ARGON2_MIN_ITERATIONS: u32 = 4;
const ARGON2_MIN_MEMORY_KB: u32 = 32;
const ARGON2_MIN_BENCH_MEMORY_KB: u32 = 64 * 1024;
pub const ARGON2_MAX_MEMORY_KB: u32 = 4 * 1024 * 1024;
pub const ARGON2_MAX_THREADS: u32 = 4;

const BENCH_MIN_MS: u32 = 250;
const BENCH_MIN_MS_FAST: u32 = 10;

/// What a digest of the volume key may take, or a slot of the type PBKDF2 unless somebody says something else.
const DEFAULT_TIME_MS: u32 = 2000;
const DEFAULT_MEMORY_KB: u32 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PbkdfKind {
    Pbkdf2,
    Argon2i,
    Argon2id,
}

/// `struct crypt_pbkdf_type`, checked
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pbkdf {
    pub kind: PbkdfKind,
    pub hash: Hash,
    pub hash_name: &'static str,
    pub time_ms: u32,
    /// 0 if it has to be measured
    pub iterations: u32,
    pub max_memory_kb: u32,
    pub threads: u32,
    pub benchmark: bool,
}

fn hash_by_name(name: &str) -> Option<(Hash, &'static str)> {
    const NAMES: [&str; 3] = ["sha1", "sha256", "sha512"];
    let name = NAMES.into_iter().find(|n| *n == name)?;
    Some((Hash::from_name(name)?, name))
}

/// Not more threads than processors, and not more than half of the memory
fn fit_to_machine(mut p: Pbkdf) -> Pbkdf {
    if p.kind == PbkdfKind::Pbkdf2 {
        return p;
    }
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
    if p.threads > cpus {
        log_debug!(
            "Only {cpus} active CPUs detected, PBKDF threads decreased from {} to {cpus}.",
            p.threads
        );
        p.threads = cpus;
    }
    let memory_kb = sd_basic::limits_util::physical_memory() / 1024 / 2;
    let memory_kb = u32::try_from(memory_kb).unwrap_or(u32::MAX);
    if p.max_memory_kb > memory_kb && memory_kb > ARGON2_MIN_MEMORY_KB {
        log_debug!(
            "Not enough physical memory detected, PBKDF max memory decreased from {}kB to {memory_kb}kB.",
            p.max_memory_kb
        );
        p.max_memory_kb = memory_kb;
    }
    p
}

impl Pbkdf {
    /// What libcryptsetup has for a kind if nobody says anything else. `None` for an unknown kind.
    pub fn default_for(kind: &str) -> Option<Self> {
        let kind = match kind {
            "pbkdf2" => PbkdfKind::Pbkdf2,
            "argon2i" => PbkdfKind::Argon2i,
            "argon2id" => PbkdfKind::Argon2id,
            _ => return None,
        };
        let memory_hard = kind != PbkdfKind::Pbkdf2;
        Some(fit_to_machine(Self {
            kind,
            hash: Hash::Sha256,
            hash_name: "sha256",
            time_ms: DEFAULT_TIME_MS,
            iterations: 0,
            max_memory_kb: if memory_hard { DEFAULT_MEMORY_KB } else { 0 },
            threads: if memory_hard { ARGON2_MAX_THREADS } else { 0 },
            benchmark: true,
        }))
    }

    pub fn new(p: &PbkdfType) -> Result<Self> {
        let kind = p.kind.to_str().unwrap_or_default();
        let hash = p.hash.to_str().unwrap_or_default();
        let kind = match kind {
            "pbkdf2" => PbkdfKind::Pbkdf2,
            "argon2i" => PbkdfKind::Argon2i,
            "argon2id" => PbkdfKind::Argon2id,
            _ => {
                log_error!("Unknown PBKDF type {kind}.");
                return Err(Errno::EINVAL);
            }
        };
        let hash = if kind != PbkdfKind::Pbkdf2 && hash.is_empty() {
            "sha256"
        } else {
            hash
        };
        let Some((hash, hash_name)) = hash_by_name(hash) else {
            log_error!("Requested hash {hash} is not supported.");
            return Err(Errno::EINVAL);
        };
        let benchmark = p.flags & CRYPT_PBKDF_NO_BENCHMARK == 0;
        if benchmark && p.time_ms == 0 && p.iterations == 0 {
            log_error!("The key derivation has neither a duration nor a number of iterations.");
            return Err(Errno::EINVAL);
        }
        if !benchmark && p.iterations == 0 {
            log_error!("Without a measurement the number of iterations has to be given.");
            return Err(Errno::EINVAL);
        }
        let min = if kind == PbkdfKind::Pbkdf2 {
            PBKDF2_MIN_ITERATIONS
        } else {
            ARGON2_MIN_ITERATIONS
        };
        if p.iterations != 0 && p.iterations < min {
            log_error!("There must be at least {min} iterations.");
            return Err(Errno::EINVAL);
        }
        let mut out = Self {
            kind,
            hash,
            hash_name,
            time_ms: p.time_ms,
            iterations: p.iterations,
            max_memory_kb: 0,
            threads: 0,
            benchmark,
        };
        if kind != PbkdfKind::Pbkdf2 {
            if !(ARGON2_MIN_MEMORY_KB..=ARGON2_MAX_MEMORY_KB).contains(&p.max_memory_kb) {
                log_error!(
                    "The key derivation can take between {ARGON2_MIN_MEMORY_KB} and {ARGON2_MAX_MEMORY_KB} KiB of memory."
                );
                return Err(Errno::EINVAL);
            }
            if !(1..=ARGON2_MAX_THREADS).contains(&p.parallel_threads) {
                log_error!("The key derivation can have up to {ARGON2_MAX_THREADS} threads.");
                return Err(Errno::EINVAL);
            }
            out.max_memory_kb = p.max_memory_kb;
            out.threads = p.parallel_threads;
            out = fit_to_machine(out);
        }
        Ok(out)
    }

    /// The costs for a key of this size, measured unless they are given.
    pub fn costs(&self, key_size: usize) -> Result<Costs> {
        if self.iterations != 0 && !self.benchmark || self.iterations != 0 && self.time_ms == 0 {
            log_debug!("Reusing PBKDF values (no benchmark flag is set).");
            return Ok(Costs {
                iterations: self.iterations,
                memory_kb: self.max_memory_kb,
                threads: self.threads,
            });
        }
        match self.kind {
            PbkdfKind::Pbkdf2 => {
                let n = pbkdf2_iterations(self.hash, key_size, self.time_ms)?;
                Ok(Costs {
                    iterations: n.max(PBKDF2_MIN_ITERATIONS),
                    memory_kb: 0,
                    threads: 0,
                })
            }
            PbkdfKind::Argon2i | PbkdfKind::Argon2id => self.argon2_costs(key_size),
        }
    }

    fn argon2_costs(&self, key_size: usize) -> Result<Costs> {
        let id = self.kind == PbkdfKind::Argon2id;
        let threads = self.threads;
        let min_memory = ARGON2_MIN_BENCH_MEMORY_KB
            .min(self.max_memory_kb)
            .max(threads * 8);
        if self.max_memory_kb < min_memory {
            return Err(Errno::EINVAL);
        }
        let limits = Limits {
            min_time: ARGON2_MIN_ITERATIONS,
            min_memory,
            max_memory: self.max_memory_kb,
        };
        let (time, memory_kb) = argon2_benchmark(limits, self.time_ms, |time, memory_kb| {
            let cost = Argon2Cost {
                iterations: time,
                memory_kb,
                threads,
            };
            let start = Instant::now();
            argon2(id, b"foobarfo", &[b'x'; 32], cost, key_size)?;
            Ok(start.elapsed().as_millis() as u32)
        })?;
        log_debug!(
            "{time} iterations with {memory_kb} KiB and {threads} threads take as long as they should."
        );
        Ok(Costs {
            iterations: time,
            memory_kb,
            threads,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Costs {
    pub iterations: u32,
    pub memory_kb: u32,
    pub threads: u32,
}

impl Costs {
    pub fn derive(self, p: &Pbkdf, passphrase: &[u8], salt: &[u8], size: usize) -> Result<Erased> {
        if p.kind == PbkdfKind::Pbkdf2 {
            return p.hash.pbkdf2(passphrase, salt, self.iterations, size);
        }
        let cost = Argon2Cost {
            iterations: self.iterations,
            memory_kb: self.memory_kb,
            threads: self.threads,
        };
        argon2(p.kind == PbkdfKind::Argon2id, passphrase, salt, cost, size)
    }
}

/// `crypt_pbkdf_check()`: how many iterations take this long, by the time of the processor.
pub fn pbkdf2_iterations(hash: Hash, key_size: usize, time_ms: u32) -> Result<u32> {
    let mut iterations: u32 = 1 << 15;
    let mut result = 0;
    for _ in 0..=10 {
        let start = Instant::now();
        hash.pbkdf2(b"foobarfo", b"01234567890abcdef", iterations, key_size)?;
        let ms = start.elapsed().as_millis() as u64;
        if let Some(n) = (u64::from(iterations) * u64::from(time_ms)).checked_div(ms) {
            result = u32::try_from(n).map_err(|_e| Errno::EINVAL)?;
        }
        if ms > 500 {
            return Ok(result);
        }
        iterations = iterations
            .checked_mul(match ms {
                0..=62 => 16,
                63..=125 => 8,
                126..=250 => 4,
                _ => 2,
            })
            .ok_or(Errno::EINVAL)?;
    }
    Err(Errno::EINVAL)
}

#[derive(Clone, Copy)]
struct Limits {
    min_time: u32,
    min_memory: u32,
    max_memory: u32,
}

/// `next_argon2_params()`: a better guess, `None` if there is none.
fn next_guess(
    l: Limits,
    (time, memory): (u32, u32),
    ms: u32,
    target_ms: u32,
) -> Option<(u32, u32)> {
    let scale = |a: u32, b: u32, divisor: u64| {
        let n = u64::from(a) * u64::from(b) * u64::from(target_ms) / divisor.max(1);
        u32::try_from(n).unwrap_or(u32::MAX)
    };
    let ms = u64::from(ms.max(1));
    let next = if ms > u64::from(target_ms) {
        // Less time first, and then less memory
        let t = scale(time, 1, ms);
        if t >= l.min_time {
            (t, memory)
        } else {
            let m = scale(time, memory, u64::from(l.min_time) * ms);
            if m < l.min_memory {
                return Some((l.min_time, l.min_memory)).filter(|n| *n != (time, memory));
            }
            (l.min_time, m)
        }
    } else {
        // More memory first, and then more time
        let m = scale(memory, 1, ms);
        if m > l.max_memory {
            let t = scale(time, memory, u64::from(l.max_memory) * ms);
            (t.max(l.min_time), l.max_memory)
        } else {
            (time, m.max(l.min_memory))
        }
    };
    (next != (time, memory)).then_some(next)
}

/// `crypt_argon2_check()`: the largest costs that are reached in the target time, give or take a few percent.
fn argon2_benchmark(
    l: Limits,
    target_ms: u32,
    mut measure: impl FnMut(u32, u32) -> Result<u32>,
) -> Result<(u32, u32)> {
    if target_ms == 0 {
        return Err(Errno::EINVAL);
    }
    let mut fast = |time, memory| {
        let mut least = u32::MAX;
        for _ in 0..3 {
            least = least.min(measure(time, memory)?);
            if least < BENCH_MIN_MS {
                break;
            }
        }
        Ok::<_, Errno>(least)
    };
    // Something that takes long enough to be measured
    let mut now = (l.min_time, l.min_memory);
    let mut ms;
    loop {
        ms = fast(now.0, now.1)?;
        if ms >= BENCH_MIN_MS {
            break;
        }
        let more = |n: u32| {
            if ms < BENCH_MIN_MS_FAST {
                n.saturating_mul(16)
            } else {
                (u64::from(n) * u64::from(BENCH_MIN_MS) / u64::from(ms)) as u32
            }
        };
        let next = if now.1 == l.max_memory {
            (more(now.0), now.1)
        } else {
            (now.0, more(now.1).min(l.max_memory))
        };
        if next == now {
            break;
        }
        now = next;
    }
    let within = |ms: u32| {
        let ms = u64::from(ms) * 100;
        (u64::from(target_ms) * 95..=u64::from(target_ms) * 110).contains(&ms)
    };
    // The time may never settle on a busy machine.
    for _ in 0..20 {
        let Some(next) = next_guess(l, now, ms, target_ms) else {
            break;
        };
        now = next;
        if now == (l.min_time, l.min_memory) {
            break;
        }
        ms = measure(now.0, now.1)?;
        if within(ms) {
            break;
        }
    }
    Ok(now)
}

#[cfg(test)]
#[path = "tests/pbkdf.rs"]
mod tests;
