use crate::architecture::{ARCHITECTURE_SECONDARY, Architecture, native_architecture};
use crate::argv_util::rename_process;
use crate::capability_util::{CAP_IPC_LOCK, have_effective_cap};
use crate::cgroup_util::{cg_get_path, cg_is_threaded};
use crate::errno::{errno_is_not_supported, errno_is_privilege};
use crate::escape::{
    ShellEscapeFlags, XEscapeFlags, cescape_char, escape_non_printable_full, quote_command_line,
};
use crate::fd_util::{
    close_all_fds, fd_cloexec_many, make_null_stdio, pack_fds, rearrange_stdio,
    stdio_disable_nonblock,
};
use crate::fileio::{
    LONG_LINE_MAX, WriteStringFileFlags, get_proc_field, read_nul_string, read_one_line_file,
    read_virtual_file, write_string_file,
};
use crate::fs_util::readlink_malloc;
use crate::io_util::{loop_read, loop_write};
use crate::locale_util::is_locale_utf8;
use crate::log::{
    LOG_DEBUG, LOG_ERR, LOG_WARNING, log_close, log_forget_fds, log_open, log_set_open_when_needed,
    log_settle_target,
};
use crate::namespace_util::{NamespaceEnterFlags, NamespaceFds, namespace_enter_full};
use crate::nulstr_util::strv_parse_nulstr_full;
use crate::parse_util::{
    oom_score_adjust_is_valid, parse_mode, parse_pid, safe_atoi, safe_atou64, safe_atou64_full,
};
use crate::pidfd_util::{pidfd_get_ppid, pidfd_get_uid, reset_cached_pidfd_id};
use crate::pidref::{
    PidRef, pidref_equal, pidref_is_remote, pidref_is_self, pidref_is_set, pidref_kill,
    pidref_set_pid, pidref_set_pidfd_consume, pidref_set_self, pidref_verify,
    pidref_wait_for_terminate, waitid_status,
};
use crate::signal_util::{
    reset_all_signal_handlers, reset_signal_mask, signal_to_string, signal_valid, sigprocmask,
    sigset_add_many, sigset_all, sigset_new,
};
use crate::stat_util::{inode_same, proc_mounted};
use crate::string_util::{WHITESPACE, cellescape, strna, strspn, strstrip};
use crate::time::{NSEC_INFINITY, Nsec, Usec, jiffies_to_usec};
use crate::user_util::{parse_gid, parse_uid};
use crate::{Errno, Result};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};

/// Kernel workers have longer names than the 16 bytes user space is limited to.
const COMM_MAX_LEN: usize = 128;
const ENVIRONMENT_BLOCK_MAX: usize = 5 * 1024 * 1024;
const PF_KTHREAD: u64 = 0x0020_0000;

pub const PID_T_MAX: libc::pid_t = i32::MAX;
/// The kernel's `PID_MAX_LIMIT` minus one, since PID 0 is not a process.
pub const TASKS_MAX: u64 = 4194303;

pub fn pid_is_valid(pid: libc::pid_t) -> bool {
    pid > 0
}

pub fn getpid_cached() -> libc::pid_t {
    // glibc's getpid() is cheap enough, and never wrong after a clone().
    std::process::id() as libc::pid_t
}

/// prctl() that always passes five arguments of the right size, as some operations insist on. Only for those that take numbers, others
/// are refused.
pub fn prctl_safe(op: libc::c_int, arg2: u64, arg3: u64, arg4: u64, arg5: u64) -> Result<i32> {
    const TAKE_NUMBERS: [libc::c_int; 19] = [
        libc::PR_CAPBSET_DROP,
        libc::PR_CAPBSET_READ,
        libc::PR_CAP_AMBIENT,
        libc::PR_GET_DUMPABLE,
        libc::PR_GET_KEEPCAPS,
        libc::PR_GET_NO_NEW_PRIVS,
        libc::PR_GET_SECCOMP,
        libc::PR_GET_SECUREBITS,
        libc::PR_GET_TIMERSLACK,
        libc::PR_SET_CHILD_SUBREAPER,
        libc::PR_SET_DUMPABLE,
        libc::PR_SET_KEEPCAPS,
        libc::PR_SET_MDWE,
        libc::PR_SET_NO_NEW_PRIVS,
        libc::PR_SET_PDEATHSIG,
        libc::PR_SET_SECUREBITS,
        libc::PR_SET_THP_DISABLE,
        libc::PR_SET_TIMERSLACK,
        // PR_SET_MEMORY_MERGE
        67,
    ];
    // This one reads a filter from an address, if there is one.
    let is_without_filter = op == libc::PR_SET_SECCOMP && arg3 == 0;
    if !TAKE_NUMBERS.contains(&op) && !is_without_filter {
        return Err(Errno::EINVAL);
    }
    // SAFETY: none of these reads or writes memory of ours.
    unsafe { prctl_with_address(op, arg2, arg3, arg4, arg5) }
}

/// As [`prctl_safe`], for all operations.
///
/// # Safety
/// Arguments that are addresses for this operation are right.
pub unsafe fn prctl_with_address(
    op: libc::c_int,
    arg2: u64,
    arg3: u64,
    arg4: u64,
    arg5: u64,
) -> Result<i32> {
    let long = |v: u64| v as libc::c_ulong;
    // SAFETY: passed on to the caller.
    Errno::result(unsafe { libc::prctl(op, long(arg2), long(arg3), long(arg4), long(arg5)) })
}

/// The path of a file in /proc/PID/, 0 being ourselves.
pub fn procfs_file(pid: libc::pid_t, field: &str) -> String {
    if pid == 0 {
        format!("/proc/self/{field}")
    } else {
        format!("/proc/{pid}/{field}")
    }
}

pub fn procfs_file_get_field(pid: libc::pid_t, name: &str, key: &str) -> Result<String> {
    get_proc_field(&procfs_file(pid, name), key)
}

/// The process is gone if its files are.
fn enoent_to_esrch<T>(r: Result<T>) -> Result<T> {
    r.map_err(|e| if e == Errno::ENOENT { Errno::ESRCH } else { e })
}

fn is_ourselves(pid: libc::pid_t) -> bool {
    pid == 0 || pid == getpid_cached()
}

/// The fields of /proc/PID/stat from the third on; the second one may contain anything.
fn stat_fields(line: &str) -> Option<&str> {
    line.rfind(')').map(|i| &line[i + 1..])
}

fn read_stat(pid: libc::pid_t) -> Result<String> {
    enoent_to_esrch(read_one_line_file(&procfs_file(pid, "stat")))
}

fn get_process_state(pid: libc::pid_t) -> Result<u8> {
    if is_ourselves(pid) {
        return Ok(b'R');
    }
    let line = read_stat(pid)?;
    stat_fields(&line)
        .and_then(|f| f.trim_start().bytes().next())
        .ok_or(Errno::EIO)
}

/// Runs a query about the PID and makes sure afterwards that it was not reused meanwhile.
fn verified<T>(pid: &PidRef, query: impl FnOnce(libc::pid_t) -> Result<T>) -> Result<T> {
    pid.check_local()?;
    let r = query(pid.pid)?;
    pidref_verify(pid)?;
    Ok(r)
}

/// The name with unprintable characters escaped.
pub fn pid_get_comm(pid: libc::pid_t) -> Result<String> {
    let comm = if is_ourselves(pid) {
        let mut buf = [0u8; 17];
        // SAFETY: the kernel writes 16 bytes.
        unsafe { prctl_with_address(libc::PR_GET_NAME, buf.as_mut_ptr() as u64, 0, 0, 0)? };
        let n = buf.iter().position(|b| *b == 0).unwrap_or(16);
        buf[..n].to_vec()
    } else {
        let f = enoent_to_esrch(
            std::fs::File::open(procfs_file(pid, "comm")).map_err(|e| crate::errno::errno_of(&e)),
        )?;
        crate::fileio::read_line_full(
            &mut std::io::BufReader::new(f),
            LONG_LINE_MAX,
            Default::default(),
        )?
        .unwrap_or_default()
    };
    Ok(cellescape(comm, COMM_MAX_LEN))
}

pub fn pidref_get_comm(pid: &PidRef) -> Result<String> {
    verified(pid, pid_get_comm)
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ProcessCmdlineFlags: u32 {
        /// Use the name in brackets if there is no command line, as for kernel threads.
        const COMM_FALLBACK = 1 << 0;
        /// Let 8-bit characters through if the locale is not UTF-8.
        const USE_LOCALE = 1 << 1;
        /// Quote for the shell.
        const QUOTE = 1 << 2;
        const QUOTE_POSIX = 1 << 3;
    }
}

