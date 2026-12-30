use crate::errno::set;
use crate::util::{number, sys, File};
use core::ffi::{c_char, c_int, c_long};

const _SC_SIGSTKSZ: c_int = 250;

unsafe fn limit(what: libc::__rlimit_resource_t) -> c_long {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    crate::calls::getrlimit(what, &raw mut l);
    if l.rlim_cur == libc::RLIM_INFINITY {
        -1
    } else {
        l.rlim_cur as c_long
    }
}

/// How many processors a list like `0-3,8` has.
unsafe fn processors(path: *const c_char) -> Option<c_long> {
    let file = File::read(path, 1 << 16)?;
    let mut n = 0;
    for range in file.as_bytes().trim_ascii().split(|c| *c == b',') {
        let mut ends = range.splitn(2, |c| *c == b'-').map(number);
        let first = ends.next()??;
        let last = match ends.next() {
            Some(l) => l?,
            None => first,
        };
        n += (last.checked_sub(first)? + 1) as c_long;
    }
    (n > 0).then_some(n)
}

/// Those that this process may use, as glibc does it for lack of `/sys`.
unsafe fn allowed() -> c_long {
    let mut set = [0_u64; 1024 / 8];
    let r = sys!(
        libc::SYS_sched_getaffinity,
        0,
        size_of_val(&set),
        set.as_mut_ptr()
    );
    if r < 0 {
        return 1;
    }
    set.iter()
        .map(|w| w.count_ones() as c_long)
        .sum::<c_long>()
        .max(1)
}

#[no_mangle]
pub unsafe extern "C" fn sysconf(what: c_int) -> c_long {
    let memory = || {
        let mut i: libc::sysinfo = core::mem::zeroed();
        crate::calls::sysinfo(&raw mut i);
        i
    };
    match what {
        libc::_SC_PAGESIZE => 4096,
        libc::_SC_CLK_TCK => 100,
        libc::_SC_NPROCESSORS_ONLN => {
            processors(c"/sys/devices/system/cpu/online".as_ptr()).unwrap_or_else(|| allowed())
        }
        libc::_SC_NPROCESSORS_CONF => {
            processors(c"/sys/devices/system/cpu/possible".as_ptr()).unwrap_or_else(|| allowed())
        }
        libc::_SC_PHYS_PAGES => {
            let i = memory();
            (i.totalram as u128 * u128::from(i.mem_unit) / 4096) as c_long
        }
        libc::_SC_AVPHYS_PAGES => {
            let i = memory();
            (i.freeram as u128 * u128::from(i.mem_unit) / 4096) as c_long
        }
        // A quarter of the stack, and at least what Linux always had.
        libc::_SC_ARG_MAX => match limit(libc::RLIMIT_STACK) {
            l if l < 0 => c_long::MAX / 4,
            l => (l / 4).max(131_072),
        },
        libc::_SC_OPEN_MAX => limit(libc::RLIMIT_NOFILE),
        libc::_SC_CHILD_MAX => limit(libc::RLIMIT_NPROC),
        libc::_SC_NGROUPS_MAX => 65_536,
        libc::_SC_HOST_NAME_MAX => 64,
        libc::_SC_LOGIN_NAME_MAX => 256,
        libc::_SC_TTY_NAME_MAX => 32,
        libc::_SC_IOV_MAX => 1024,
        libc::_SC_SYMLOOP_MAX => -1,
        libc::_SC_GETPW_R_SIZE_MAX | libc::_SC_GETGR_R_SIZE_MAX => 1024,
        libc::_SC_THREAD_STACK_MIN | libc::_SC_MINSIGSTKSZ => (libc::PTHREAD_STACK_MIN as c_long)
            .max(crate::start::aux(libc::AT_MINSIGSTKSZ) as c_long),
        _SC_SIGSTKSZ => 65_536,
        libc::_SC_RTSIG_MAX => 32,
        libc::_SC_THREAD_KEYS_MAX => crate::thread::KEYS as c_long,
        libc::_SC_THREAD_DESTRUCTOR_ITERATIONS => crate::thread::ITERATIONS as c_long,
        libc::_SC_JOB_CONTROL | libc::_SC_SAVED_IDS => 1,
        libc::_SC_VERSION
        | libc::_SC_CLOCK_SELECTION
        | libc::_SC_CPUTIME
        | libc::_SC_FSYNC
        | libc::_SC_MAPPED_FILES
        | libc::_SC_MEMLOCK
        | libc::_SC_MEMLOCK_RANGE
        | libc::_SC_MEMORY_PROTECTION
        | libc::_SC_MESSAGE_PASSING
        | libc::_SC_MONOTONIC_CLOCK
        | libc::_SC_PRIORITY_SCHEDULING
        | libc::_SC_READER_WRITER_LOCKS
        | libc::_SC_REALTIME_SIGNALS
        | libc::_SC_THREAD_ATTR_STACKSIZE
        | libc::_SC_THREAD_CPUTIME
        | libc::_SC_THREADS
        | libc::_SC_TIMEOUTS
        | libc::_SC_TIMERS => 200_809,
        _ => {
            set(libc::EINVAL);
            -1
        }
    }
}

#[no_mangle]
pub extern "C" fn getpagesize() -> c_int {
    4096
}

#[no_mangle]
pub unsafe extern "C" fn getdtablesize() -> c_int {
    c_int::try_from(limit(libc::RLIMIT_NOFILE)).unwrap_or(c_int::MAX)
}

#[no_mangle]
pub extern "C" fn gnu_get_libc_version() -> *const c_char {
    // Rust's library asks before it relies on posix_spawn() telling about errors.
    c"2.44".as_ptr()
}

#[no_mangle]
pub unsafe extern "C" fn getloadavg(out: *mut f64, n: c_int) -> c_int {
    let mut i: libc::sysinfo = core::mem::zeroed();
    crate::calls::sysinfo(&raw mut i);
    let n = n.clamp(0, 3);
    for (k, load) in i.loads.iter().enumerate().take(n as usize) {
        // Fixed point, with 16 bits behind it.
        *out.add(k) = f64::from((load >> 16) as u32) + f64::from(*load as u16) / 65_536.0;
    }
    n
}
