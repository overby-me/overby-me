//! `src/shared/cpu-set-util.c`

use crate::cgroup_util::{cg_get_attribute, cg_get_root_path};
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::log::{LOG_DEBUG, LOG_WARNING, SyntaxLocation};
use crate::parse_util::parse_range;
use crate::{Errno, Result};

/// The most the kernel can be configured for, on PowerPC.
const CPU_SET_MAX_NCPU: usize = 8192;

/// A set of processors, or of NUMA nodes. What is not allocated is not in the set, but how much is
/// allocated shows in what [`cpu_set_to_dbus`] returns.
#[derive(Clone, Debug, Default)]
pub struct CpuSet {
    words: Vec<u64>,
}

impl PartialEq for CpuSet {
    fn eq(&self, other: &Self) -> bool {
        self.iter().eq(other.iter())
    }
}

impl Eq for CpuSet {}

impl CpuSet {
    /// Whether something was ever assigned, even if it is empty: `set != NULL` in upstream.
    pub fn is_set(&self) -> bool {
        !self.words.is_empty()
    }

    /// In bytes.
    pub fn allocated(&self) -> usize {
        self.words.len() * 8
    }

    pub fn contains(&self, i: usize) -> bool {
        self.words
            .get(i / 64)
            .is_some_and(|w| w >> (i % 64) & 1 != 0)
    }

    pub fn iter(&self) -> impl Iterator<Item = usize> {
        (0..self.words.len() * 64).filter(|i| self.contains(*i))
    }

    /// Bit masks as `sched_setaffinity()` and `set_mempolicy()` take them.
    pub fn words(&self) -> &[u64] {
        &self.words
    }

    fn insert(&mut self, i: usize) {
        self.words[i / 64] |= 1 << (i % 64);
    }

    /// Of successive numbers, both inclusive.
    fn ranges(&self) -> Vec<(usize, usize)> {
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for i in self.iter() {
            match ranges.last_mut() {
                Some((_, end)) if *end + 1 == i => *end = i,
                _ => ranges.push((i, i)),
            }
        }
        ranges
    }
}

/// `0 1 2 5`
pub fn cpu_set_to_string(c: &CpuSet) -> String {
    c.iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `0-2 5`
pub fn cpu_set_to_range_string(c: &CpuSet) -> String {
    let format = |(start, end)| {
        if start == end {
            format!("{start}")
        } else {
            format!("{start}-{end}")
        }
    };
    c.ranges()
        .into_iter()
        .map(format)
        .collect::<Vec<_>>()
        .join(" ")
}

/// In hexadecimal, with a comma between every 32 processors, e.g. `ff,ffffffff` for 0 to 39.
pub fn cpu_set_to_mask_string(c: &CpuSet) -> String {
    let mut s = String::new();
    for m in c
        .words
        .iter()
        .rev()
        .flat_map(|w| [(w >> 32) as u32, *w as u32])
    {
        if !s.is_empty() {
            s += &format!(",{m:08x}");
        } else if m != 0 {
            s = format!("{m:x}");
        }
    }
    if s.is_empty() { "0".to_owned() } else { s }
}

/// Makes room for `n` processors. `ERANGE` if there cannot be as many.
pub fn cpu_set_realloc(c: &mut CpuSet, n: usize) -> Result {
    if n > CPU_SET_MAX_NCPU {
        return Err(Errno::ERANGE);
    }
    if n.div_ceil(64) > c.words.len() {
        c.words.resize(n.div_ceil(64), 0);
    }
    Ok(())
}

pub fn cpu_set_add(c: &mut CpuSet, i: usize) -> Result {
    cpu_set_add_range(c, i, i)
}

pub fn cpu_set_add_set(c: &mut CpuSet, src: &CpuSet) -> Result {
    cpu_set_realloc(c, src.words.len() * 64)?;
    for (c, src) in c.words.iter_mut().zip(&src.words) {
        *c |= src;
    }
    Ok(())
}

/// Both are inclusive.
pub fn cpu_set_add_range(c: &mut CpuSet, start: usize, end: usize) -> Result {
    if end >= CPU_SET_MAX_NCPU {
        return Err(Errno::ERANGE);
    }
    cpu_set_realloc(c, end + 1)?;
    (start..=end).for_each(|i| c.insert(i));
    Ok(())
}

fn processors_online() -> Result<usize> {
    // SAFETY: plain query.
    let n = Errno::result(unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) })?;
    usize::try_from(n)
        .ok()
        .filter(|n| *n > 0)
        .ok_or(Errno::ENXIO)
}

/// All that are online.
pub fn cpu_set_add_all(c: &mut CpuSet) -> Result {
    cpu_set_add_range(c, 0, processors_online()? - 1)
}

pub fn cpu_set_count(c: &CpuSet) -> usize {
    c.words.iter().map(|w| w.count_ones() as usize).sum()
}

const SEPARATORS: &str = " \t\n\r,";