/// The raw command line, and whether it is complete.
fn pid_get_cmdline_nulstr(
    pid: libc::pid_t,
    max_size: Option<usize>,
    flags: ProcessCmdlineFlags,
) -> Result<(Vec<u8>, bool)> {
    let (t, full) = enoent_to_esrch(read_virtual_file(&procfs_file(pid, "cmdline"), max_size))?;
    if !t.is_empty() {
        return Ok((t, full));
    }
    if !flags.contains(ProcessCmdlineFlags::COMM_FALLBACK) {
        return Err(Errno::ENOENT);
    }
    let mut t = format!("[{}]", pid_get_comm(pid)?).into_bytes();
    let full = max_size.is_none_or(|m| t.len() <= m);
    if let Some(m) = max_size {
        t.truncate(m);
    }
    Ok((t, full))
}

/// The command line in at most `max_columns` columns, either with quotes, so that it can be pasted
/// into a shell, or in a compact form without. `ENOENT` if there is none.
pub fn pid_get_cmdline(
    pid: libc::pid_t,
    max_columns: Option<usize>,
    flags: ProcessCmdlineFlags,
) -> Result<String> {
    let (mut t, full) = pid_get_cmdline_nulstr(pid, max_columns, flags)?;

    if flags.intersects(ProcessCmdlineFlags::QUOTE | ProcessCmdlineFlags::QUOTE_POSIX) {
        let mut shflags = ShellEscapeFlags::EMPTY;
        shflags.set(
            ShellEscapeFlags::POSIX,
            flags.contains(ProcessCmdlineFlags::QUOTE_POSIX),
        );
        return Ok(quote_command_line(
            &strv_parse_nulstr_full(&t, true),
            shflags,
        ));
    }

    if t.last() == Some(&0) {
        t.pop();
    }
    for b in t.iter_mut().filter(|b| **b == 0) {
        *b = b' ';
    }
    while t.last().is_some_and(|b| WHITESPACE.as_bytes().contains(b)) {
        t.pop();
    }
    let mut xflags = XEscapeFlags::empty();
    xflags.set(
        XEscapeFlags::EIGHT_BIT,
        flags.contains(ProcessCmdlineFlags::USE_LOCALE) && !is_locale_utf8(),
    );
    xflags.set(XEscapeFlags::FORCE_ELLIPSIS, !full);
    Ok(crate::utf8::into_string(escape_non_printable_full(
        &t,
        max_columns.unwrap_or(usize::MAX),
        xflags,
    )))
}

pub fn pidref_get_cmdline(
    pid: &PidRef,
    max_columns: Option<usize>,
    flags: ProcessCmdlineFlags,
) -> Result<String> {
    verified(pid, |p| pid_get_cmdline(p, max_columns, flags))
}

pub fn pid_get_cmdline_strv(pid: libc::pid_t, flags: ProcessCmdlineFlags) -> Result<Vec<String>> {
    let (t, _) = pid_get_cmdline_nulstr(pid, None, flags)?;
    Ok(strv_parse_nulstr_full(&t, true)
        .into_iter()
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect())
}

pub fn pidref_get_cmdline_strv(pid: &PidRef, flags: ProcessCmdlineFlags) -> Result<Vec<String>> {
    verified(pid, |p| pid_get_cmdline_strv(p, flags))
}

/// The kernel's task flags, from /proc/PID/stat or /proc/PID/task/TID/stat.
pub fn procfs_get_stat_flags(path: &str) -> Result<u64> {
    let line = enoent_to_esrch(read_one_line_file(path))?;
    let mut q = stat_fields(&line).ok_or(Errno::EINVAL)?;
    let mut field = "";
    for _ in 0..7 {
        let l = strspn(q, WHITESPACE);
        if l < 1 {
            return Err(Errno::EINVAL);
        }
        q = &q[l..];
        let l = crate::string_util::strcspn(q, WHITESPACE);
        if l < 1 {
            return Err(Errno::EINVAL);
        }
        (field, q) = q.split_at(l);
    }
    safe_atou64(field)
}

pub fn pid_is_kernel_thread(pid: libc::pid_t) -> Result<bool> {
    if pid == 1 || is_ourselves(pid) {
        return Ok(false);
    }
    if !pid_is_valid(pid) {
        return Err(Errno::EINVAL);
    }
    Ok(procfs_get_stat_flags(&procfs_file(pid, "stat"))? & PF_KTHREAD != 0)
}

pub fn pidref_is_kernel_thread(pid: &PidRef) -> Result<bool> {
    verified(pid, pid_is_kernel_thread)
}

fn get_process_link_contents(pid: libc::pid_t, proc_file: &str) -> Result<String> {
    readlink_malloc(&procfs_file(pid, proc_file)).map_err(|e| {
        if e == Errno::ENOENT && proc_mounted() == Ok(true) {
            Errno::ESRCH
        } else {
            e
        }
    })
}

pub fn get_process_exe(pid: libc::pid_t) -> Result<String> {
    let mut exe = get_process_link_contents(pid, "exe")?;
    if let Some(e) = exe.strip_suffix(" (deleted)") {
        exe.truncate(e.len());
    }
    Ok(exe)
}

pub fn get_process_cwd(pid: libc::pid_t) -> Result<String> {
    if is_ourselves(pid) {
        crate::path_util::safe_getcwd()
    } else {
        get_process_link_contents(pid, "cwd")
    }
}

pub fn get_process_root(pid: libc::pid_t) -> Result<String> {
    get_process_link_contents(pid, "root")
}

/// The real user ID.
pub fn pid_get_uid(pid: libc::pid_t) -> Result<libc::uid_t> {
    if is_ourselves(pid) {
        return Ok(nix::unistd::getuid().as_raw());
    }
    parse_uid(&enoent_to_esrch(procfs_file_get_field(
        pid, "status", "Uid",
    ))?)
}

pub fn pidref_get_uid(pid: &PidRef) -> Result<libc::uid_t> {
    pid.check_local()?;
    if let Some(fd) = pid.pidfd() {
        match pidfd_get_uid(fd) {
            Err(e) if errno_is_not_supported(e) => {}
            r => return r,
        }
    }
    verified(pid, pid_get_uid)
}

/// The real group ID.
pub fn get_process_gid(pid: libc::pid_t) -> Result<libc::gid_t> {
    if is_ourselves(pid) {
        return Ok(nix::unistd::getgid().as_raw());
    }
    parse_gid(&enoent_to_esrch(procfs_file_get_field(
        pid, "status", "Gid",
    ))?)
}

/// The initial environment, one variable per line and everything unusual escaped.
pub fn get_process_environ(pid: libc::pid_t) -> Result<String> {
    use std::io::Read;
    let f = enoent_to_esrch(
        std::fs::File::open(procfs_file(pid, "environ")).map_err(|e| crate::errno::errno_of(&e)),
    )?;
    let mut raw = Vec::new();
    f.take(ENVIRONMENT_BLOCK_MAX as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|e| crate::errno::errno_of(&e))?;
    let mut out = String::with_capacity(raw.len());
    for c in raw {
        if out.len() >= ENVIRONMENT_BLOCK_MAX {
            return Err(Errno::ENOBUFS);
        }
        if c == 0 {
            out.push('\n');
        } else {
            cescape_char(c, &mut out);
        }
    }
    Ok(out)
}

/// `EADDRNOTAVAIL` if there is no parent, or none in our PID namespace.
pub fn pid_get_ppid(pid: libc::pid_t) -> Result<libc::pid_t> {
    if pid == 1 || (pid == 0 && getpid_cached() == 1) {
        return Err(Errno::EADDRNOTAVAIL);
    }
    if is_ourselves(pid) {
        return Ok(nix::unistd::getppid().as_raw());
    }
    let line = read_stat(pid)?;
    let ppid = stat_fields(&line)
        .and_then(|f| f.split_ascii_whitespace().nth(1))
        .ok_or(Errno::EIO)?;
    match ppid.parse::<u64>().map_err(|_e| Errno::EIO)? {
        0 => Err(Errno::EADDRNOTAVAIL),
        ppid => libc::pid_t::try_from(ppid).map_err(|_e| Errno::ERANGE),
    }
}

