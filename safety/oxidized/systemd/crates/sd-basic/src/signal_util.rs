use std::sync::atomic::{AtomicBool, Ordering};

use crate::parse_util::safe_atoi;
use crate::process_util::getpid_cached;
use crate::{Errno, Result};
use libc::{c_int, sigset_t};
use nix::sys::signal::SigSet;

pub const NSIG: i32 = 65;

pub fn signal_valid(signo: i32) -> bool {
    signo > 0 && signo < NSIG
}

pub fn sigset_new(signals: &[i32]) -> Result<sigset_t> {
    let mut ss = *SigSet::empty().as_ref();
    sigset_add_many(&mut ss, signals)?;
    Ok(ss)
}

/// Skips zeroes, to make conditional entries easy.
pub fn sigset_add_many(ss: &mut sigset_t, signals: &[i32]) -> Result {
    let mut ret = Ok(());
    for sig in signals.iter().filter(|s| **s != 0) {
        // SAFETY: the set is initialized.
        ret = ret.and(Errno::result(unsafe { libc::sigaddset(ss, *sig) }).map(drop));
    }
    ret
}

pub fn sigset_all() -> sigset_t {
    *SigSet::all().as_ref()
}

/// Returns the previous mask. `None` only queries.
pub fn sigprocmask(how: c_int, ss: Option<&sigset_t>) -> Result<sigset_t> {
    let new = ss.map_or(std::ptr::null(), std::ptr::from_ref);
    let mut old = *SigSet::empty().as_ref();
    // SAFETY: the new set is valid or NULL, and there is room for the old one.
    Errno::result(unsafe { libc::sigprocmask(how, new, &raw mut old) })?;
    Ok(old)
}

pub fn sigprocmask_many(how: c_int, signals: &[i32]) -> Result<sigset_t> {
    sigprocmask(how, Some(&sigset_new(signals)?))
}

/// `BLOCK_SIGNALS()`: restores the previous mask when dropped.
pub struct BlockSignals(sigset_t);

impl BlockSignals {
    pub fn new(signals: &[i32]) -> Result<Self> {
        sigprocmask_many(libc::SIG_BLOCK, signals).map(Self)
    }
}

impl Drop for BlockSignals {
    fn drop(&mut self) {
        let _ = sigprocmask(libc::SIG_SETMASK, Some(&self.0));
    }
}

/// Blocks no further signals while the handler runs.
pub(crate) fn sigaction_new(handler: libc::sighandler_t, flags: c_int) -> libc::sigaction {
    // SAFETY: all zeroes are the default action without any flags.
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = handler;
    sa.sa_flags = flags;
    sa
}

fn set_handler(sig: i32, handler: libc::sighandler_t, flags: c_int) -> Result {
    let sa = sigaction_new(handler, flags);
    // SAFETY: the handler is one of the standard dispositions, or ours that does nothing.
    Errno::result(unsafe { libc::sigaction(sig, &raw const sa, std::ptr::null_mut()) }).map(drop)
}

fn set_handlers(signals: &[i32], handler: libc::sighandler_t, flags: c_int) -> Result {
    let mut ret = Ok(());
    for sig in signals.iter().filter(|s| **s != 0) {
        ret = ret.and(set_handler(*sig, handler, flags));
    }
    ret
}

pub fn reset_all_signal_handlers() -> Result {
    let mut ret = Ok(());
    for sig in (1..NSIG).filter(|s| !matches!(*s, libc::SIGKILL | libc::SIGSTOP)) {
        match set_handler(sig, libc::SIG_DFL, libc::SA_RESTART) {
            // glibc keeps the first two realtime signals for itself.
            Err(Errno::EINVAL) => {}
            r => ret = ret.and(r),
        }
    }
    ret
}

pub fn reset_signal_mask() -> Result {
    sigprocmask_many(libc::SIG_SETMASK, &[]).map(drop)
}

pub fn ignore_signals(signals: &[i32]) -> Result {
    set_handlers(signals, libc::SIG_IGN, libc::SA_RESTART)
}

pub fn default_signals(signals: &[i32]) -> Result {
    set_handlers(signals, libc::SIG_DFL, libc::SA_RESTART)
}