/// Numbers and ranges, separated by whitespace or commas. An empty string is an unset set.
pub fn parse_cpu_set(s: &str) -> Result<CpuSet> {
    let mut c = CpuSet::default();
    let mut p = Some(s);
    loop {
        let word = extract_first_word(&mut p, Some(SEPARATORS), ExtractFlags::UNQUOTE)
            .map_err(|e| log_full_errno_field!(LOG_DEBUG, e, "Failed to parse CPU set: {s}"))?;
        let Some(word) = word else { return Ok(c) };
        let (lower, upper) = parse_range(&word).map_err(|e| {
            log_full_errno_field!(LOG_DEBUG, e, "Failed to parse CPU range: {word}")
        })?;
        if lower > upper {
            crate::log_debug!("Invalid CPU range ({lower} > {upper}): {word}");
            return Err(Errno::EINVAL);
        }
        cpu_set_add_range(&mut c, lower as usize, upper as usize)
            .map_err(|e| crate::log_debug_errno!(e, "Failed to set CPU(s) '{word}'"))?;
    }
}

/// For a setting in a unit file: adds to the set, or resets it if `rvalue` is empty. What does not
/// parse is logged and ignored. Returns whether the assignment had an effect.
pub fn config_parse_cpu_set<'a>(
    at: impl Into<SyntaxLocation<'a>>,
    lvalue: &str,
    rvalue: &str,
    c: &mut CpuSet,
) -> bool {
    let at = at.into();
    if rvalue.is_empty() {
        *c = CpuSet::default();
        return true;
    }
    let mut set = CpuSet::default();
    let mut p = Some(rvalue);
    loop {
        let word = match extract_first_word(&mut p, Some(SEPARATORS), ExtractFlags::UNQUOTE) {
            Ok(Some(word)) => word,
            Ok(None) => break,
            Err(e) => {
                crate::conf_log_errno_field!(
                    at,
                    LOG_WARNING,
                    e,
                    "Failed to parse {lvalue}= setting, ignoring assignment: {rvalue}"
                );
                return false;
            }
        };
        match parse_range(&word) {
            Err(e) => {
                crate::log_syntax_errno_field!(
                    at,
                    LOG_WARNING,
                    e,
                    "Failed to parse CPU range, ignoring assignment: {word}"
                );
            }
            Ok((lower, upper)) if lower > upper => crate::log_syntax!(
                at,
                LOG_WARNING,
                "Invalid CPU range ({lower} > {upper}), ignoring assignment: {word}"
            ),
            Ok((lower, upper)) => {
                if let Err(e) = cpu_set_add_range(&mut set, lower as usize, upper as usize) {
                    crate::log_syntax_errno_field!(
                        at,
                        LOG_WARNING,
                        e,
                        "Failed to set CPU(s), ignoring assignment: {word}"
                    );
                }
            }
        }
    }
    // Cannot fail, both are within the limit.
    let _ = cpu_set_add_set(c, &set);
    true
}

/// How many processors we may run on.
pub fn cpus_in_affinity_mask() -> Result<usize> {
    let mut words = vec![0u64; 1];
    loop {
        let size = words.len() * 8;
        // SAFETY: the buffer is passed with its size.
        match Errno::result(unsafe { libc::sched_getaffinity(0, size, words.as_mut_ptr().cast()) })
        {
            Ok(_) => {
                let n = words.iter().map(|w| w.count_ones() as usize).sum();
                return if n == 0 { Err(Errno::EINVAL) } else { Ok(n) };
            }
            Err(Errno::EINVAL) if size <= CPU_SET_MAX_NCPU => words.resize(words.len() * 2, 0),
            Err(e) => return Err(e),
        }
    }
}

/// Eight processors per byte, starting with the lowest bit.
pub fn cpu_set_to_dbus(c: &CpuSet) -> Vec<u8> {
    c.words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

pub fn cpu_set_from_dbus(bits: &[u8]) -> Result<CpuSet> {
    let mut c = CpuSet::default();
    cpu_set_realloc(&mut c, bits.len() * 8)?;
    for (i, byte) in bits.iter().enumerate() {
        c.words[i / 8] |= u64::from(*byte) << (i % 8 * 8);
    }
    Ok(c)
}

fn cgroup_cpus_effective() -> Result<usize> {
    let root = cg_get_root_path()
        .map_err(|e| crate::log_debug_errno!(e, "Failed to determine root cgroup"))?;
    let value = cg_get_attribute(&root, "cpuset.cpus.effective").map_err(|e| {
        crate::log_debug_errno!(e, "Failed to read cpuset.cpus.effective cgroup attribute")
    })?;
    let cpus = parse_cpu_set(&value).map_err(|e| {
        crate::log_debug_errno!(e, "Failed to parse cpuset.cpus.effective cgroup attribute")
    })?;
    Ok(cpu_set_count(&cpus))
}

/// At most as many as the root cgroup may use, which matters in containers.
pub fn cpus_online() -> Result<usize> {
    let online = match processors_online() {
        Err(Errno::ENXIO) => 1,
        r => r.map_err(|e| crate::log_debug_errno!(e, "sysconf(_SC_NPROCESSORS_ONLN) failed"))?,
    };
    Ok(cgroup_cpus_effective().map_or(online, |n| n.clamp(1, online)))
}

#[cfg(test)]
#[path = "tests/cpu_set_util.rs"]
mod tests;