pub fn pidref_get_ppid(pidref: &PidRef) -> Result<libc::pid_t> {
    pidref.check_local()?;
    if let Some(fd) = pidref.pidfd() {
        match pidfd_get_ppid(fd) {
            Err(e) if errno_is_not_supported(e) => {}
            r => return r,
        }
    }
    verified(pidref, pid_get_ppid)
}

/// `ENOTRECOVERABLE` if the parent kept changing while we looked.
pub fn pidref_get_ppid_as_pidref(pidref: &PidRef) -> Result<PidRef> {
    let mut ppid = pidref_get_ppid(pidref)?;
    for _ in 0..16 {
        let parent = pidref_set_pid(ppid)?;
        if pidref.fd.is_some() {
            ppid = pidref_get_ppid(pidref)?;
            if parent.pid != ppid {
                continue;
            }
        }
        return Ok(parent);
    }
    Err(Errno::ENOTRECOVERABLE)
}

/// In terms of `CLOCK_BOOTTIME`.
pub fn pid_get_start_time(pid: libc::pid_t) -> Result<Usec> {
    let line = read_stat(pid)?;
    let start = stat_fields(&line)
        .and_then(|f| f.split_ascii_whitespace().nth(19))
        .ok_or(Errno::EIO)?;
    Ok(jiffies_to_usec(
        start.parse::<u64>().map_err(|_e| Errno::EIO)? as u32,
    ))
}

pub fn pidref_get_start_time(pid: &PidRef) -> Result<Usec> {
    verified(pid, pid_get_start_time)
}

pub fn get_process_umask(pid: libc::pid_t) -> Result<libc::mode_t> {
    parse_mode(&enoent_to_esrch(procfs_file_get_field(
        pid, "status", "Umask",
    ))?)
}

pub fn get_process_threads(pid: libc::pid_t) -> Result<i32> {
    if pid < 0 {
        return Err(Errno::EINVAL);
    }
    let n = safe_atoi(&enoent_to_esrch(procfs_file_get_field(
        pid, "status", "Threads",
    ))?)?;
    if n < 0 { Err(Errno::EINVAL) } else { Ok(n) }
}

fn pidref_has_sigmask(pidref: &PidRef, sig: i32, field: &str) -> Result<bool> {
    pidref.check_local()?;
    if !signal_valid(sig) {
        return Err(Errno::EINVAL);
    }
    let mask = verified(pidref, |pid| {
        safe_atou64_full(
            &enoent_to_esrch(procfs_file_get_field(pid, "status", field))?,
            16,
        )
    })?;
    Ok(mask >> (sig - 1) & 1 != 0)
}

/// Whether the process has a handler for the signal.
pub fn pidref_has_sigcgt(pidref: &PidRef, sig: i32) -> Result<bool> {
    pidref_has_sigmask(pidref, sig, "SigCgt")
}

pub fn pidref_has_sigblk(pidref: &PidRef, sig: i32) -> Result<bool> {
    pidref_has_sigmask(pidref, sig, "SigBlk")
}

/// `SIGINFO_CODE_IS_DEAD()`.
pub fn siginfo_code_is_dead(code: i32) -> bool {
    matches!(code, libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED)
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct WaitFlags: u32 {
        const LOG_ABNORMAL = 1 << 0;
        const LOG_NON_ZERO_EXIT_STATUS = 1 << 1;
        const LOG = Self::LOG_ABNORMAL.bits() | Self::LOG_NON_ZERO_EXIT_STATUS.bits();
    }
}

/// Waits for a child and returns its exit status. Death by signal is `EPROTO`.
pub fn pidref_wait_for_terminate_and_check(
    name: Option<&str>,
    pidref: &PidRef,
    flags: WaitFlags,
) -> Result<i32> {
    pidref.check_local()?;
    if pidref.pid == 1 || pidref_is_self(pidref) {
        return Err(Errno::ECHILD);
    }
    let comm = match name {
        Some(name) => Some(name.to_owned()),
        None => pidref_get_comm(pidref)
            .inspect_err(|e| {
                log_debug_errno!(
                    *e,
                    "Failed to acquire process name of {}, ignoring",
                    pidref.pid
                );
            })
            .ok(),
    };
    let name = strna(comm.as_deref());
    let prio = if flags.contains(WaitFlags::LOG_ABNORMAL) {
        LOG_ERR
    } else {
        LOG_DEBUG
    };

    let status = pidref_wait_for_terminate(pidref)
        .map_err(|e| log_full_errno!(prio, e, "Failed to wait for '{name}'"))?;
    match status.code {
        libc::CLD_EXITED => {
            if status.status == 0 {
                log_debug!("'{name}' succeeded.");
            } else {
                let level = if flags.contains(WaitFlags::LOG_NON_ZERO_EXIT_STATUS) {
                    LOG_ERR
                } else {
                    LOG_DEBUG
                };
                log_full!(level, "'{name}' failed with exit status {}.", status.status);
            }
            Ok(status.status)
        }
        libc::CLD_KILLED | libc::CLD_DUMPED => {
            log_full!(
                prio,
                "'{name}' terminated by signal {}.",
                signal_to_string(status.status)
            );
            Err(Errno::EPROTO)
        }
        _ => {
            log_full!(prio, "'{name}' failed due to unknown reason.");
            Err(Errno::EPROTO)
        }
    }
}

/// kill() that takes process groups too.
pub fn kill_and_sigcont(pid: libc::pid_t, sig: i32) -> Result {
    // SAFETY: takes no pointers.
    Errno::result(unsafe { libc::kill(pid, sig) })?;
    if !matches!(sig, libc::SIGCONT | libc::SIGKILL) {
        // SAFETY: as above.
        unsafe { libc::kill(pid, libc::SIGCONT) };
    }
    Ok(())
}

pub fn getenv_for_pid(pid: libc::pid_t, field: &str) -> Result<Option<String>> {
    if is_ourselves(pid) {
        return Ok(crate::env_util::getenv(field));
    }
    if !pid_is_valid(pid) {
        return Err(Errno::EINVAL);
    }
    let f = enoent_to_esrch(
        std::fs::File::open(procfs_file(pid, "environ")).map_err(|e| crate::errno::errno_of(&e)),
    )?;
    let mut f = std::io::BufReader::new(f);
    let mut sum = 0;
    while let Some(line) = read_nul_string(&mut f, LONG_LINE_MAX)? {
        sum += line.len() + 1;
        if let Some(value) = line
            .strip_prefix(field.as_bytes())
            .and_then(|m| m.strip_prefix(b"="))
        {
            return Ok(Some(String::from_utf8_lossy(value).into_owned()));
        }
        if sum > ENVIRONMENT_BLOCK_MAX {
            return Err(Errno::ENOBUFS);
        }
    }
    Ok(None)
}

pub fn pidref_is_my_child(pid: &PidRef) -> Result<bool> {
    pid.check_local()?;
    if pid.pid == 1 || pidref_is_self(pid) {
        return Ok(false);
    }
    match pidref_get_ppid(pid) {
        Err(Errno::EADDRNOTAVAIL) => Ok(false),
        r => Ok(r? == getpid_cached()),
    }
}

pub fn pid_is_my_child(pid: libc::pid_t) -> Result<bool> {
    if pid == 0 {
        Ok(false)
    } else {
        pidref_is_my_child(&PidRef::from_pid(pid))
    }
}

/// Whether the process exists, zombies included.
pub fn pidref_is_unwaited(pid: &PidRef) -> Result<bool> {
    pid.check_local()?;
    if pid.pid == 1 || pidref_is_self(pid) {
        return Ok(true);
    }
    match pidref_kill(pid, 0) {
        Err(Errno::ESRCH) => Ok(false),
        r => r.map(|()| true),
    }
}

pub fn pid_is_unwaited(pid: libc::pid_t) -> Result<bool> {
    if pid == 0 {
        Ok(true)
    } else {
        pidref_is_unwaited(&PidRef::from_pid(pid))
    }
}

/// Whether the process exists and is not a zombie.
pub fn pid_is_alive(pid: libc::pid_t) -> Result<bool> {
    if pid < 0 {
        return Err(Errno::ESRCH);
    }
    if pid <= 1 || pid == getpid_cached() {
        return Ok(true);
    }
    match get_process_state(pid) {
        Err(Errno::ESRCH) => Ok(false),
        r => Ok(r? != b'Z'),
    }
}