static SIGPIPE_WAS_IGNORED: AtomicBool = AtomicBool::new(false);

extern "C" fn remember_sigpipe() {
    // This runs before main(), so nothing of the runtime can be used.
    // SAFETY: zeroes are a valid sigaction.
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: this only reads what is set.
    let r = unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut old) };
    SIGPIPE_WAS_IGNORED.store(
        r == 0 && old.sa_sigaction == libc::SIG_IGN,
        Ordering::Relaxed,
    );
}

// The C library calls what is in this section, with arguments that a function may ignore.
#[used]
#[unsafe(link_section = ".init_array")]
static REMEMBER_SIGPIPE: extern "C" fn() = remember_sigpipe;

/// Has a write to a closed pipe do again what whoever started us wants. Rust's runtime ignores `SIGPIPE` in any case, before
/// `main()`. In a shell the signal ends the program, but services are started with `IgnoreSIGPIPE=yes`: there it must not end a
/// daemon, nor make a script with `pipefail` fail because `grep -q` has seen enough.
pub fn restore_inherited_sigpipe() {
    if !SIGPIPE_WAS_IGNORED.load(Ordering::Relaxed) {
        let _ = default_signals(&[libc::SIGPIPE]);
    }
}

extern "C" fn nop_signal_handler(_: c_int) {}

/// A handler that does nothing, so that the signal interrupts system calls where the kernel does
/// not restart them. Unlike an ignored signal it is reset on exec.
pub fn nop_signals(signals: &[i32]) -> Result {
    let handler = nop_signal_handler as extern "C" fn(c_int);
    set_handlers(
        signals,
        handler as libc::sighandler_t,
        libc::SA_NOCLDSTOP | libc::SA_RESTART,
    )
}

const SIGNAL_NAMES: &[(i32, &str)] = &[
    (libc::SIGHUP, "HUP"),
    (libc::SIGINT, "INT"),
    (libc::SIGQUIT, "QUIT"),
    (libc::SIGILL, "ILL"),
    (libc::SIGTRAP, "TRAP"),
    (libc::SIGABRT, "ABRT"),
    (libc::SIGBUS, "BUS"),
    (libc::SIGFPE, "FPE"),
    (libc::SIGKILL, "KILL"),
    (libc::SIGUSR1, "USR1"),
    (libc::SIGSEGV, "SEGV"),
    (libc::SIGUSR2, "USR2"),
    (libc::SIGPIPE, "PIPE"),
    (libc::SIGALRM, "ALRM"),
    (libc::SIGTERM, "TERM"),
    (libc::SIGSTKFLT, "STKFLT"),
    (libc::SIGCHLD, "CHLD"),
    (libc::SIGCONT, "CONT"),
    (libc::SIGSTOP, "STOP"),
    (libc::SIGTSTP, "TSTP"),
    (libc::SIGTTIN, "TTIN"),
    (libc::SIGTTOU, "TTOU"),
    (libc::SIGURG, "URG"),
    (libc::SIGXCPU, "XCPU"),
    (libc::SIGXFSZ, "XFSZ"),
    (libc::SIGVTALRM, "VTALRM"),
    (libc::SIGPROF, "PROF"),
    (libc::SIGWINCH, "WINCH"),
    (libc::SIGIO, "IO"),
    (libc::SIGPWR, "PWR"),
    (libc::SIGSYS, "SYS"),
];

/// The name without `SIG`, `RTMIN+n`, or the number.
pub fn signal_to_string(signo: i32) -> String {
    if let Some((_, name)) = SIGNAL_NAMES.iter().find(|(s, _)| *s == signo) {
        return (*name).into();
    }
    if (libc::SIGRTMIN()..=libc::SIGRTMAX()).contains(&signo) {
        return format!("RTMIN+{}", signo - libc::SIGRTMIN());
    }
    signo.to_string()
}

