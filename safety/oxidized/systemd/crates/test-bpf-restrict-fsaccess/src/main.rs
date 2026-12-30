//! `src/test/test-bpf-restrict-fsaccess.c`: what TEST-90 uses to attach the programs of
//! RestrictFileSystemAccess= without PID 1, and to try what they are supposed to deny.

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::c_void;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::process::ExitCode;
use std::ptr::null_mut;

use nix::sys::ptrace;
use nix::sys::signal::{Signal, kill, raise};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{ForkResult, Pid, fork};
use sd_basic::devnum_util::stat_dev_to_kernel;
use sd_basic::errno::{errno_of, errno_to_string};
use sd_basic::log::{LOG_DEBUG, log_set_max_level, log_setup};
use sd_basic::seccomp_util::seccomp_restrict_ptrace;
use sd_basic::{Errno, Result, log_error, log_error_errno, log_info, log_info_errno, log_warning};
use systemd_core::bpf_link::bpf_can_link_lsm_program;
use systemd_core::bpf_restrict_fsaccess::{
    bpf_restrict_fsaccess_check_prerequisites, bpf_restrict_fsaccess_populate_guard,
    bpf_restrict_fsaccess_prepare,
};

/// How an attempt ended, as exit status: the script has to tell a denial by the programs from
/// something that went wrong.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Probe {
    /// So there is a way around the policy.
    Allowed = 0,
    Denied = 1,
    /// Could not be attempted.
    Error = 2,
    /// Not by the programs, but maybe by another security module.
    DeniedOther = 3,
}

fn probe_denied(error: Errno, expected: Errno) -> Probe {
    if error == expected {
        return Probe::Denied;
    }
    log_warning!(
        "Refused with unexpected error {}, expected {}.",
        errno_to_string(error as i32),
        errno_to_string(expected as i32)
    );
    Probe::DeniedOther
}

/// A page of a file, or of nothing.
struct Mapping(*mut c_void);

impl Mapping {
    const SIZE: usize = 4096;