pub fn pidref_is_alive(pidref: &PidRef) -> Result<bool> {
    pidref.check_local()?;
    let result = pid_is_alive(pidref.pid)?;
    match pidref_verify(pidref) {
        Err(Errno::ESRCH) => Ok(false),
        r => r.map(|_| result),
    }
}

/// `None` stands for ourselves.
pub fn pidref_from_same_root_fs(a: Option<&PidRef>, b: Option<&PidRef>) -> Result<bool> {
    let own = if a.is_none() || b.is_none() {
        pidref_set_self()?
    } else {
        PidRef::NULL
    };
    let (a, b) = (a.unwrap_or(&own), b.unwrap_or(&own));
    if !pidref_is_set(a) || !pidref_is_set(b) {
        return Err(Errno::ESRCH);
    }
    match (pidref_is_remote(a), pidref_is_remote(b)) {
        (true, true) => return Err(Errno::EREMOTE),
        (false, false) => {}
        _ => return Ok(false),
    }
    if pidref_equal(a, b) {
        return Ok(true);
    }
    let result = inode_same(&procfs_file(a.pid, "root"), &procfs_file(b.pid, "root"), 0).map_err(
        |e| match e {
            Errno::ENOENT if proc_mounted() == Ok(false) => Errno::ENOSYS,
            Errno::ENOENT => Errno::ESRCH,
            e => e,
        },
    )?;
    pidref_verify(a)?;
    pidref_verify(b)?;
    Ok(result)
}

pub fn is_main_thread() -> bool {
    nix::unistd::gettid().as_raw() == getpid_cached()
}

pub fn sched_policy_is_valid(policy: i32) -> bool {
    sched_policy_to_string(policy).is_some()
}

pub fn sched_policy_supported(policy: i32) -> bool {
    // SAFETY: plain query.
    unsafe { libc::sched_get_priority_min(policy) >= 0 }
}

/// 0 for policies the kernel does not know.
pub fn sched_get_priority_min_safe(policy: i32) -> i32 {
    // SAFETY: plain query.
    unsafe { libc::sched_get_priority_min(policy) }.max(0)
}

pub fn sched_get_priority_max_safe(policy: i32) -> i32 {
    // SAFETY: plain query.
    unsafe { libc::sched_get_priority_max(policy) }.max(0)
}

pub const SCHED_EXT: i32 = 7;

const SCHED_POLICIES: &[(i32, &str)] = &[
    (libc::SCHED_OTHER, "other"),
    (libc::SCHED_BATCH, "batch"),
    (libc::SCHED_IDLE, "idle"),
    (libc::SCHED_FIFO, "fifo"),
    (SCHED_EXT, "ext"),
    (libc::SCHED_RR, "rr"),
];

pub fn sched_policy_to_string(policy: i32) -> Option<&'static str> {
    SCHED_POLICIES
        .iter()
        .find(|(p, _)| *p == policy)
        .map(|(_, s)| *s)
}

/// The name, or the number for policies without one.
pub fn sched_policy_to_string_alloc(policy: i32) -> Result<String> {
    if policy < 0 {
        return Err(Errno::ERANGE);
    }
    Ok(sched_policy_to_string(policy).map_or_else(|| policy.to_string(), String::from))
}

pub fn sched_policy_from_string(s: &str) -> Result<i32> {
    match SCHED_POLICIES.iter().find(|(_, name)| *name == s) {
        Some((p, _)) => Ok(*p),
        None => crate::parse_util::safe_atou(s)
            .ok()
            .and_then(|p| i32::try_from(p).ok())
            .ok_or(Errno::EINVAL),
    }
}

const SIGCHLD_CODES: &[(i32, &str)] = &[
    (libc::CLD_EXITED, "exited"),
    (libc::CLD_KILLED, "killed"),
    (libc::CLD_DUMPED, "dumped"),
    (libc::CLD_TRAPPED, "trapped"),
    (libc::CLD_STOPPED, "stopped"),
    (libc::CLD_CONTINUED, "continued"),
];

pub fn sigchld_code_to_string(code: i32) -> Option<&'static str> {
    SIGCHLD_CODES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, s)| *s)
}

pub fn sigchld_code_from_string(s: &str) -> Option<i32> {
    SIGCHLD_CODES
        .iter()
        .find(|(_, name)| *name == s)
        .map(|(c, _)| *c)
}

pub fn set_oom_score_adjust(value: i32) -> Result {
    if !oom_score_adjust_is_valid(value) {
        return Err(Errno::EINVAL);
    }
    let flags = WriteStringFileFlags::VERIFY_ON_FAILURE | WriteStringFileFlags::DISABLE_BUFFER;
    write_string_file("/proc/self/oom_score_adj", &value.to_string(), flags)
}

pub fn get_oom_score_adjust() -> Result<i32> {
    let t = crate::fileio::read_full_virtual_file_string("/proc/self/oom_score_adj")?;
    let a = safe_atoi(strstrip(&t))?;
    if oom_score_adjust_is_valid(a) {
        Ok(a)
    } else {
        Err(Errno::ENODATA)
    }
}

fn rlimit_to_nice(limit: u64) -> i32 {
    match limit {
        0 | 1 => 19,
        2..40 => 20 - limit as i32,
        _ => -20,
    }
}

/// Returns false if we are only allowed to get close to the requested nice level.
pub fn setpriority_closest(priority: i32) -> Result<bool> {
    // SAFETY: plain system calls about our own process.
    let set =
        |p: i32| Errno::result(unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, p) }).map(drop);
    let e = match set(priority) {
        Ok(()) => return Ok(true),
        Err(e) if errno_is_privilege(e) => e,
        Err(e) => return Err(e),
    };
    Errno::clear();
    // SAFETY: as above.
    let current = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    if Errno::last_raw() != 0 {
        return Err(Errno::last());
    }
    if priority == current {
        return Ok(true);
    }
    if priority > current {
        // Becoming nicer always works, so the system call must be blocked altogether.
        return Err(e);
    }
    let (soft, _) = nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_NICE)?;
    let limit = rlimit_to_nice(soft);
    if current > limit {
        set(limit)?;
    }
    log_debug!(
        "Cannot set requested nice level ({priority}), using next best ({}).",
        current.min(limit)
    );
    Ok(false)
}

/// Stops doing anything but reaping children. All descriptors are closed, so that nobody waits for
/// us.
pub fn freeze() -> ! {
    log_close();
    // SAFETY: nothing else happens in this process any more.
    let _ = unsafe { close_all_fds(&[]) };
    while matches!(waitid_status(libc::P_ALL, 0, 0), Ok(_) | Err(Errno::EINTR)) {}
    loop {
        // SAFETY: takes no pointers, and is fine in a signal handler.
        unsafe { libc::pause() };
    }
}

/// Whether orphaned processes are reparented to us.
pub fn is_reaper_process() -> Result<bool> {
    if getpid_cached() == 1 {
        return Ok(true);
    }
    let mut b: libc::c_int = 0;
    // SAFETY: the kernel writes an integer.
    unsafe { prctl_with_address(libc::PR_GET_CHILD_SUBREAPER, (&raw mut b) as u64, 0, 0, 0)? };
    Ok(b != 0)
}

pub fn make_reaper_process(b: bool) -> Result {
    if getpid_cached() == 1 {
        return if b { Ok(()) } else { Err(Errno::EINVAL) };
    }
    prctl_safe(libc::PR_SET_CHILD_SUBREAPER, b.into(), 0, 0, 0).map(drop)
}

/// The processes in /proc/, in no particular order.
pub fn proc_dir_pids() -> Result<Vec<libc::pid_t>> {
    let dir = std::fs::read_dir("/proc").map_err(|e| crate::errno::errno_of(&e))?;
    let mut pids = Vec::new();
    for de in dir {
        let de = de.map_err(|e| crate::errno::errno_of(&e))?;
        if let Some(Ok(pid)) = de.file_name().to_str().map(parse_pid) {
            pids.push(pid);
        }
    }
    Ok(pids)
}

/// Like [`proc_dir_pids`], without those that are gone by the time their pidfd is acquired.
pub fn proc_dir_pidrefs() -> Result<Vec<PidRef>> {
    let mut l = Vec::new();
    for pid in proc_dir_pids()? {
        match pidref_set_pid(pid) {
            Err(Errno::ESRCH) => {}
            r => l.push(r?),
        }
    }
    Ok(l)
}

