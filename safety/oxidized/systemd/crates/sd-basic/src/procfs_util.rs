use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fileio::{
    WriteStringFileFlags, read_full_virtual_file_string, read_one_line_file, write_string_file,
};
use crate::parse_util::safe_atou64;
use crate::process_util::TASKS_MAX;
use crate::string_util::{DIGITS, first_word, strspn};
use crate::sysctl_util::sysctl_read_uint64;
use crate::time::{NSEC_PER_SEC, Nsec, sysconf_clock_ticks_cached};
use crate::{Errno, Result};
use std::sync::Once;

pub fn procfs_get_pid_max() -> Result<u64> {
    sysctl_read_uint64("kernel/pid_max")
}

pub fn procfs_get_threads_max() -> Result<u64> {
    sysctl_read_uint64("kernel/threads-max")
}

/// `EINVAL` for 0: nothing could run, and most likely somebody meant "no limit".
pub fn procfs_tasks_set_limit(limit: u64) -> Result {
    if limit == 0 {
        return Err(Errno::EINVAL);
    }
    let write = |file: &str, value: u64| {
        write_string_file(
            &format!("/proc/sys/kernel/{file}"),
            &value.to_string(),
            WriteStringFileFlags::DISABLE_BUFFER,
        )
    };
    // The range the kernel accepts.
    let limit = limit.clamp(20, TASKS_MAX);
    let pid_max = procfs_get_pid_max()?;
    // This one is about the numbers and only ever raised, the other one is what counts.
    if limit > pid_max.saturating_sub(1) {
        write("pid_max", limit + 1)?;
    }
    write("threads-max", limit).or_else(|e| match procfs_get_threads_max() {
        // It may be set already.
        Ok(threads_max) if threads_max.min(pid_max.saturating_sub(1)) == limit => Ok(()),
        _ => Err(e),
    })
}

pub fn procfs_tasks_get_current() -> Result<u64> {
    // "0.00 0.01 0.05 1/234 5678": nothing before the number has a slash.
    let value = read_one_line_file("/proc/loadavg")?;
    let (_, p) = value.split_once('/').ok_or(Errno::EINVAL)?;
    safe_atou64(&p[..strspn(p, DIGITS)])
}

/// Rounds up.
pub fn procfs_ticks_to_nsec(ticks: u64) -> Nsec {
    let ns = u128::from(ticks) * u128::from(NSEC_PER_SEC);
    ns.div_ceil(sysconf_clock_ticks_cached().into()) as Nsec
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcfsCpuTicks {
    pub user: u64,
    pub nice: u64,
    pub system: u64,
    pub idle: u64,
    pub iowait: u64,
    pub irq: u64,
    pub softirq: u64,
    pub steal: u64,
}

pub fn procfs_cpu_get_usage() -> Result<Nsec> {
    let t = procfs_cpu_get_ticks()?;
    Ok(procfs_ticks_to_nsec(
        t.user + t.nice + t.system + t.irq + t.softirq,
    ))
}

pub fn procfs_cpu_get_ticks() -> Result<ProcfsCpuTicks> {
    static ONCE: Once = Once::new();
    let first_line = read_one_line_file("/proc/stat")?;
    let p = first_word(&first_line, "cpu").ok_or(Errno::EINVAL)?;
    // The last three may be missing if somebody makes this file up.
    let f: Vec<u64> = p
        .split_ascii_whitespace()
        .map_while(|s| s.parse().ok())
        .take(8)
        .collect();
    if f.len() < 5 {
        return Err(Errno::EINVAL);
    }
    if f.len() < 8 {
        ONCE.call_once(|| {
            log_info!(
                "Short read ({} fields) from /proc/stat, continuing.",
                f.len()
            )
        });
    }
    let at = |i: usize| f.get(i).copied().unwrap_or(0);
    Ok(ProcfsCpuTicks {
        user: at(0),
        nice: at(1),
        system: at(2),
        idle: at(3),
        iowait: at(4),
        irq: at(5),
        softirq: at(6),
        steal: at(7),
    })
}

/// Parses `123 kB`.
pub fn convert_meminfo_value_to_uint64_bytes(s: &str) -> Result<u64> {
    let mut p = Some(s);
    let w = extract_first_word(&mut p, None, ExtractFlags::empty())?.ok_or(Errno::EINVAL)?;
    if p != Some("kB") {
        return Err(Errno::EINVAL);
    }
    let v = safe_atou64(&w)?;
    if v == u64::MAX {
        return Err(Errno::EINVAL);
    }
    v.checked_mul(1024).ok_or(Errno::EOVERFLOW)
}

/// Total and used memory in bytes.
pub fn procfs_memory_get() -> Result<(u64, u64)> {
    let meminfo = read_full_virtual_file_string("/proc/meminfo")?;
    let field = |name| -> Result<u64> {
        let value = meminfo
            .lines()
            .find_map(|line| first_word(line, name))
            .ok_or(Errno::EINVAL)?;
        convert_meminfo_value_to_uint64_bytes(value)
    };
    let (total, available) = (field("MemTotal:")?, field("MemAvailable:")?);
    Ok((total, total.checked_sub(available).ok_or(Errno::EINVAL)?))
}

pub fn procfs_memory_get_used() -> Result<u64> {
    Ok(procfs_memory_get()?.1)
}

#[cfg(test)]
#[path = "tests/procfs_util.rs"]
mod tests;
