use crate::capability_util::have_effective_cap;
use crate::fileio::read_one_line_file;
use crate::process_util::{is_main_thread, prctl_with_address, proc_set_comm};
use crate::{Errno, Result, errno};
use std::ffi::{CStr, CString};
use std::sync::Mutex;

const TASK_COMM_LEN: usize = 16;
const CAP_SYS_RESOURCE: u32 = 24;

unsafe extern "C" {
    static mut program_invocation_name: *mut libc::c_char;
    static mut program_invocation_short_name: *mut libc::c_char;
}

/// Whether we were invoked under a name that contains `token`.
pub fn invoked_as(argv0: &str, token: &str) -> bool {
    !token.is_empty() && crate::path_util::last_path_component(argv0).contains(token)
}

/// `program_invocation_short_name`, which is argv[0] without the directory at first.
pub fn get_program_name() -> String {
    get_program_name_bytes().map_or_else(
        || "systemd".to_owned(),
        |name| String::from_utf8_lossy(&name).into_owned(),
    )
}

/// As it is, which may be no UTF-8, and `None` if there is none.
pub fn get_program_name_bytes() -> Option<Vec<u8>> {
    // SAFETY: glibc sets it before main(), and only the functions below and programs that use our libraries write to it.
    let name = unsafe { program_invocation_short_name };
    // SAFETY: whoever sets it lets it point to a terminated string that stays.
    (!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }.to_bytes().to_vec())
}

/// Changes what we call ourselves in messages, but not what others see.
pub fn set_program_name(name: &'static CStr) {
    // SAFETY: the string lives forever, and nobody writes to it.
    unsafe { program_invocation_short_name = name.as_ptr().cast_mut() };
}

/// Whether we are a service or generator, and not just one of its children, by $SYSTEMD_EXEC_PID.
pub fn invoked_by_systemd() -> bool {
    // Remembered since our children are in the same situation, with another PID.
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| match crate::env_util::getenv("SYSTEMD_EXEC_PID") {
        None => false,
        // For testing.
        Some(e) if e == "*" => true,
        Some(e) => match crate::parse_util::parse_pid(&e) {
            Ok(pid) => pid == std::process::id() as i32,
            Err(e2) => {
                crate::log_debug_errno!(e2, "Failed to parse \"SYSTEMD_EXEC_PID={e}\", ignoring");
                false
            }
        },
    })
}

/// The memory of argv[], as the kernel remembers it.
pub fn argv_area() -> Option<(usize, usize)> {
    let stat = read_one_line_file("/proc/self/stat").ok()?;
    // Fields 48 and 49 of proc_pid_stat(5); what follows the comm field starts with the third.
    let mut fields = stat[stat.rfind(')')? + 1..]
        .split_ascii_whitespace()
        .skip(48 - 3);
    let start = fields.next()?.parse().ok()?;
    let end = fields.next()?.parse().ok()?;
    (start != 0 && end > start).then_some((start, end))
}

struct ArgvMapping {
    address: usize,
    size: usize,
    unusable: bool,
}

