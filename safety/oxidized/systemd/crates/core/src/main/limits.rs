//! Resource limits, core dumps, and the CPUs and memory we may use.

use sd_basic::constants::{DEFAULT_UNIX_MAX_DGRAM_QLEN, HIGH_RLIMIT_MEMLOCK};
use sd_basic::coredump_util::disable_coredumps;
use sd_basic::cpu_set_util::cpu_set_to_range_string;
use sd_basic::errno::{errno_is_fs_write_refused, errno_is_not_supported};
use sd_basic::fd_util::read_nr_open;
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::limits_util::physical_memory_scale;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::numa_util::{apply_numa_policy, numa_policy_get_type};
use sd_basic::rlimit_util::{getrlimit, rlimit_make_const, setrlimit, setrlimit_closest};
use sd_basic::sysctl_util::{sysctl_read_uint64, sysctl_write};
use sd_basic::{
    Errno, log_debug, log_debug_errno_field, log_full_errno, log_warning_errno,
    log_warning_errno_field,
};

use crate::arguments::Arguments;
use crate::{Systemd, is_pid1};

/// The kernel only accepts multiples of the size of a word, and has a maximum for the size of the
/// table in bytes.
const NR_OPEN_MINIMUM: u32 = usize::BITS;
const NR_OPEN_MAXIMUM: u32 = (i32::MAX as u32) & !(usize::BITS - 1);

fn write_failure_level(e: Errno) -> i32 {
    if errno_is_fs_write_refused(e) {
        LOG_DEBUG
    } else {
        LOG_WARNING
    }
}

/// Descriptors are accounted for as memory these days, so the two limits for the whole system only
/// get in the way of the one that matters, RLIMIT_NOFILE.
pub fn bump_file_max_and_nr_open() {
    if let Err(e) = sysctl_write("fs/file-max", &i64::MAX.to_string()) {
        log_full_errno!(
            write_failure_level(e),
            e,
            "Failed to bump fs.file-max, ignoring"
        );
    }

    // The maximum is hardcoded in the kernel, and might change.
    let mut v = NR_OPEN_MAXIMUM;
    while v >= NR_OPEN_MINIMUM {
        if read_nr_open() >= v {
            log_debug!("Skipping bump, value is already larger.");
            break;
        }
        match sysctl_write("fs/nr_open", &v.to_string()) {
            Ok(()) => {
                log_debug!("Successfully bumped fs.nr_open to {v}");
                break;
            }
            Err(Errno::EINVAL) => log_debug!("Couldn't write fs.nr_open as {v}, halving it."),
            Err(e) => {
                log_full_errno!(
                    write_failure_level(e),
                    e,
                    "Failed to bump fs.nr_open, ignoring"
                );
                break;
            }
        }
        v /= 2;
    }
}

/// The kernel's default of 16 is too low. This happens early so that it applies to all sockets of
/// ours, including the one for notifications.
pub fn bump_unix_max_dgram_qlen() {
    match sysctl_read_uint64("net/unix/max_dgram_qlen") {
        Err(e) => {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(
                level,
                e,
                "Failed to read AF_UNIX datagram queue length, ignoring"
            );
        }
        Ok(v) if v >= DEFAULT_UNIX_MAX_DGRAM_QLEN.into() => {}
        Ok(_) => {
            if let Err(e) = sysctl_write(
                "net/unix/max_dgram_qlen",
                &DEFAULT_UNIX_MAX_DGRAM_QLEN.to_string(),
            ) {
                log_full_errno!(
                    write_failure_level(e),
                    e,
                    "Failed to bump AF_UNIX datagram queue length, ignoring"
                );
            }
        }
    }
}

impl Systemd {
    pub fn save_rlimits(&mut self) {
        match getrlimit(libc::RLIMIT_NOFILE) {
            Ok(rl) => self.saved_rlimit_nofile = rl,
            Err(e) => {
                log_warning_errno!(e, "Reading RLIMIT_NOFILE failed, ignoring");
            }
        }
        match getrlimit(libc::RLIMIT_MEMLOCK) {
            Ok(rl) => self.saved_rlimit_memlock = rl,
            Err(e) => {
                log_warning_errno!(e, "Reading RLIMIT_MEMLOCK failed, ignoring");
            }
        }
    }