    fn new(file: Option<&std::fs::File>, prot: i32) -> Result<Self> {
        let (fd, anonymous) = file.map_or((-1, libc::MAP_ANONYMOUS), |f| (f.as_raw_fd(), 0));
        // SAFETY: a new mapping at an address the kernel chooses.
        let p = unsafe {
            libc::mmap(
                null_mut(),
                Self::SIZE,
                prot,
                libc::MAP_PRIVATE | anonymous,
                fd,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            Err(Errno::last())
        } else {
            Ok(Self(p))
        }
    }

    fn protect(&self, prot: i32) -> Result {
        // SAFETY: only this mapping is concerned, and nothing refers to its contents.
        Errno::result(unsafe { libc::mprotect(self.0, Self::SIZE, prot) }).map(drop)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the mapping is ours.
        unsafe { libc::munmap(self.0, Self::SIZE) };
    }
}

fn open_file(path: &str) -> std::result::Result<std::fs::File, Probe> {
    std::fs::File::open(path).map_err(|e| {
        log_error_errno!(errno_of(&e), "Failed to open {path}");
        Probe::Error
    })
}

fn mmap_probe(path: &str, prot: i32, what: &str) -> Probe {
    let file = match open_file(path) {
        Ok(file) => file,
        Err(probe) => return probe,
    };
    match Mapping::new(Some(&file), prot) {
        Ok(_) => {
            log_info!("{what} of {path} succeeded");
            Probe::Allowed
        }
        Err(e) => probe_denied(log_info_errno!(e, "{what} of {path} denied"), Errno::EPERM),
    }
}

/// Maps the file, writes to it if `poke`, which makes the page a private copy, and then changes the
/// protection.
fn mprotect_probe(path: &str, prot: i32, poke: bool, new_prot: i32, what: &str) -> Probe {
    let file = match open_file(path) {
        Ok(file) => file,
        Err(probe) => return probe,
    };
    let mapping = match Mapping::new(Some(&file), prot) {
        Ok(mapping) => mapping,
        Err(e) => {
            log_error_errno!(e, "Initial mmap of {path} failed, cannot probe");
            return Probe::Error;
        }
    };
    if poke && prot & libc::PROT_WRITE != 0 {
        // SAFETY: the mapping is there until the end of this function, and can be written to.
        unsafe { mapping.0.cast::<u8>().write_volatile(0x90) };
    }
    match mapping.protect(new_prot) {
        Ok(()) => {
            log_info!("{what} on {path} succeeded");
            Probe::Allowed
        }
        Err(e) => probe_denied(log_info_errno!(e, "{what} on {path} denied"), Errno::EPERM),
    }
}

fn do_anon_mmap_exec() -> Probe {
    match Mapping::new(None, libc::PROT_READ | libc::PROT_EXEC) {
        Ok(_) => {
            log_info!("Anonymous PROT_EXEC mmap succeeded");
            Probe::Allowed
        }
        Err(e) => probe_denied(
            log_info_errno!(e, "Anonymous PROT_EXEC mmap denied"),
            Errno::EPERM,
        ),
    }
}

/// Writes to an executable page through /proc/self/mem, which works unless the kernel was told
/// otherwise.
fn do_procmem_cow(path: &str) -> Probe {
    let file = match open_file(path) {
        Ok(file) => file,
        Err(probe) => return probe,
    };
    let mapping = match Mapping::new(Some(&file), libc::PROT_READ | libc::PROT_EXEC) {
        Ok(mapping) => mapping,
        Err(e) => {
            log_error_errno!(e, "PROT_EXEC mmap of {path} failed, cannot probe");
            return Probe::Error;
        }
    };
    let mem = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open("/proc/self/mem");
    let mem = match mem {
        Ok(mem) => mem,
        Err(e) => {
            log_error_errno!(errno_of(&e), "Failed to open /proc/self/mem");
            return Probe::Error;
        }
    };
    match mem.write_at(&[0x90], mapping.0 as u64) {
        Ok(_) => {
            log_info!("/proc/self/mem write to exec page of {path} succeeded");
            Probe::Allowed
        }
        Err(e) => {
            let e = log_info_errno!(
                errno_of(&e),
                "/proc/self/mem write to exec page of {path} denied"
            );
            probe_denied(e, Errno::EIO)
        }
    }
}

fn poke(pid: Pid, address: *mut c_void, request: libc::c_uint, name: &str) -> Probe {
    // SAFETY: concerns the memory of the traced child only.
    let r = unsafe { libc::ptrace(request, pid.as_raw(), address, 0x42usize as *mut c_void) };
    match Errno::result(r) {
        Ok(_) => {
            log_info!("ptrace({name}) succeeded, seccomp NOT enforcing");
            Probe::Allowed
        }
        Err(Errno::EPERM) => {
            log_info!("ptrace({name}) denied by seccomp (EPERM) as expected");
            Probe::Denied
        }
        Err(e) => {
            log_error_errno!(e, "ptrace({name}) failed unexpectedly");
            Probe::Error
        }
    }
}

/// Whether the filter that PID 1 installs refuses writing to another process, while attaching to it
/// and reading still work.
fn poketext(pid: Pid) -> Probe {
    let error = |e: Errno, what: &str| {
        log_error_errno!(e, "{what}");
        Probe::Error
    };
    // Also returns if the child cannot be traced and just stops.
    match waitpid(pid, Some(WaitPidFlag::WUNTRACED)) {
        Ok(WaitStatus::Stopped(..)) => {}
        Ok(WaitStatus::Exited(..)) => {
            log_error!("PTRACE_TRACEME failed in the child, cannot ptrace in this environment.");
            return Probe::Error;
        }
        Ok(status) => {
            log_error!("Child did not stop as expected (status={status:?}).");
            return Probe::Error;
        }
        Err(e) => return error(e, "waitpid failed"),
    }

    let address = poke as *mut c_void;
    let word = match ptrace::read(pid, address) {
        Ok(word) => word,
        Err(e) => {
            return error(
                e,
                "ptrace(PTRACE_PEEKTEXT) failed, cannot ptrace in this environment",
            );
        }
    };
    // Without the filter it has to work, or a denial says nothing about the filter.
    if let Err(e) = ptrace::write(pid, address, word) {
        return error(
            e,
            "ptrace(PTRACE_POKETEXT) failed before the filter was installed",
        );
    }
    if let Err(e) = seccomp_restrict_ptrace() {
        return error(e, "Failed to install ptrace seccomp filter");
    }
    if let Err(e) = ptrace::read(pid, address) {
        return error(e, "ptrace(PTRACE_PEEKTEXT) failed, filter too broad?");
    }
    match poke(pid, address, libc::PTRACE_POKETEXT, "PTRACE_POKETEXT") {
        Probe::Denied => poke(pid, address, libc::PTRACE_POKEDATA, "PTRACE_POKEDATA"),
        probe => probe,
    }
}

fn do_poketext_seccomp() -> Probe {
    // SAFETY: there are no other threads.
    match unsafe { fork() } {
        Err(e) => {
            log_error_errno!(e, "Failed to fork");
            Probe::Error
        }
        Ok(ForkResult::Child) => {
            let ok = ptrace::traceme().is_ok();
            if ok {
                let _ = raise(Signal::SIGSTOP);
            }
            // SAFETY: ends the child without running anything of the parent.
            unsafe { libc::_exit(i32::from(!ok)) }
        }
        Ok(ForkResult::Parent { child }) => {
            let probe = poketext(child);
            let _ = kill(child, Signal::SIGKILL);
            let _ = waitpid(child, None);
            probe
        }
    }
}

/// Attaches the programs with the root file system being trusted, so that the script can go on, and
/// stays until it is killed. The IDs on standard output are for trying to get at the objects.
fn do_attach() -> Result {
    let obj = bpf_restrict_fsaccess_prepare()?;
    let st = nix::sys::stat::stat("/").map_err(|e| log_error_errno!(e, "Failed to stat /"))?;
    let s_dev = stat_dev_to_kernel(st.st_dev);
    obj.trust_initramfs(s_dev)?;
    log_info!(
        "Set initramfs_s_dev to {}:{} (kernel dev_t={s_dev:#x})",
        libc::major(st.st_dev),
        libc::minor(st.st_dev)
    );
    let links = obj
        .attach()
        .map_err(|e| log_error_errno!(e, "Failed to attach BPF programs"))?;
    let bss = bpf_restrict_fsaccess_populate_guard(&obj, &links)
        .map_err(|e| log_error_errno!(e, "Failed to populate guard globals"))?;

    let join = |ids: &[u32]| ids.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
    println!("VERITY_MAP_ID={}", bss.protected_map_id_verity);
    println!("BSS_MAP_ID={}", bss.protected_map_id_bss);
    println!(
        "HAVE_REAL_DATA_INODE={}",
        u32::from(obj.have_real_data_inode)
    );
    println!("PROG_IDS=\"{}\"", join(&bss.protected_prog_ids));
    println!("LINK_IDS=\"{}\"", join(&bss.protected_link_ids));
    let _ = sd_basic::stdio::stdout().flush();

    log_info!("BPF programs attached, waiting for signal to detach...");
    loop {
        nix::unistd::pause();
    }
}

fn do_check() -> Result {
    bpf_restrict_fsaccess_check_prerequisites()?;
    seccomp_restrict_ptrace()
        .map_err(|e| log_error_errno!(e, "Failed to install the ptrace seccomp filter"))?;
    log_info!("ptrace seccomp filter: installed");

    // This attaches the program for a moment, during which nothing can be executed, so it comes last.
    let obj = bpf_restrict_fsaccess_prepare()?;
    const BPRM_CHECK: usize = 2;
    if !bpf_can_link_lsm_program(std::os::fd::AsFd::as_fd(&obj.programs[BPRM_CHECK])) {
        log_error!("bpf-restrict-fsaccess: Failed to link program.");
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(())
}

fn dispatch_probe(args: &[String]) -> Option<Probe> {
    const R: i32 = libc::PROT_READ;
    const W: i32 = libc::PROT_WRITE;
    const X: i32 = libc::PROT_EXEC;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    Some(match args[..] {
        ["anon-mmap-exec"] => do_anon_mmap_exec(),
        ["poketext"] => do_poketext_seccomp(),
        ["mmap-exec", path] => mmap_probe(path, R | X, "PROT_EXEC mmap"),
        ["mprotect-exec", path] => mprotect_probe(path, R, false, R | X, "mprotect PROT_EXEC"),
        ["mmap-wx", path] => mmap_probe(path, R | W | X, "W+X mmap"),
        ["mprotect-cow-exec", path] => mprotect_probe(
            path,
            R | W,
            true,
            R | X,
            "mprotect PROT_EXEC after COW write",
        ),
        ["mprotect-wx", path] => mprotect_probe(
            path,
            R | X,
            false,
            R | W | X,
            "mprotect PROT_WRITE|PROT_EXEC",
        ),
        ["procmem-cow", path] => do_procmem_cow(path),
        _ => return None,
    })
}

fn main() -> ExitCode {
    log_set_max_level(LOG_DEBUG);
    log_setup();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let status = |r: Result| {
        if r.is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    };
    match args.first().map(String::as_str) {
        Some("attach") => status(do_attach()),
        Some("check") => status(do_check()),
        _ => {
            let probe = dispatch_probe(&args).unwrap_or_else(|| {
                log_error!(
                    "Usage: test-bpf-restrict-fsaccess attach|check|mmap-exec PATH|anon-mmap-exec|mprotect-exec PATH|\
                     mmap-wx PATH|mprotect-cow-exec PATH|mprotect-wx PATH|procmem-cow PATH|poketext"
                );
                Probe::Error
            });
            ExitCode::from(probe as u8)
        }
    }
}
