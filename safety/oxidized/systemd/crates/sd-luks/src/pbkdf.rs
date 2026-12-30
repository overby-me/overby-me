//! How expensive it is to try a passphrase: the parameters of key derivation, and how many iterations take a given time here.
//!
//! From `lib/utils_pbkdf.c` and `lib/utils_benchmark.c`, and the measurements from `lib/crypto_backend/pbkdf_check.c`.

use std::ffi::CString;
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

/// What a slot may take unless somebody says something else
const DEFAULT_TIME_MS: u32 = 2000;
const DEFAULT_MEMORY_KB: u32 = 1024 * 1024;
pub const DEFAULT_HASH: &str = "sha256";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PbkdfKind {
    Pbkdf2,
    Argon2i,
    Argon2id,
}

impl PbkdfKind {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "pbkdf2" => Some(Self::Pbkdf2),
            "argon2i" => Some(Self::Argon2i),
            "argon2id" => Some(Self::Argon2id),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Pbkdf2 => "pbkdf2",
            Self::Argon2i => "argon2i",
            Self::Argon2id => "argon2id",
        }
    }
}

/// `struct crypt_pbkdf_type`, checked and fitted to the machine
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pbkdf {
    pub kind: PbkdfKind,
    pub hash: Hash,
    pub hash_name: String,
    pub time_ms: u32,
    /// 0 if it has to be measured. What was measured for Argon2 stays here for the next slot.
    pub iterations: u32,
    pub max_memory_kb: u32,
    pub threads: u32,
    pub benchmark: bool,
}

fn sysconf(name: libc::c_int) -> u64 {
    // SAFETY: takes and returns only integers.
    u64::try_from(unsafe { libc::sysconf(name) }).unwrap_or_default()
}

fn memory_kb(pages: libc::c_int) -> u64 {
    sysconf(libc::_SC_PAGESIZE) / 1024 * sysconf(pages)
}

fn has_swap() -> bool {
    let info = sd_basic::fileio::read_full_virtual_file_string("/proc/meminfo").unwrap_or_default();
    let total = info.lines().find_map(|l| l.strip_prefix("SwapTotal:"));
    let total = total.and_then(|t| t.trim().trim_end_matches("kB").trim().parse::<u64>().ok());
    total != Some(0)
}

/// Root measures without being disturbed, `crypt_process_priority()`.
struct Priority(libc::c_int);

impl Priority {
    fn raise() -> Self {
        // SAFETY: takes and returns only integers.
        let old = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        let new = if nix::unistd::geteuid().is_root() {
            -18
        } else {
            0
        };
        Self::set(new);
        Self(old.max(0))
    }

    fn set(priority: libc::c_int) {
        // SAFETY: takes and returns only integers.
        if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, priority) } < 0 {
            log_debug!("Cannot change the priority of the process.");
        }
    }
}

impl Drop for Priority {
    fn drop(&mut self) {
        Self::set(self.0);
    }
}

/// `pbkdf_adjusted_phys_memory_kb()`: half of the memory, and on small machines without swap not more than half of what is free.
fn usable_memory_kb() -> u32 {
    let all = memory_kb(libc::_SC_PHYS_PAGES);
    if !(128 * 1024..=u64::from(u32::MAX)).contains(&all) {
        return DEFAULT_MEMORY_KB;
    }
    let half = all / 2;
    if half < 2 * 1024 * 1024 && !has_swap() {
        let free = memory_kb(libc::_SC_AVPHYS_PAGES) / 2;
        if free > 64 * 1024 && free < half {
            return free as u32;
        }
    }
    half as u32
}

impl Pbkdf {
    /// `crypt_get_pbkdf_type_params()`, `None` for an unknown kind.
    pub fn defaults(kind: PbkdfKind) -> PbkdfType {
        let (memory, threads) = match kind {
            PbkdfKind::Pbkdf2 => (0, 0),
            _ => (DEFAULT_MEMORY_KB, ARGON2_MAX_THREADS),
        };
        PbkdfType {
            kind: CString::new(kind.name()).unwrap_or_default(),
            hash: CString::new(DEFAULT_HASH).unwrap_or_default(),
            time_ms: DEFAULT_TIME_MS,
            iterations: 0,
            max_memory_kb: memory,
            parallel_threads: threads,
            flags: 0,
        }
    }