/// A number, a name with or without `SIG`, `RTMIN+n` or `RTMAX-n`.
pub fn signal_from_string(s: &str) -> Result<i32> {
    if let Ok(signo) = safe_atoi(s) {
        return if signal_valid(signo) {
            Ok(signo)
        } else {
            Err(Errno::ERANGE)
        };
    }
    let s = s.strip_prefix("SIG").unwrap_or(s);
    if let Some((signo, _)) = SIGNAL_NAMES.iter().find(|(_, name)| *name == s) {
        return Ok(*signo);
    }

    let (min, max) = (libc::SIGRTMIN(), libc::SIGRTMAX());
    if let Some(p) = s.strip_prefix("RTMIN") {
        if p.is_empty() {
            return Ok(min);
        }
        if !p.starts_with('+') {
            return Err(Errno::EINVAL);
        }
        let n = safe_atoi(p)?;
        return if (0..=max - min).contains(&n) {
            Ok(min + n)
        } else {
            Err(Errno::ERANGE)
        };
    }
    if let Some(p) = s.strip_prefix("RTMAX") {
        if p.is_empty() {
            return Ok(max);
        }
        if !p.starts_with('-') {
            return Err(Errno::EINVAL);
        }
        let n = safe_atoi(p)?;
        return if (min - max..=0).contains(&n) {
            Ok(max + n)
        } else {
            Err(Errno::ERANGE)
        };
    }
    Err(Errno::EINVAL)
}

pub fn parse_signo(s: &str) -> Result<i32> {
    let sig = safe_atoi(s)?;
    if signal_valid(sig) {
        Ok(sig)
    } else {
        Err(Errno::EINVAL)
    }
}

/// The symbolic name of `si_code`.
pub fn signal_code_to_string(signo: i32, code: i32) -> Option<&'static str> {
    match code {
        0x80 => return Some("SI_KERNEL"),
        0 => return Some("SI_USER"),
        -60 => return Some("SI_ASYNCNL"),
        -7 => return Some("SI_DETHREAD"),
        -6 => return Some("SI_TKILL"),
        -5 => return Some("SI_SIGIO"),
        -4 => return Some("SI_ASYNCIO"),
        -3 => return Some("SI_MESGQ"),
        -2 => return Some("SI_TIMER"),
        -1 => return Some("SI_QUEUE"),
        _ => {}
    }
    // In each table the codes count from 1.
    let table: &[&'static str] = match signo {
        libc::SIGILL => &[
            "ILL_ILLOPC",
            "ILL_ILLOPN",
            "ILL_ILLADR",
            "ILL_ILLTRP",
            "ILL_PRVOPC",
            "ILL_PRVREG",
            "ILL_COPROC",
            "ILL_BADSTK",
            "ILL_BADIADDR",
        ],
        libc::SIGFPE => &[
            "FPE_INTDIV",
            "FPE_INTOVF",
            "FPE_FLTDIV",
            "FPE_FLTOVF",
            "FPE_FLTUND",
            "FPE_FLTRES",
            "FPE_FLTINV",
            "FPE_FLTSUB",
            "",
            "",
            "",
            "",
            "",
            "FPE_FLTUNK",
            "FPE_CONDTRAP",
        ],
        libc::SIGSEGV => &[
            "SEGV_MAPERR",
            "SEGV_ACCERR",
            "SEGV_BNDERR",
            "SEGV_PKUERR",
            "SEGV_ACCADI",
            "SEGV_ADIDERR",
            "SEGV_ADIPERR",
            "SEGV_MTEAERR",
            "SEGV_MTESERR",
            "SEGV_CPERR",
        ],
        libc::SIGBUS => &[
            "BUS_ADRALN",
            "BUS_ADRERR",
            "BUS_OBJERR",
            "BUS_MCEERR_AR",
            "BUS_MCEERR_AO",
        ],
        libc::SIGTRAP => &[
            "TRAP_BRKPT",
            "TRAP_TRACE",
            "TRAP_BRANCH",
            "TRAP_HWBKPT",
            "TRAP_UNK",
            "TRAP_PERF",
        ],
        libc::SIGCHLD => &[
            "CLD_EXITED",
            "CLD_KILLED",
            "CLD_DUMPED",
            "CLD_TRAPPED",
            "CLD_STOPPED",
            "CLD_CONTINUED",
        ],
        libc::SIGPOLL => &[
            "POLL_IN", "POLL_OUT", "POLL_MSG", "POLL_ERR", "POLL_PRI", "POLL_HUP",
        ],
        libc::SIGSYS => &["SYS_SECCOMP", "SYS_USER_DISPATCH"],
        _ => return None,
    };
    table
        .get(usize::try_from(code).ok()?.checked_sub(1)?)
        .copied()
        .filter(|s| !s.is_empty())
}