/// Locks our memory if privileged; otherwise the resource limit is usually too low.
pub fn safe_mlockall(flags: i32) -> Result {
    match have_effective_cap(CAP_IPC_LOCK) {
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to determine if we have CAP_IPC_LOCK"
            ));
        }
        Ok(false) => {
            log_debug!("Lacking CAP_IPC_LOCK, skipping mlockall().");
            return Err(Errno::EPERM);
        }
        Ok(true) => {}
    }
    // SAFETY: plain system call.
    if let Err(e) = Errno::result(unsafe { libc::mlockall(flags) }) {
        return Err(log_debug_errno!(e, "Failed to call mlockall()"));
    }
    log_debug!("Successfully called mlockall().");
    Ok(())
}

pub fn proc_set_comm(comm: &str) -> Result {
    let c = std::ffi::CString::new(comm).map_err(|_e| Errno::EINVAL)?;
    // SAFETY: a string that ends with a zero.
    unsafe { prctl_with_address(libc::PR_SET_NAME, c.as_ptr() as u64, 0, 0, 0).map(drop) }
}

/// Sets `NoNewPrivileges=`.
pub fn proc_set_nnp() -> Result {
    prctl_safe(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0).map(drop)
}

pub fn proc_get_timerslack() -> Nsec {
    prctl_safe(libc::PR_GET_TIMERSLACK, 0, 0, 0, 0).map_or(NSEC_INFINITY, |r| r as Nsec)
}

/// Tells the parent, which calls [`read_errno`], and exits.
pub fn report_errno_and_exit(errno_fd: BorrowedFd, error: Result) -> ! {
    let Err(e) = error else {
        // SAFETY: a forked child must not run the exit handlers of its parent.
        unsafe { libc::_exit(libc::EXIT_SUCCESS) }
    };
    if let Err(e) = loop_write(errno_fd, (-(e as i32)).to_ne_bytes()) {
        log_debug_errno!(
            e,
            "Failed to write errno to errno_fd={}",
            std::os::fd::AsRawFd::as_raw_fd(&errno_fd)
        );
    }
    // SAFETY: as above.
    unsafe { libc::_exit(libc::EXIT_FAILURE) }
}

/// The error a child reported. `EIO` if there was trouble reading it.
pub fn read_errno(errno_fd: BorrowedFd) -> Result {
    let mut buf = [0; 4];
    let n = loop_read(errno_fd, &mut buf, false).map_err(|e| {
        log_debug_errno!(e, "Failed to read errno");
        Errno::EIO
    })?;
    if n == 0 {
        return Ok(());
    }
    if n != buf.len() {
        log_debug!("Received unexpected amount of bytes ({n}) while reading errno.");
        return Err(Errno::EIO);
    }
    match i32::from_ne_bytes(buf) {
        0 => Ok(()),
        r if r < 0 => Err(log_debug_errno!(
            Errno::from_raw(-r),
            "Child process failed with errno"
        )),
        r => {
            log_debug!("Received positive errno from child, refusing: {r}");
            Err(Errno::EIO)
        }
    }
}

bitflags::bitflags! {
    /// The flags with namespaces must not be used if there is more than one thread, since the child
    /// may find the allocator locked.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ForkFlags: u32 {
        const RESET_SIGNALS = 1 << 0;
        /// All but 0, 1, 2 and those in `except_fds`. The child must not drop an `OwnedFd` of the
        /// others afterwards, since the number may be in use again.
        const CLOSE_ALL_FDS = 1 << 1;
        const DEATHSIG_SIGTERM = 1 << 2;
        const DEATHSIG_SIGINT = 1 << 3;
        const DEATHSIG_SIGKILL = 1 << 4;
        /// Connect 0, 1 and 2 to `stdio_fds` or /dev/null.
        const REARRANGE_STDIO = 1 << 5;
        const REOPEN_LOG = 1 << 6;
        /// Log failures as errors instead of debug messages.
        const LOG = 1 << 7;
        const WAIT = 1 << 8;
        const MOUNTNS_SLAVE = 1 << 9;
        /// A new /tmp/, only with `NEW_MOUNTNS`.
        const PRIVATE_TMP = 1 << 10;
        const RLIMIT_NOFILE_SAFE = 1 << 11;
        const STDOUT_TO_STDERR = 1 << 12;
        const FLUSH_STDIO = 1 << 13;
        const CLOEXEC_OFF = 1 << 14;
        /// Without this the child loses `$NOTIFY_SOCKET`.
        const KEEP_NOTIFY_SOCKET = 1 << 15;
        /// Fork twice if needed, so that the child is reparented to somebody who reaps it.
        const DETACH = 1 << 16;
        /// Move `except_fds` to 3, 4, 5..., only with `CLOSE_ALL_FDS`.
        const PACK_FDS = 1 << 17;
        const NEW_MOUNTNS = 1 << 18;
        const NEW_USERNS = 1 << 19;
        const NEW_NETNS = 1 << 20;
        const NEW_PIDNS = 1 << 21;
        /// The child never returns, but freezes.
        const FREEZE = 1 << 22;
        /// Meaningless here, as we never load shared libraries.
        const ALLOW_DLOPEN = 1 << 23;
    }
}

/// Both sides get a reference to the child. With `ForkFlags::WAIT` the parent's is unset.
#[derive(Debug)]
pub enum ForkResult {
    Parent(PidRef),
    Child(PidRef),
}

fn fork_flags_to_signal(flags: ForkFlags) -> i32 {
    if flags.contains(ForkFlags::DEATHSIG_SIGTERM) {
        libc::SIGTERM
    } else if flags.contains(ForkFlags::DEATHSIG_SIGINT) {
        libc::SIGINT
    } else {
        libc::SIGKILL
    }
}

/// clone() with fork()'s semantics, for flags fork() does not take. Skips the fork handlers.
pub fn raw_clone(flags: i32) -> Result<libc::pid_t> {
    let r = if cfg!(target_arch = "s390x") {
        // SAFETY: without CLONE_VM the child gets a copy of our stack.
        unsafe { libc::syscall(libc::SYS_clone, 0, flags) }
    } else {
        // SAFETY: as above.
        unsafe { libc::syscall(libc::SYS_clone, flags, 0, 0, 0, 0) }
    };
    let pid = Errno::result(r)?;
    if pid == 0 {
        reset_cached_pidfd_id();
    }
    Ok(pid as libc::pid_t)
}

fn exit_child() -> ! {
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(libc::EXIT_FAILURE) }
}

/// Sends the reference through the socket from the intermediary process, which then exits.
fn send_child_and_exit(transport: Option<OwnedFd>, pid: libc::pid_t, prio: i32) -> ! {
    if let Some(transport) = transport {
        let pidref = pidref_set_pid(pid).unwrap_or_else(|e| {
            log_full_errno!(prio, e, "Failed to open reference to PID {pid}");
            exit_child()
        });
        let iov = pidref.pid.to_ne_bytes();
        if let Err(e) =
            crate::socket_util::send_one_fd_iov(transport.as_fd(), pidref.pidfd(), &iov, 0)
        {
            log_full_errno!(prio, e, "Failed to send child pidref");
            exit_child()
        }
    }
    // SAFETY: as in exit_child().
    unsafe { libc::_exit(libc::EXIT_SUCCESS) }
}