    /// `verify_pbkdf_params()`. LUKS1 only has PBKDF2.
    fn check(p: &PbkdfType, luks1: bool) -> Result<(PbkdfKind, Hash)> {
        let fail = || Err(Errno::EINVAL);
        let kind = p.kind.to_str().unwrap_or_default();
        let hash = p.hash.to_str().unwrap_or_default();
        let benchmark = p.flags & CRYPT_PBKDF_NO_BENCHMARK == 0;
        if hash.is_empty() && kind == "pbkdf2" {
            return fail();
        }
        if benchmark && p.time_ms == 0 {
            log_error!("Requested PBKDF target time cannot be zero.");
            return fail();
        }
        let Some(kind) = PbkdfKind::from_name(kind) else {
            log_error!("Unknown PBKDF type {kind}.");
            return fail();
        };
        let hash = if hash.is_empty() { DEFAULT_HASH } else { hash };
        let Some(hash) = Hash::from_name(hash) else {
            log_error!("Requested hash {hash} is not supported.");
            return fail();
        };
        if luks1 && kind != PbkdfKind::Pbkdf2 {
            log_error!("Requested PBKDF type is not supported for LUKS1.");
            return fail();
        }
        let too_few = |min| {
            let few = !benchmark && p.iterations < min;
            if few {
                log_error!(
                    "Forced iteration count is too low for {} (minimum is {min}).",
                    kind.name()
                );
            }
            few
        };
        if kind == PbkdfKind::Pbkdf2 {
            if p.max_memory_kb != 0 || p.parallel_threads != 0 {
                log_error!("PBKDF max memory or parallel threads must not be set with pbkdf2.");
                return fail();
            }
            return if too_few(PBKDF2_MIN_ITERATIONS) {
                fail()
            } else {
                Ok((kind, hash))
            };
        }
        let mut bad = too_few(ARGON2_MIN_ITERATIONS);
        let mut wrong = |wrong: bool, message: &str| {
            if wrong {
                log_error!("{message}");
                bad = true;
            }
        };
        wrong(
            !benchmark && p.max_memory_kb < ARGON2_MIN_MEMORY_KB,
            &format!(
                "Forced memory cost is too low for {} (minimum is {ARGON2_MIN_MEMORY_KB} kilobytes).",
                kind.name()
            ),
        );
        wrong(
            p.max_memory_kb > ARGON2_MAX_MEMORY_KB,
            &format!(
                "Requested maximum PBKDF memory cost is too high (maximum is {ARGON2_MAX_MEMORY_KB} kilobytes)."
            ),
        );
        wrong(
            p.max_memory_kb == 0,
            "Requested maximum PBKDF memory cannot be zero.",
        );
        wrong(
            p.parallel_threads > ARGON2_MAX_THREADS,
            &format!(
                "Requested maximum PBKDF parallel cost is too high (maximum is {ARGON2_MAX_THREADS})."
            ),
        );
        wrong(
            p.parallel_threads == 0,
            "Requested PBKDF parallel threads cannot be zero.",
        );
        if bad { fail() } else { Ok((kind, hash)) }
    }

    /// `init_pbkdf_type()`
    pub fn new(p: &PbkdfType, luks1: bool) -> Result<Self> {
        let (kind, hash) = Self::check(p, luks1)?;
        let benchmark = p.flags & CRYPT_PBKDF_NO_BENCHMARK == 0;
        let name = p.hash.to_str().unwrap_or_default();
        let mut out = Self {
            kind,
            hash,
            hash_name: if name.is_empty() { DEFAULT_HASH } else { name }.to_owned(),
            time_ms: p.time_ms,
            iterations: if benchmark { 0 } else { p.iterations },
            max_memory_kb: p.max_memory_kb,
            threads: p.parallel_threads,
            benchmark,
        };
        // Whoever forces the values gets them.
        if benchmark {
            let cpus = sysconf(libc::_SC_NPROCESSORS_ONLN).clamp(1, u32::MAX.into()) as u32;
            if out.threads > cpus {
                log_debug!(
                    "Only {cpus} active CPUs detected, PBKDF threads decreased from {} to {cpus}.",
                    out.threads
                );
                out.threads = cpus;
            }
            out.limit_memory();
        }
        Ok(out)
    }