pub fn signal_is_blocked(sig: i32) -> Result<bool> {
    let ss = sigprocmask(libc::SIG_SETMASK, None)?;
    // SAFETY: the set is initialized.
    Ok(Errno::result(unsafe { libc::sigismember(&ss, sig) })? > 0)
}

/// Whether the kernel reaps our children on its own.
pub fn autoreaping_enabled() -> Result<bool> {
    let mut sa = sigaction_new(libc::SIG_DFL, 0);
    // SAFETY: NULL changes nothing, and there is room for the answer.
    Errno::result(unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &raw mut sa) })?;
    Ok(sa.sa_sigaction == libc::SIG_IGN || sa.sa_flags & libc::SA_NOCLDWAIT != 0)
}

/// Takes one of the signals off the queue, if any is pending. They should be blocked.
pub fn pop_pending_signal(signals: &[i32]) -> Result<Option<i32>> {
    if signals.is_empty() {
        return Err(Errno::EINVAL);
    }
    let ss = sigset_new(signals)?;
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid pointers, and siginfo may be NULL.
    match Errno::result(unsafe { libc::sigtimedwait(&ss, std::ptr::null_mut(), &zero) }) {
        Ok(sig) => Ok(Some(sig)),
        Err(Errno::EAGAIN) => Ok(None),
        Err(e) => Err(e),
    }
}

/// For signal handlers: raises the same signal again, after the handler was reset to the default,
/// with the original information if possible.
pub fn propagate_signal(sig: i32, siginfo: &libc::siginfo_t) {
    let p = nix::unistd::getpid().as_raw();
    let tid = nix::unistd::gettid().as_raw();
    let info = std::ptr::from_ref(siginfo);
    // SAFETY: the information outlives the call, which is fine in a signal handler.
    if unsafe { libc::syscall(libc::SYS_rt_tgsigqueueinfo, p, tid, sig, info) } < 0 {
        // SAFETY: takes no pointers, and is fine in a signal handler.
        unsafe { libc::kill(p, sig) };
    }
}

/// `si_code_from_process()`: whether `si_pid` and `si_uid` are set.
pub fn si_code_from_process(si_code: i32) -> bool {
    matches!(si_code, libc::SI_USER | libc::SI_QUEUE)
}

/// A handler for `SA_SIGINFO` that passes the signal on to our process group, unless it came from
/// ourselves.
///
/// # Safety
/// `info` must be valid, as it is if the kernel calls this.
pub unsafe extern "C" fn sigterm_process_group_handler(
    signal: c_int,
    info: *mut libc::siginfo_t,
    _: *mut libc::c_void,
) {
    // SAFETY: the kernel passes a valid siginfo with SA_SIGINFO.
    let info = unsafe { &*info };
    // SAFETY: the kernel initializes all of it, and a number may have any value.
    let pid = unsafe { info.si_pid() };
    if si_code_from_process(info.si_code) && pid > 0 && pid != getpid_cached() {
        // SAFETY: takes no pointers, and is fine in a signal handler.
        unsafe { libc::kill(0, signal) };
    }
}

/// A signalfd for the signals, which should be blocked.
pub fn signalfd_new(signals: &[i32], flags: c_int) -> Result<std::os::fd::OwnedFd> {
    let ss = sigset_new(signals)?;
    // SAFETY: the set outlives the call.
    let fd = Errno::result(unsafe { libc::signalfd(-1, &raw const ss, flags) })?;
    // SAFETY: the kernel just returned it, nobody else owns it.
    Ok(unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) })
}

#[cfg(test)]
#[path = "tests/signal_util.rs"]
mod tests;
