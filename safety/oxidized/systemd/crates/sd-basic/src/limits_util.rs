//! `src/basic/limits-util.c`

use crate::Errno;
use crate::cgroup_util::{
    CGROUP_LIMIT_MAX, cg_get_attribute, cg_get_attribute_as_uint64, cg_get_root_path,
};
use crate::memory_util::page_size;
use crate::parse_util::safe_atou64;
use crate::process_util::TASKS_MAX;
use crate::procfs_util::{procfs_get_pid_max, procfs_get_threads_max};

/// In bytes, a multiple of the page size, and at most the limit of the root cgroup, which matters
/// in containers.
pub fn physical_memory() -> u64 {
    let ps = page_size() as u64;
    // SAFETY: plain query.
    let mem = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) } as u64 * ps;

    let root = match cg_get_root_path() {
        Ok(root) => root,
        Err(e) => {
            crate::log_debug_errno!(
                e,
                "Failed to determine root cgroup, ignoring cgroup memory limit"
            );
            return mem;
        }
    };
    let value = match cg_get_attribute(&root, "memory.max") {
        Ok(value) => value,
        // Always so for the topmost cgroup of the system.
        Err(Errno::ENOENT) => return mem,
        Err(e) => {
            crate::log_debug_errno!(
                e,
                "Failed to read memory.max cgroup attribute, ignoring cgroup memory limit"
            );
            return mem;
        }
    };
    if value == "max" {
        return mem;
    }
    match safe_atou64(&value) {
        Ok(CGROUP_LIMIT_MAX) => mem,
        Ok(lim) => mem.min(lim / ps * ps),
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to parse cgroup memory limit '{value}', ignoring");
            mem
        }
    }
}

/// The physical memory times `v / max`, `u64::MAX` on overflow.
pub fn physical_memory_scale(v: u64, max: u64) -> u64 {
    if v == 0 {
        return 0;
    }
    if v == max {
        return physical_memory();
    }
    let ps = page_size() as u64;
    let pages = physical_memory() / ps;
    pages
        .checked_mul(v)
        .and_then(|m| (m / max).checked_mul(ps))
        .unwrap_or(u64::MAX)
}

/// How many tasks there can be: limited by threads-max, by the numbers that PIDs may have, and by
/// the root cgroup, which only has a limit in a cgroup namespace.
pub fn system_tasks_max() -> u64 {
    let a = procfs_get_threads_max().unwrap_or_else(|e| {
        crate::log_debug_errno!(e, "Failed to read kernel.threads-max, ignoring");
        TASKS_MAX
    });
    // 0 is not a PID.
    let b = procfs_get_pid_max()
        .map(|b| b.saturating_sub(1))
        .unwrap_or_else(|e| {
            crate::log_debug_errno!(e, "Failed to read kernel.pid_max, ignoring");
            TASKS_MAX
        });
    let c = match cg_get_root_path() {
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to determine cgroup root path, ignoring");
            TASKS_MAX
        }
        Ok(root) => cg_get_attribute_as_uint64(&root, "pids.max").unwrap_or_else(|e| {
            if e != Errno::ENODATA {
                crate::log_debug_errno!(
                    e,
                    "Failed to read pids.max attribute of root cgroup, ignoring"
                );
            }
            TASKS_MAX
        }),
    };
    a.min(b).min(c)
}

/// [`system_tasks_max`] times `v / max`, `u64::MAX` on overflow.
pub fn system_tasks_max_scale(v: u64, max: u64) -> u64 {
    if v == 0 {
        return 0;
    }
    if v == max {
        return system_tasks_max();
    }
    system_tasks_max()
        .checked_mul(v)
        .map_or(u64::MAX, |m| m / max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory() {
        let p = physical_memory();
        let ps = page_size() as u64;
        assert!(p > 0 && p < u64::MAX && p % ps == 0);
        for (v, max, expected) in [
            (0, 100, 0),
            (100, 100, p),
            (200, 100, p * 2),
            (0, 1, 0),
            (1, 1, p),
            (2, 1, p * 2),
            (2, 2, p),
            (4, 2, p * 2),
            (u32::MAX.into(), u32::MAX.into(), p),
        ] {
            assert_eq!(physical_memory_scale(v, max), expected);
        }
        // Rounded down to a whole page.
        assert!(physical_memory_scale(50, 100).abs_diff(p / 2) <= ps / 2);
        assert_eq!(physical_memory_scale(u64::MAX / 4, u64::MAX), u64::MAX);
    }

    #[test]
    fn tasks() {
        let t = system_tasks_max();
        assert!(t > 0 && t < u64::MAX);
        for (v, max, expected) in [
            (0, 100, 0),
            (100, 100, t),
            (1, 1, t),
            (2, 1, 2 * t),
            (1, 2, t / 2),
            (2, 2, t),
            (3, 2, 3 * t / 2),
            (4, 2, t * 2),
            (u64::from(u32::MAX - 1) / 2, u64::from(u32::MAX - 1), t / 2),
        ] {
            assert_eq!(system_tasks_max_scale(v, max), expected);
        }
        assert_eq!(system_tasks_max_scale(u64::MAX / 4, u64::MAX), u64::MAX);
    }
}