/// Forks and sets the child up as the flags say. If that fails the child exits, so whoever is
/// returned `ForkResult::Child` is ready to work.
///
/// `stdio_fds` are taken by the child if `REARRANGE_STDIO` is set, -1 means /dev/null.
/// `except_fds` is updated in the child with `PACK_FDS`.
pub fn pidref_safe_fork_full(
    name: &str,
    stdio_fds: Option<[RawFd; 3]>,
    except_fds: &mut [RawFd],
    flags: ForkFlags,
) -> Result<ForkResult> {
    use ForkFlags as F;
    let prio = if flags.contains(F::LOG) {
        LOG_ERR
    } else {
        LOG_DEBUG
    };
    let deathsig = flags.intersects(F::DEATHSIG_SIGTERM | F::DEATHSIG_SIGINT | F::DEATHSIG_SIGKILL);
    debug_assert!(
        !flags.contains(F::DETACH) || !(flags.contains(F::WAIT) || deathsig),
        "a detached process is neither waited for nor killed with its parent"
    );
    let original_pid = getpid_cached();

    if flags.contains(F::FLUSH_STDIO) {
        let _ = std::io::Write::flush(&mut crate::stdio::stdout());
    }

    // Everything is blocked while forking, or a SIGTERM we send to the child early could be lost.
    let block_all = flags.intersects(F::RESET_SIGNALS | F::DEATHSIG_SIGTERM | F::DEATHSIG_SIGINT);
    let block = if block_all {
        Some(sigset_all())
    } else if flags.contains(F::WAIT) {
        Some(sigset_new(&[libc::SIGCHLD])?)
    } else {
        None
    };
    let saved_ss = match block {
        Some(ss) => Some(
            sigprocmask(libc::SIG_BLOCK, Some(&ss))
                .map_err(|e| log_full_errno!(prio, e, "Failed to block signal mask"))?,
        ),
        None => None,
    };
    let restore = |r| {
        if let Some(ss) = &saved_ss {
            let _ = sigprocmask(libc::SIG_SETMASK, Some(ss));
        }
        r
    };

    let mut transport = None;
    let mut intermediary = false;
    if flags.contains(F::DETACH) {
        match is_reaper_process() {
            Err(e) => {
                log_full_errno!(prio, e, "Failed to determine if we are a reaper process");
                return restore(Err(e));
            }
            Ok(true) => {}
            Ok(false) => match fork_intermediary(name, flags, prio) {
                Ok(Intermediary::Parent(pidref)) => return restore(Ok(ForkResult::Parent(pidref))),
                Ok(Intermediary::Child(fd)) => {
                    transport = Some(fd);
                    intermediary = true;
                }
                Err(e) => return restore(Err(e)),
            },
        }
    }

    let mut clone_flags = 0;
    for (flag, clone_flag) in [
        (F::NEW_MOUNTNS, libc::CLONE_NEWNS),
        (F::NEW_USERNS, libc::CLONE_NEWUSER),
        (F::NEW_NETNS, libc::CLONE_NEWNET),
        (F::NEW_PIDNS, libc::CLONE_NEWPID),
    ] {
        if flags.contains(flag) {
            clone_flags |= clone_flag;
        }
    }
    let pid = if clone_flags != 0 {
        raw_clone(libc::SIGCHLD | clone_flags)
    } else {
        // SAFETY: the child continues with a copy of this thread, as the callers expect.
        Errno::result(unsafe { libc::fork() })
    };
    let pid = match pid {
        Ok(pid) => pid,
        Err(e) => {
            log_full_errno!(prio, e, "Failed to fork off '{name}'");
            if intermediary {
                exit_child();
            }
            return restore(Err(e));
        }
    };

    if pid > 0 {
        if intermediary {
            send_child_and_exit(transport, pid, prio);
        }
        log_debug!("Successfully forked off '{name}' as PID {pid}.");
        if flags.contains(F::WAIT) {
            if let (true, Some(mut ss)) = (block_all, saved_ss) {
                // Be receptive again while waiting, except for SIGCHLD.
                let _ = sigset_add_many(&mut ss, &[libc::SIGCHLD]);
                let _ = sigprocmask(libc::SIG_SETMASK, Some(&ss));
            }
            let wait_flags = if flags.contains(F::LOG) {
                WaitFlags::LOG
            } else {
                WaitFlags::empty()
            };
            return restore(
                match pidref_wait_for_terminate_and_check(
                    Some(name),
                    &PidRef::from_pid(pid),
                    wait_flags,
                ) {
                    Ok(0) => Ok(ForkResult::Parent(PidRef::NULL)),
                    Ok(_) => Err(Errno::EPROTO),
                    Err(e) => Err(e),
                },
            );
        }
        // The process exists, so do not fail for the lack of a pidfd.
        let pidref = pidref_set_pid(pid).unwrap_or_else(|_| PidRef::from_pid(pid));
        return restore(Ok(ForkResult::Parent(pidref)));
    }

    drop(transport);
    reset_cached_pidfd_id();
    if setup_child(
        name,
        stdio_fds,
        except_fds,
        flags,
        prio,
        original_pid,
        saved_ss.as_ref(),
    )
    .is_err()
    {
        exit_child();
    }
    if flags.contains(F::FREEZE) {
        freeze();
    }
    match pidref_set_self() {
        Ok(pidref) => Ok(ForkResult::Child(pidref)),
        Err(e) => {
            log_full_errno!(prio, e, "Failed to acquire PID reference on ourselves");
            exit_child()
        }
    }
}

enum Intermediary {
    Parent(PidRef),
    Child(OwnedFd),
}

/// Forks the process whose exit makes the actual child an orphan. The parent returns once that has
/// happened.
fn fork_intermediary(name: &str, flags: ForkFlags, prio: i32) -> Result<Intermediary> {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
    let (receiver, sender) = socketpair(
        AddressFamily::Unix,
        SockType::Datagram,
        None,
        SockFlag::SOCK_CLOEXEC,
    )
    .map_err(|e| log_full_errno!(prio, e, "Failed to allocate pidref socket"))?;
    // SAFETY: the child continues with a copy of this thread.
    let pid = Errno::result(unsafe { libc::fork() })
        .map_err(|e| log_full_errno!(prio, e, "Failed to fork off '{name}'"))?;
    if pid == 0 {
        reset_cached_pidfd_id();
        return Ok(Intermediary::Child(sender));
    }

    log_debug!("Successfully forked off intermediary '{name}' as PID {pid}.");
    drop(sender);
    let wait_flags = if flags.contains(ForkFlags::LOG) {
        WaitFlags::LOG
    } else {
        WaitFlags::empty()
    };
    let status =
        pidref_wait_for_terminate_and_check(Some(name), &PidRef::from_pid(pid), wait_flags)
            .map_err(|e| log_full_errno!(prio, e, "Failed to wait for intermediary process"))?;
    if status != 0 {
        return Err(Errno::EPROTO);
    }
    let mut buf = [0; size_of::<libc::pid_t>()];
    let (_, pidfd) = crate::socket_util::receive_one_fd_iov(receiver.as_fd(), &mut buf, 0)
        .map_err(|e| log_full_errno!(prio, e, "Failed to receive child pidref"))?;
    let mut pidref = PidRef::from_pid(libc::pid_t::from_ne_bytes(buf));
    pidref.fd = pidfd;
    Ok(Intermediary::Parent(pidref))
}