    pub fn get(&self) -> PbkdfType {
        PbkdfType {
            kind: CString::new(self.kind.name()).unwrap_or_default(),
            hash: CString::new(&*self.hash_name).unwrap_or_default(),
            time_ms: self.time_ms,
            iterations: self.iterations,
            max_memory_kb: self.max_memory_kb,
            parallel_threads: self.threads,
            flags: if self.benchmark {
                0
            } else {
                CRYPT_PBKDF_NO_BENCHMARK
            },
        }
    }

    fn limit_memory(&mut self) {
        let usable = usable_memory_kb();
        if self.max_memory_kb > usable {
            log_debug!(
                "Not enough physical memory detected, PBKDF max memory decreased from {}kB to {usable}kB.",
                self.max_memory_kb
            );
            self.max_memory_kb = usable;
        }
    }

    /// `crypt_benchmark_pbkdf_internal()`: the costs for a key of this size, measured unless they are given.
    pub fn costs(&mut self, key_size: usize) -> Result<Costs> {
        if !self.benchmark || self.iterations != 0 && self.kind != PbkdfKind::Pbkdf2 {
            log_debug!("Reusing PBKDF values.");
            return Ok(self.known_costs());
        }
        let _priority = Priority::raise();
        if self.kind == PbkdfKind::Pbkdf2 {
            self.iterations =
                pbkdf2_iterations(self.hash, key_size, self.time_ms).inspect_err(|_e| {
                    log_error!(
                        "Not compatible PBKDF2 options (using hash algorithm {}).",
                        self.hash_name
                    );
                })?;
        } else {
            self.limit_memory();
            (self.iterations, self.max_memory_kb) =
                self.argon2_costs(key_size).inspect_err(|_e| {
                    log_error!("Not compatible PBKDF options.");
                })?;
        }
        Ok(self.known_costs())
    }

    fn known_costs(&self) -> Costs {
        Costs {
            iterations: self.iterations,
            memory_kb: self.max_memory_kb,
            threads: self.threads,
        }
    }

    fn argon2_costs(&self, key_size: usize) -> Result<(u32, u32)> {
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
        argon2_benchmark(limits, self.time_ms, |time, memory_kb| {
            let cost = Argon2Cost {
                iterations: time,
                memory_kb,
                threads,
            };
            let start = Instant::now();
            argon2(
                id,
                b"foobarfo",
                b"0123456789abcdef0123456789abcdef",
                cost,
                key_size,
            )?;
            let ms = start.elapsed().as_millis() as u32;
            log_debug!(
                "PBKDF benchmark: memory cost = {memory_kb}, iterations = {time}, threads = {threads} (took {ms} ms)"
            );
            Ok(ms)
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

/// The time that all threads of this process have been computing, in milliseconds
fn cpu_time_ms() -> u64 {
    // SAFETY: all fields are integers.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: the structure is the one for this call, and outlives it.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) } < 0 {
        return 0;
    }
    let ms = |t: libc::timeval| t.tv_sec as u64 * 1000 + t.tv_usec as u64 / 1000;
    ms(usage.ru_utime)
}

/// `crypt_pbkdf_check()`: how many iterations there are in this time. One second is measured, whatever the time is.
pub fn pbkdf2_iterations(hash: Hash, key_size: usize, time_ms: u32) -> Result<u32> {
    let mut iterations: u32 = 1 << 15;
    let mut per_second = 0;
    for _ in 0..=10 {
        let start = cpu_time_ms();
        hash.pbkdf2(b"foobarfo", b"01234567890abcdef", iterations, key_size)?;
        let ms = cpu_time_ms().saturating_sub(start);
        if let Some(n) = (u64::from(iterations) * 1000).checked_div(ms) {
            per_second = u32::try_from(n).map_err(|_e| Errno::EINVAL)?;
        }
        if ms > 500 {
            let n = u64::from(per_second) * u64::from(time_ms) / 1000;
            let n = u32::try_from(n).map_err(|_e| Errno::EINVAL)?;
            return Ok(n.max(PBKDF2_MIN_ITERATIONS));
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