    /// All the way to what the kernel allows, but only for ourselves.
    pub fn bump_rlimit_nofile(&self) {
        let nr = libc::rlim_t::from(read_nr_open());
        bump_rlimit(
            libc::RLIMIT_NOFILE,
            "RLIMIT_NOFILE",
            &self.saved_rlimit_nofile,
            nr,
        );
    }

    /// Some BPF maps, which IPAddressAllow= needs, count against it even with CAP_IPC_LOCK. An eighth
    /// of the memory is an arbitrary value.
    pub fn bump_rlimit_memlock(&self) {
        let mm = physical_memory_scale(1, 8).max(HIGH_RLIMIT_MEMLOCK);
        bump_rlimit(
            libc::RLIMIT_MEMLOCK,
            "RLIMIT_MEMLOCK",
            &self.saved_rlimit_memlock,
            mm,
        );
    }
}

/// Never lowers what we inherited.
fn bump_rlimit(resource: u32, name: &str, saved: &libc::rlimit, wanted: libc::rlim_t) {
    if saved.rlim_max >= wanted && saved.rlim_cur >= wanted {
        log_debug!("{name} is already as high or higher than we need it, not bumping.");
        return;
    }
    let new = libc::rlimit {
        rlim_cur: saved.rlim_cur.max(wanted),
        rlim_max: saved.rlim_max.max(wanted),
    };
    if let Err(e) = setrlimit_closest(resource, &new) {
        log_warning_errno!(e, "Setting {name} failed, ignoring");
    }
}

pub fn initialize_coredump(skip_setup: bool) {
    if !is_pid1() {
        return;
    }
    // Handlers like systemd-coredump honour the limit, and shall process those of services.
    if let Err(e) = setrlimit(libc::RLIMIT_CORE, &rlimit_make_const(libc::RLIM_INFINITY)) {
        log_warning_errno!(e, "Failed to set RLIMIT_CORE");
    }
    // Nothing is stored until systemd-coredump is enabled, unless the kernel command line says so.
    if !skip_setup {
        disable_coredumps();
    }
}

pub fn initialize_core_pattern(args: &Arguments, skip_setup: bool) {
    let Some(pattern) = &args.early_core_pattern else {
        return;
    };
    if skip_setup || !is_pid1() {
        return;
    }
    let path = "/proc/sys/kernel/core_pattern";
    if let Err(e) = write_string_file(path, pattern, WriteStringFileFlags::DISABLE_BUFFER) {
        log_warning_errno!(e, "Failed to write '{pattern}' to {path}, ignoring");
    }
}

pub fn update_cpu_affinity(args: &Arguments, skip_setup: bool) {
    if skip_setup || !args.cpu_affinity.is_set() {
        return;
    }
    log_debug!(
        "Setting CPU affinity to {{{}}}.",
        cpu_set_to_range_string(&args.cpu_affinity)
    );
    let words = args.cpu_affinity.words();
    // SAFETY: the kernel reads the mask of the given size.
    let r = unsafe { libc::sched_setaffinity(0, size_of_val(words), words.as_ptr().cast()) };
    if let Err(e) = Errno::result(r) {
        log_warning_errno!(e, "Failed to set CPU affinity, ignoring");
    }
}

pub fn update_numa_policy(args: &Arguments, skip_setup: bool) {
    let Some(policy) = numa_policy_get_type(&args.numa_policy).filter(|_| !skip_setup) else {
        return;
    };
    let nodes = cpu_set_to_range_string(&args.numa_policy.nodes);
    log_debug!("Setting NUMA policy to {policy}, with nodes {{{nodes}}}.");

    match apply_numa_policy(&args.numa_policy) {
        Ok(()) => {}
        Err(Errno::ENOSYS) => {
            log_debug_errno_field!(Errno::ENOSYS, "NUMA support not available, ignoring.");
        }
        Err(e) if errno_is_not_supported(e) => {
            log_warning_errno_field!(e, "NUMA policy not supported by kernel, ignoring.");
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to set NUMA memory policy, ignoring");
        }
    }
}