/// Everything between fork() and returning to the caller in the child. Failures are logged here.
fn setup_child(
    name: &str,
    stdio_fds: Option<[RawFd; 3]>,
    except_fds: &mut [RawFd],
    flags: ForkFlags,
    prio: i32,
    original_pid: libc::pid_t,
    saved_ss: Option<&libc::sigset_t>,
) -> Result {
    use ForkFlags as F;
    let log = |e: Errno, what: &str| log_full_errno!(prio, e, "{what}");

    if flags.contains(F::REOPEN_LOG) {
        log_close();
        log_set_open_when_needed(true);
        log_settle_target();
    }
    if let Err(e) = rename_process(name) {
        let level = if flags.contains(F::LOG) {
            LOG_WARNING
        } else {
            LOG_DEBUG
        };
        log_full_errno!(level, e, "Failed to rename process, ignoring");
    }

    let deathsig = flags.intersects(F::DEATHSIG_SIGTERM | F::DEATHSIG_SIGINT | F::DEATHSIG_SIGKILL);
    if deathsig {
        prctl_safe(
            libc::PR_SET_PDEATHSIG,
            fork_flags_to_signal(flags) as u64,
            0,
            0,
            0,
        )
        .map_err(|e| log(e, "Failed to set death signal"))?;
    }
    if flags.contains(F::RESET_SIGNALS) {
        reset_all_signal_handlers().map_err(|e| log(e, "Failed to reset signal handlers"))?;
        reset_signal_mask().map_err(|e| log(e, "Failed to reset signal mask"))?;
    } else if let Some(ss) = saved_ss {
        sigprocmask(libc::SIG_SETMASK, Some(ss))
            .map_err(|e| log(e, "Failed to restore signal mask"))?;
    }
    if deathsig {
        // The parent may have died before we asked to be told. 0 is one in another PID namespace.
        let ppid = nix::unistd::getppid().as_raw();
        if ppid != 0 && ppid != original_pid {
            let sig = fork_flags_to_signal(flags);
            log_debug!("Parent died early, raising {}.", signal_to_string(sig));
            // SAFETY: plain system call.
            unsafe { libc::raise(sig) };
            return Err(Errno::ESRCH);
        }
    }

    if flags.contains(F::NEW_MOUNTNS | F::MOUNTNS_SLAVE) {
        use nix::mount::{MsFlags, mount};
        mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_SLAVE | MsFlags::MS_REC,
            None::<&str>,
        )
        .map_err(|e| log(e, "Failed to remount root directory as MS_SLAVE"))?;
    }
    if flags.contains(F::PRIVATE_TMP) {
        mount_private_tmp().map_err(|e| log(e, "Failed to overmount /tmp/"))?;
    }

    if flags.contains(F::REARRANGE_STDIO) {
        if let Some([i, o, e]) = stdio_fds {
            // SAFETY: the parent still has them, this is about our copies.
            unsafe { rearrange_stdio(i, o, e) }
                .map_err(|e| log(e, "Failed to rearrange stdio fds"))?;
            let _ = stdio_disable_nonblock();
        } else {
            make_null_stdio().map_err(|e| log(e, "Failed to connect stdin/stdout to /dev/null"))?;
        }
    } else if flags.contains(F::STDOUT_TO_STDERR) {
        // SAFETY: replacing standard output is what the caller asked for.
        Errno::result(unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) })
            .map_err(|e| log(e, "Failed to connect stdout to stderr"))?;
    }

    if flags.contains(F::CLOSE_ALL_FDS) {
        log_close();
        // SAFETY: whoever asks for it is a child that executes something or exits next.
        unsafe { close_all_fds(except_fds) }
            .map_err(|e| log(e, "Failed to close all file descriptors"))?;
    }
    if flags.contains(F::PACK_FDS) {
        // SAFETY: as above.
        unsafe { pack_fds(except_fds) }.map_err(|e| log(e, "Failed to pack file descriptors"))?;
    }
    if flags.contains(F::CLOEXEC_OFF) {
        fd_cloexec_many(except_fds, false)
            .map_err(|e| log(e, "Failed to turn off O_CLOEXEC on file descriptors"))?;
    }
    if flags.contains(F::REOPEN_LOG) {
        let _ = log_open();
        log_set_open_when_needed(false);
    }
    if flags.contains(F::RLIMIT_NOFILE_SAFE) {
        crate::rlimit_util::rlimit_nofile_safe()
            .map_err(|e| log(e, "Failed to lower RLIMIT_NOFILE's soft limit to 1K"))?;
    }
    if !flags.contains(F::KEEP_NOTIFY_SOCKET) {
        crate::env_util::set_unset_env("NOTIFY_SOCKET", None, true)
            .map_err(|e| log(e, "Failed to unset $NOTIFY_SOCKET"))?;
    }
    Ok(())
}

/// Never follows a symlink in place of /tmp/.
fn mount_private_tmp() -> Result {
    use nix::fcntl::{OFlag, open};
    use nix::mount::{MsFlags, mount};
    let tmp = open(
        "/tmp",
        OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
        nix::sys::stat::Mode::empty(),
    )?;
    mount(
        Some("tmpfs"),
        crate::fd_util::format_proc_fd_path(tmp.as_fd()).as_str(),
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some("mode=01777,size=20%,nr_inodes=800k"),
    )
}

pub fn pidref_safe_fork(name: &str, flags: ForkFlags) -> Result<ForkResult> {
    pidref_safe_fork_full(name, None, &mut [], flags)
}

/// execve() without the shell fallback of execvp(). Only returns on failure.
pub fn execvpe_safe(file: &str, argv: &[String], envp: &[String]) -> Errno {
    let resolved = match crate::path_util::find_executable(file) {
        Ok(r) => r,
        Err(e) => return e,
    };
    exec_path(&resolved, argv, envp)
}

/// execve() with string lists. Only returns on failure.
pub fn exec_path(path: &str, argv: &[String], envp: &[String]) -> Errno {
    let list = |l: &[String]| -> Result<Vec<std::ffi::CString>> {
        l.iter()
            .map(|s| std::ffi::CString::new(s.as_str()).map_err(|_e| Errno::EINVAL))
            .collect()
    };
    let (Ok(path), Ok(argv), Ok(envp)) = (std::ffi::CString::new(path), list(argv), list(envp))
    else {
        return Errno::EINVAL;
    };
    match nix::unistd::execve(&path, &argv, &envp) {
        Err(e) => e,
        Ok(never) => match never {},
    }
}

/// Like [`execvpe_safe`] with our environment, of which variables that are not UTF-8 are a part, too.
pub fn execvp_safe(file: &str, argv: &[String]) -> Errno {
    match crate::path_util::find_executable(file) {
        Ok(resolved) => crate::exec_util::execv(&resolved, argv),
        Err(e) => e,
    }
}

pub const PERSONALITY_INVALID: u64 = 0xffff_ffff;
/// The upper bytes of a personality are flags, only this one says which it is.
pub const OPINIONATED_PERSONALITY_MASK: u64 = 0xff;
pub const PER_LINUX: u64 = 0;
pub const PER_LINUX32: u64 = 8;

/// Personalities are named after architectures, and only our own and its 32-bit sibling exist.
pub fn personality_from_string(s: &str) -> Option<u64> {
    let architecture = Architecture::from_string(s)?;
    if architecture == native_architecture() {
        Some(PER_LINUX)
    } else if Some(architecture) == ARCHITECTURE_SECONDARY {
        Some(PER_LINUX32)
    } else {
        None
    }
}

pub fn personality_to_string(p: u64) -> Option<&'static str> {
    match p {
        PER_LINUX => Some(native_architecture().as_str()),
        PER_LINUX32 => ARCHITECTURE_SECONDARY.map(Architecture::as_str),
        _ => None,
    }
}

/// Returns the previous personality.
pub fn safe_personality(p: u64) -> Result<u64> {
    Errno::clear();
    // SAFETY: plain system call.
    let r = unsafe { libc::personality(p as libc::c_ulong) };
    if r >= 0 {
        return Ok(r as u64);
    }
    // glibc sometimes returns the error instead of setting errno.
    Err(Errno::from_raw(if Errno::last_raw() != 0 {
        Errno::last_raw()
    } else {
        -r
    }))
}

/// Our personality, reduced to `PER_LINUX` or `PER_LINUX32`.
pub fn opinionated_personality() -> Result<u64> {
    let current = safe_personality(PERSONALITY_INVALID)?;
    Ok(if current & OPINIONATED_PERSONALITY_MASK == PER_LINUX32 {
        PER_LINUX32
    } else {
        PER_LINUX
    })
}

/// Like [`pidref_safe_fork_full`], but the child is in the given namespaces. For the PID namespace
/// to take effect this forks twice: the parent gets a reference to the process in the middle, which
/// passes on the exit status and takes the child down with it.
pub fn namespace_fork_full(
    outer_name: &str,
    inner_name: &str,
    except_fds: &mut [RawFd],
    flags: ForkFlags,
    namespaces: NamespaceFds,
    namespace_flags: NamespaceEnterFlags,
) -> Result<ForkResult> {
    use ForkFlags as F;
    let prio = if flags.contains(F::LOG) {
        LOG_ERR
    } else {
        LOG_DEBUG
    };
    // Killing the process in the middle, which is the one the caller knows, has to reach the inner one.
    debug_assert!(
        flags.intersects(F::DEATHSIG_SIGKILL | F::DEATHSIG_SIGTERM | F::DEATHSIG_SIGINT),
        "the inner child would outlive the outer one"
    );
    debug_assert!(
        !flags.intersects(F::DETACH | F::FREEZE | F::ALLOW_DLOPEN),
        "DETACH, FREEZE and ALLOW_DLOPEN are not possible with two processes"
    );

    let (errno_read, errno_write) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)
        .map_err(|e| log_full_errno!(prio, e, "Failed to create pipe"))?;

    let not_outer = F::DEATHSIG_SIGTERM
        | F::DEATHSIG_SIGINT
        | F::REOPEN_LOG
        | F::NEW_MOUNTNS
        | F::MOUNTNS_SLAVE
        | F::NEW_USERNS
        | F::NEW_NETNS
        | F::NEW_PIDNS
        | F::CLOSE_ALL_FDS
        | F::PACK_FDS
        | F::CLOEXEC_OFF
        | F::RLIMIT_NOFILE_SAFE;
    let outer = match pidref_safe_fork_full(
        outer_name,
        None,
        &mut [],
        (flags | F::DEATHSIG_SIGKILL) & !not_outer,
    ) {
        Err(Errno::EPROTO) if flags.contains(F::WAIT) => {
            drop(errno_write);
            // Prefer what the child had to say about it.
            return match read_errno(errno_read.as_fd()) {
                Err(e) if e != Errno::EIO => Err(e),
                _ => Err(Errno::EPROTO),
            };
        }
        r => r?,
    };

    let outer = match outer {
        ForkResult::Parent(outer) => outer,
        ForkResult::Child(ourselves) => {
            // Or the inner child would close this pidfd once more after CLOSE_ALL_FDS.
            drop(ourselves);
            drop(errno_read);
            if let Err(e) = namespace_enter_full(namespaces, namespace_flags) {
                log_full_errno!(prio, e, "Failed to join namespace");
                report_errno_and_exit(errno_write.as_fd(), Err(e));
            }
            let done = F::WAIT
                | F::RESET_SIGNALS
                | F::REARRANGE_STDIO
                | F::FLUSH_STDIO
                | F::STDOUT_TO_STDERR;
            return match pidref_safe_fork_full(inner_name, None, except_fds, flags & !done) {
                Err(e) => report_errno_and_exit(errno_write.as_fd(), Err(e)),
                Ok(ForkResult::Child(inner)) => {
                    if flags.contains(F::CLOSE_ALL_FDS) {
                        // Closed already, and the number may be in use again.
                        let _ = std::os::fd::IntoRawFd::into_raw_fd(errno_write);
                    }
                    Ok(ForkResult::Child(inner))
                }
                Ok(ForkResult::Parent(inner)) => wait_for_inner(inner_name, &inner, flags),
            };
        }
    };

    drop(errno_write);
    let outer = crate::pidref::KillOnDrop {
        pidref: outer,
        signal: libc::SIGKILL,
    };
    read_errno(errno_read.as_fd())?;
    let mut outer = std::mem::ManuallyDrop::new(outer);
    Ok(ForkResult::Parent(outer.pidref.take()))
}