/// Points the kernel to a new argv[], so that /proc/self/cmdline has the full name.
fn update_argv(name: &CStr) -> Result {
    static MM: Mutex<ArgvMapping> = Mutex::new(ArgvMapping {
        address: 0,
        size: 0,
        unusable: false,
    });
    let mut mm = MM.lock().unwrap_or_else(|e| e.into_inner());
    if mm.unusable {
        return Ok(());
    }
    mm.unusable = true;
    let privileged = have_effective_cap(CAP_SYS_RESOURCE)
        .map_err(|e| log_debug_errno!(e, "Failed to check if we have enough privileges"))?;
    if !privileged {
        log_debug!("Skipping PR_SET_MM, as we don't have privileges.");
        return Err(Errno::EPERM);
    }

    let bytes = name.to_bytes_with_nul();
    let set = |what: libc::c_int, address: usize| {
        // SAFETY: the kernel only remembers the address, and checks that something is mapped there.
        unsafe { prctl_with_address(libc::PR_SET_MM, what as u64, address as u64, 0, 0).map(drop) }
    };
    if mm.size < bytes.len() {
        // SAFETY: plain query.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let size = bytes.len().next_multiple_of(page);
        // SAFETY: a new anonymous mapping, at an address the kernel chooses, replaces nothing.
        let nn = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if nn == libc::MAP_FAILED {
            return Err(log_debug_errno!(Errno::last(), "mmap() failed"));
        }
        // SAFETY: the new mapping is writable and at least as long as the name.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), nn.cast(), bytes.len()) };
        let address = nn as usize;
        let end = address + bytes.len();
        match set(libc::PR_SET_MM_ARG_START, address) {
            Ok(()) => {
                if let Err(e) = set(libc::PR_SET_MM_ARG_END, end) {
                    log_debug_errno!(e, "PR_SET_MM_ARG_END failed, proceeding without");
                }
            }
            Err(e) if errno::errno_is_privilege(e) => {
                return Err(log_debug_errno!(e, "PR_SET_MM_ARG_START failed"));
            }
            Err(e) => {
                // The kernel wants start <= end at any time, so the end may have to move first.
                log_debug_errno!(
                    e,
                    "PR_SET_MM_ARG_START failed, attempting PR_SET_MM_ARG_END hack"
                );
                if let Err(e) = set(libc::PR_SET_MM_ARG_END, end) {
                    log_debug_errno!(e, "PR_SET_MM_ARG_END hack failed, proceeding without");
                    // SAFETY: nobody uses the new mapping.
                    unsafe { libc::munmap(address as *mut _, size) };
                    return Err(e);
                }
                if let Err(e) = set(libc::PR_SET_MM_ARG_START, address) {
                    return Err(log_debug_errno!(
                        e,
                        "PR_SET_MM_ARG_START still failed, proceeding without"
                    ));
                }
            }
        }
        if mm.address != 0 {
            // SAFETY: the kernel refers to the new mapping now.
            unsafe { libc::munmap(mm.address as *mut _, mm.size) };
        }
        mm.address = address;
        mm.size = size;
    } else {
        // SAFETY: our own writable mapping of this size, which only the holder of the lock touches.
        let memory = unsafe { std::slice::from_raw_parts_mut(mm.address as *mut u8, mm.size) };
        memory.fill(0);
        memory[..bytes.len()].copy_from_slice(bytes);
        if let Err(e) = set(libc::PR_SET_MM_ARG_END, mm.address + bytes.len()) {
            log_debug_errno!(e, "PR_SET_MM_ARG_END failed, proceeding without");
        }
    }
    mm.unusable = false;
    Ok(())
}

/// Changes the name that ps and top show: `comm`, and with it argv[0] unless `invocation` says
/// otherwise. Returns false if it had to be truncated, which happens beyond 15 characters. The
/// arguments vanish from `std::env::args()` too, so read them before.
pub fn rename_process_full(comm: &str, invocation: Option<&str>) -> Result<bool> {
    if comm.is_empty() || comm.contains('\0') {
        return Err(Errno::EINVAL);
    }
    if !is_main_thread() {
        return Err(Errno::EPERM);
    }
    if let Err(e) = proc_set_comm(comm) {
        log_debug_errno!(e, "PR_SET_NAME failed");
    }
    let mut truncated = comm.len() >= TASK_COMM_LEN;

    let invocation = invocation.filter(|i| !i.is_empty()).unwrap_or(comm);
    let name = CString::new(invocation).map_err(|_e| Errno::EINVAL)?;
    let bytes = name.to_bytes();
    let area = argv_area();

    // SAFETY: glibc sets it before main(), and nobody writes to it afterwards.
    let argv0 = unsafe { program_invocation_name };
    if !argv0.is_null() {
        // SAFETY: argv[0], which the kernel terminates and which is never freed.
        let k = unsafe { CStr::from_ptr(argv0) }.count_bytes();
        // SAFETY: the memory of argv[] is writable, and only pointers that nobody follows in the
        // meantime refer to it, since this is the main thread.
        let old = unsafe { std::slice::from_raw_parts_mut(argv0.cast::<u8>(), k) };
        let n = k.min(bytes.len());
        old[..n].copy_from_slice(&bytes[..n]);
        old[n..].fill(0);
        truncated |= bytes.len() > k;
        let short = old[..n]
            .iter()
            .rposition(|b| *b == b'/')
            .map_or(0, |i| i + 1);
        // SAFETY: only the main thread changes what the program is called, and that is us.
        unsafe { program_invocation_short_name = argv0.wrapping_add(short) };

        if let Some((start, end)) = area
            && start == argv0 as usize
            && start + k + 1 < end
        {
            // SAFETY: the kernel says that argv[] goes from `start` to `end`, all of it writable.
            unsafe { std::ptr::write_bytes(argv0.wrapping_add(k + 1), 0, end - start - k - 1) };
        }
    }
    let _ = update_argv(&name);
    Ok(!truncated)
}

pub fn rename_process(comm: &str) -> Result<bool> {
    rename_process_full(comm, None)
}

#[cfg(test)]
#[path = "tests/argv_util.rs"]
mod tests;