/// The rest of the life of the process in the middle.
fn wait_for_inner(name: &str, inner: &PidRef, flags: ForkFlags) -> ! {
    log_forget_fds();
    log_set_open_when_needed(true);
    let keep: Vec<RawFd> = inner
        .fd
        .iter()
        .map(std::os::fd::AsRawFd::as_raw_fd)
        .collect();
    // SAFETY: this process only waits, and exits then.
    let _ = unsafe { close_all_fds(&keep) };
    let wait_flags = if flags.contains(ForkFlags::LOG) {
        WaitFlags::LOG
    } else {
        WaitFlags::empty()
    };
    match pidref_wait_for_terminate_and_check(Some(name), inner, wait_flags) {
        // SAFETY: a forked child must not run the exit handlers of its parent.
        Ok(status) => unsafe { libc::_exit(status) },
        Err(_) => exit_child(),
    }
}

pub fn namespace_fork(
    outer_name: &str,
    inner_name: &str,
    flags: ForkFlags,
    namespaces: NamespaceFds,
) -> Result<ForkResult> {
    namespace_fork_full(
        outer_name,
        inner_name,
        &mut [],
        flags,
        namespaces,
        NamespaceEnterFlags::empty(),
    )
}

unsafe extern "C" {
    fn posix_spawnattr_setcgroup_np(
        attr: *mut libc::posix_spawnattr_t,
        cgroup: libc::c_int,
    ) -> libc::c_int;
    fn pidfd_spawn(
        pidfd: *mut libc::c_int,
        path: *const libc::c_char,
        file_actions: *const libc::posix_spawn_file_actions_t,
        attr: *const libc::posix_spawnattr_t,
        argv: *const *mut libc::c_char,
        envp: *const *mut libc::c_char,
    ) -> libc::c_int;
}

const POSIX_SPAWN_SETCGROUP: libc::c_int = 0x100;

/// Starts a program with all signals blocked, without copying our memory. The calling thread waits
/// until it was executed. Also returns whether it is in the cgroup already: if not, the caller has
/// to move it. `EUCLEAN` if the cgroup is in threaded mode.
pub fn posix_spawn_wrapper(
    path: &str,
    argv: &[String],
    envp: &[String],
    cgroup: Option<&str>,
) -> Result<(PidRef, bool)> {
    static HAVE_CLONE_INTO_CGROUP: AtomicBool = AtomicBool::new(true);
    let c = |s: &str| std::ffi::CString::new(s).map_err(|_e| Errno::EINVAL);
    let list = |l: &[String]| l.iter().map(|s| c(s)).collect::<Result<Vec<_>>>();
    let pointers = |l: &[std::ffi::CString]| -> Vec<*mut libc::c_char> {
        l.iter()
            .map(|s| s.as_ptr().cast_mut())
            .chain([std::ptr::null_mut()])
            .collect()
    };
    let (cpath, argv, envp) = (c(path)?, list(argv)?, list(envp)?);
    let (argv_p, envp_p) = (pointers(&argv), pointers(&envp));
    // These functions return the error.
    let check = |r: libc::c_int| {
        if r == 0 {
            Ok(())
        } else {
            Err(Errno::from_raw(r))
        }
    };

    struct Attr(libc::posix_spawnattr_t);
    impl Drop for Attr {
        fn drop(&mut self) {
            // SAFETY: only constructed after it was initialized.
            unsafe { libc::posix_spawnattr_destroy(&mut self.0) };
        }
    }
    // SAFETY: made of numbers, which may be zero.
    let mut attr = unsafe { std::mem::zeroed() };
    // SAFETY: there is room for the object.
    check(unsafe { libc::posix_spawnattr_init(&raw mut attr) })?;
    let mut attr = Attr(attr);

    let mut flags = libc::POSIX_SPAWN_SETSIGMASK;
    let mut cgroup_fd = None;
    if let Some(cgroup) = cgroup.filter(|_| HAVE_CLONE_INTO_CGROUP.load(Ordering::Relaxed)) {
        use nix::fcntl::OFlag;
        let fd = cgroup_fd.insert(nix::fcntl::open(
            cg_get_path(cgroup, None).as_str(),
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        )?);
        // SAFETY: plain library call on an initialized object.
        match check(unsafe {
            posix_spawnattr_setcgroup_np(&mut attr.0, std::os::fd::AsRawFd::as_raw_fd(fd))
        }) {
            Ok(()) => flags |= POSIX_SPAWN_SETCGROUP,
            Err(Errno::ENOSYS) => {}
            Err(e) => return Err(e),
        }
    }
    // SAFETY: as above.
    check(unsafe { libc::posix_spawnattr_setsigmask(&mut attr.0, &sigset_all()) })?;

    let mut spawn = |flags: libc::c_int| -> Result<OwnedFd> {
        let mut pidfd = -1;
        // SAFETY: as above.
        check(unsafe { libc::posix_spawnattr_setflags(&mut attr.0, flags as libc::c_short) })?;
        // SAFETY: the path and the lists are alive, and the lists end with NULL.
        check(unsafe {
            pidfd_spawn(
                &mut pidfd,
                cpath.as_ptr(),
                std::ptr::null(),
                &attr.0,
                argv_p.as_ptr(),
                envp_p.as_ptr(),
            )
        })?;
        // SAFETY: the descriptor is new, nobody else owns it.
        Ok(unsafe { std::os::fd::FromRawFd::from_raw_fd(pidfd) })
    };

    let into_cgroup = flags & POSIX_SPAWN_SETCGROUP != 0;
    let e = match spawn(flags) {
        Ok(pidfd) => return Ok((pidref_set_pidfd_consume(pidfd)?, into_cgroup)),
        Err(e) => e,
    };
    if errno_is_not_supported(e)
        && into_cgroup
        && cgroup.is_some_and(|c| cg_is_threaded(c) == Ok(true))
    {
        return Err(Errno::EUCLEAN);
    }
    if !into_cgroup || !(errno_is_not_supported(e) || errno_is_privilege(e)) {
        return Err(e);
    }
    // seccomp may block clone3(), or the architecture lacks it. Do not try again next time.
    HAVE_CLONE_INTO_CGROUP.store(false, Ordering::Relaxed);
    Ok((
        pidref_set_pidfd_consume(spawn(flags & !POSIX_SPAWN_SETCGROUP)?)?,
        false,
    ))
}

pub fn must_be_root() -> Result {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    crate::log_error!("Need to be root.");
    Err(Errno::EPERM)
}

#[cfg(test)]
#[path = "tests/process_util.rs"]
mod tests;
