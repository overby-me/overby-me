//! `src/core/crash-handler.c`: what PID 1 does instead of going away.
//!
//! Most of this runs in a signal handler, with memory possibly corrupted. It must not allocate
//! memory or wait for a lock, so it has a way of its own to log.

use std::ffi::{CStr, c_int, c_void};
use std::fmt::Write as _;
use std::io::Write as _;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering::Relaxed};

use nix::errno::Errno;
use nix::fcntl::{OFlag, open};
use nix::sys::reboot::{RebootMode, reboot};
use nix::sys::resource::{RLIM_INFINITY, Resource, setrlimit};
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use nix::sys::socket::{
    AddressFamily, MsgFlags, SockFlag, SockType, UnixAddr, sendto, setsockopt, socket, sockopt,
};
use nix::sys::stat::Mode;
use nix::sys::time::TimeVal;
use sd_basic::constants::SIGNALS_CRASH_HANDLER;
use sd_basic::exit_status::{EXIT_EXCEPTION, ExitStatusClass, exit_status_to_string};
use sd_basic::log::{
    LOG_CRIT, LOG_EMERG, LOG_INFO, LOG_NOTICE, LogTarget, log_try_get_target, stderr_is_journal,
};
use sd_basic::process_util::{freeze, raw_clone, sigchld_code_to_string};
use sd_basic::rlimit_util::rlimit_nofile_safe;
use sd_basic::sd_messages::*;
use sd_basic::signal_util::{propagate_signal, si_code_from_process};
use sd_basic::string_table;
use sd_basic::string_util::strna;
use sd_basic::terminal_util::{chvt, make_console_stdio, terminal_vhangup};
use sd_basic::virt::in_container;

string_table! {
    pub enum CrashAction {
        Freeze = "freeze",
        Reboot = "reboot",
        Poweroff = "poweroff",
    }
}

static DUMP_CORE: AtomicBool = AtomicBool::new(false);
static CRASH_CHVT: AtomicI32 = AtomicI32::new(0);
static CRASH_SHELL: AtomicBool = AtomicBool::new(false);
static CRASH_ACTION: AtomicU8 = AtomicU8::new(CrashAction::Freeze as u8);

/// DumpCore=, CrashChangeVT=, CrashShell= and CrashAction=, where the signal handler sees them.
pub fn crash_handler_configure(
    dump_core: bool,
    crash_chvt: i32,
    crash_shell: bool,
    crash_action: CrashAction,
) {
    DUMP_CORE.store(dump_core, Relaxed);
    CRASH_CHVT.store(crash_chvt, Relaxed);
    CRASH_SHELL.store(crash_shell, Relaxed);
    CRASH_ACTION.store(crash_action as u8, Relaxed);
}

/// Cuts off what does not fit.
struct Buffer {
    data: [u8; 2048],
    len: usize,
}

impl Buffer {
    const fn new() -> Self {
        Self {
            data: [0; 2048],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.data[..self.len]
    }

    /// Without a character that was cut in the middle.
    fn as_str(&self) -> &str {
        match std::str::from_utf8(self.as_bytes()) {
            Ok(s) => s,
            Err(e) => std::str::from_utf8(&self.data[..e.valid_up_to()]).unwrap_or_default(),
        }
    }
}

impl std::fmt::Write for Buffer {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let n = (&mut self.data[self.len..])
            .write(s.as_bytes())
            .unwrap_or(0);
        self.len += n;
        Ok(())
    }
}

fn write_device(path: &CStr, message: &[u8]) -> bool {
    let flags = OFlag::O_WRONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    open(path, flags, Mode::empty()).is_ok_and(|fd| nix::unistd::write(fd, message).is_ok())
}

fn send_to_journal(message: &[u8]) -> bool {
    let send = || {
        let fd = socket(
            AddressFamily::Unix,
            SockType::Datagram,
            SockFlag::SOCK_CLOEXEC,
            None,
        )?;
        // The journal could be waiting for us.
        let _ = setsockopt(&fd, sockopt::SendTimeout, &TimeVal::new(0, 10_000));
        let address = UnixAddr::new(c"/run/systemd/journal/socket")?;
        sendto(fd.as_raw_fd(), message, &address, MsgFlags::MSG_NOSIGNAL)
    };
    send().is_ok()
}

fn is_pid1() -> bool {
    std::process::id() == 1
}

/// Like log_struct_errno() with a new descriptor for each message.
fn crash_log(
    level: i32,
    message_id: Option<&str>,
    error: Option<Errno>,
    message: std::fmt::Arguments<'_>,
) {
    let mut text = Buffer::new();
    let _ = text.write_fmt(message);
    if let Some(error) = error {
        let _ = write!(text, ": {}", error.desc());
    }

    let mut target = log_try_get_target().unwrap_or(LogTarget::JournalOrKmsg);
    if target == LogTarget::Auto {
        let ours = is_pid1() || stderr_is_journal();
        target = if ours {
            LogTarget::JournalOrKmsg
        } else {
            LogTarget::Console
        };
    }
    let text = text.as_str();

    use LogTarget as T;
    if target == T::Null {
        return;
    }
    if matches!(target, T::Journal | T::JournalOrKmsg) {
        let mut entry = Buffer::new();
        let _ = write!(
            entry,
            "PRIORITY={level}\nSYSLOG_FACILITY=3\nSYSLOG_IDENTIFIER=systemd\n"
        );
        if let Some(id) = message_id {
            let _ = writeln!(entry, "MESSAGE_ID={id}");
        }
        if let Some(error) = error {
            let _ = writeln!(entry, "ERRNO={}", error as i32);
        }
        // A newline would need another encoding.
        let _ = write!(entry, "MESSAGE=");
        for (i, part) in text.split('\n').enumerate() {
            let _ = write!(entry, "{}{part}", if i > 0 { " " } else { "" });
        }
        let _ = writeln!(entry);
        if send_to_journal(entry.as_bytes()) {
            return;
        }
    }
    if matches!(
        target,
        T::Kmsg | T::JournalOrKmsg | T::Syslog | T::SyslogOrKmsg
    ) {
        let mut line = Buffer::new();
        let facility = libc::LOG_DAEMON;
        let _ = writeln!(
            line,
            "<{}>systemd[{}]: {text}",
            facility | level,
            std::process::id()
        );
        if write_device(c"/dev/kmsg", line.as_bytes()) {
            return;
        }
    }
    let mut line = Buffer::new();
    let _ = write!(line, "{text}{}", if is_pid1() { "\r\n" } else { "\n" });
    if !(is_pid1() && write_device(c"/dev/console", line.as_bytes())) {
        // SAFETY: the buffer is valid for its length.
        unsafe {
            libc::write(
                libc::STDERR_FILENO,
                line.as_bytes().as_ptr().cast(),
                line.len,
            )
        };
    }
}

macro_rules! crash_log {
    ($level:expr, $id:expr, $($arg:tt)+) => { crash_log($level, Some($id), None, format_args!($($arg)+)) };
}
macro_rules! crash_log_errno {
    ($id:expr, $error:expr, $($arg:tt)+) => { crash_log(LOG_EMERG, Some($id), Some($error), format_args!($($arg)+)) };
}
macro_rules! crash_log_notice {
    ($($arg:tt)+) => { crash_log(LOG_NOTICE, None, None, format_args!($($arg)+)) };
}

/// The end of PID 1, as configured with CrashAction=.
pub fn freeze_or_exit_or_reboot() -> ! {
    // The container manager gets to know that something went wrong if we exit.
    if in_container() {
        crash_log!(LOG_EMERG, SD_MESSAGE_CRASH_EXIT, "Exiting PID 1...");
        // SAFETY: does not return.
        unsafe { libc::_exit(EXIT_EXCEPTION) };
    }

    let action = CRASH_ACTION.load(Relaxed);
    if action == CrashAction::Poweroff as u8 {
        crash_log_notice!("Shutting down...");
        let Err(e) = reboot(RebootMode::RB_POWER_OFF);
        crash_log_errno!(SD_MESSAGE_CRASH_FAILED, e, "Failed to power off");
    } else if action == CrashAction::Reboot as u8 {
        crash_log_notice!("Rebooting in 10s...");
        nix::unistd::sleep(10);

        crash_log_notice!("Rebooting now...");
        let Err(e) = reboot(RebootMode::RB_AUTOBOOT);
        crash_log_errno!(SD_MESSAGE_CRASH_FAILED, e, "Failed to reboot");
    }

    crash_log!(LOG_EMERG, SD_MESSAGE_CRASH_FREEZE, "Freezing execution.");
    nix::unistd::sync();
    freeze();
}

fn signal_name(sig: c_int) -> &'static str {
    Signal::try_from(sig).map_or("n/a", |s| s.as_str().trim_start_matches("SIG"))
}

fn set_signal_handler(sig: c_int, handler: SigHandler, flags: SaFlags) -> Result<(), Errno> {
    let action = SigAction::new(handler, flags, SigSet::empty());
    // SAFETY: the handlers are the functions below, which neither allocate memory nor wait for a lock.
    unsafe { sigaction(Signal::try_from(sig)?, &action) }.map(drop)
}

extern "C" fn nop_signal_handler(_: c_int) {}

fn wait_for_child(pid: libc::pid_t) -> Result<libc::siginfo_t, Errno> {
    loop {
        // SAFETY: a structure of integers and pointers may be all zero.
        let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: the kernel only writes to `si`, which is one siginfo_t.
        let r = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &raw mut si, libc::WEXITED) };
        match Errno::result(r) {
            Err(Errno::EINTR) => {}
            r => return r.map(|_| si),
        }
    }
}

/// In a child process, so that the kernel does not panic.
fn dump_core(sig: c_int, siginfo: &libc::siginfo_t) {
    // We want to wait for the child.
    let _ = set_signal_handler(
        libc::SIGCHLD,
        SigHandler::Handler(nop_signal_handler),
        SaFlags::SA_NOCLDSTOP | SaFlags::SA_RESTART,
    );

    let name = signal_name(sig);
    let pid = match raw_clone(libc::SIGCHLD) {
        Err(e) => {
            crash_log_errno!(
                SD_MESSAGE_CRASH_NO_FORK,
                e,
                "Caught <{name}>, cannot fork for core dump"
            );
            return;
        }
        Ok(0) => {
            let _ = set_signal_handler(sig, SigHandler::SigDfl, SaFlags::SA_RESTART);
            let _ = setrlimit(Resource::RLIMIT_CORE, RLIM_INFINITY, RLIM_INFINITY);
            let _ = nix::unistd::chdir(c"/");
            propagate_signal(sig, siginfo);
            // SAFETY: nothing of this process is used afterwards.
            unsafe { libc::_exit(EXIT_EXCEPTION) }
        }
        Ok(pid) => pid,
    };

    if !si_code_from_process(siginfo.si_code) {
        crash_log!(
            LOG_EMERG,
            SD_MESSAGE_CRASH_UNKNOWN_SIGNAL,
            "Caught <{name}>."
        );
    } else {
        // SAFETY: the kernel sets it for signals from a process.
        match unsafe { siginfo.si_pid() } {
            0 => {
                crash_log!(
                    LOG_EMERG,
                    SD_MESSAGE_CRASH_UNKNOWN_SIGNAL,
                    "Caught <{name}>, from unknown sender process."
                )
            }
            1 => crash_log!(
                LOG_EMERG,
                SD_MESSAGE_CRASH_SYSTEMD_SIGNAL,
                "Caught <{name}>, from our own process."
            ),
            sender => crash_log!(
                LOG_EMERG,
                SD_MESSAGE_CRASH_PROCESS_SIGNAL,
                "Caught <{name}> from PID {sender}."
            ),
        }
    }

    match wait_for_child(pid) {
        Err(e) => crash_log_errno!(
            SD_MESSAGE_CRASH_WAITPID_FAILED,
            e,
            "Caught <{name}>, waitpid() failed"
        ),
        Ok(si) if si.si_code != libc::CLD_DUMPED => {
            // SAFETY: waitid() sets it.
            let status = unsafe { si.si_status() };
            let s = if si.si_code == libc::CLD_EXITED {
                exit_status_to_string(status, ExitStatusClass::LIBC)
            } else {
                Some(signal_name(status))
            };
            crash_log!(
                LOG_EMERG,
                SD_MESSAGE_CRASH_COREDUMP_FAILED,
                "Caught <{name}>, core dump failed (child {pid}, code={}, status={status}/{}).",
                strna(sigchld_code_to_string(si.si_code)),
                strna(s)
            );
        }
        Ok(_) => crash_log!(
            LOG_EMERG,
            SD_MESSAGE_CRASH_COREDUMP_PID,
            "Caught <{name}>, dumped core as pid {pid}."
        ),
    }
}

unsafe extern "C" {
    static environ: *const *const libc::c_char;
}

fn crash_shell() {
    crash_log_notice!("Executing crash shell...");
    match raw_clone(libc::SIGCHLD) {
        Err(e) => crash_log_errno!(
            SD_MESSAGE_CRASH_SHELL_FORK_FAILED,
            e,
            "Failed to fork off crash shell"
        ),
        Ok(0) => {
            let _ = nix::unistd::setsid();
            let _ = terminal_vhangup("/dev/console");
            let _ = make_console_stdio(true);
            let _ = rlimit_nofile_safe();
            let argv = [c"/bin/sh".as_ptr(), std::ptr::null()];
            // SAFETY: this process has a single thread, nobody changes the environment.
            let envp = unsafe { environ };
            // SAFETY: both lists end with NULL, and the strings in them live as long as the process.
            unsafe { libc::execve(argv[0], argv.as_ptr(), envp) };
            crash_log_errno!(
                SD_MESSAGE_CRASH_EXECLE_FAILED,
                Errno::last(),
                "execle() failed"
            );
            // SAFETY: nothing of this process is used afterwards.
            unsafe { libc::_exit(EXIT_EXCEPTION) }
        }
        Ok(pid) => {
            crash_log(
                LOG_INFO,
                None,
                None,
                format_args!("Spawned crash shell as PID {pid}."),
            );
            let _ = wait_for_child(pid);
        }
    }
}

extern "C" fn crash(sig: c_int, siginfo: *mut libc::siginfo_t, _: *mut c_void) {
    // SAFETY: the kernel passes a valid siginfo with SA_SIGINFO.
    let siginfo = unsafe { &*siginfo };

    if !is_pid1() {
        // Not ours, but of a child that did not reset its handlers yet.
        let _ = set_signal_handler(sig, SigHandler::SigDfl, SaFlags::SA_RESTART);
        propagate_signal(sig, siginfo);
        // SAFETY: does not return.
        unsafe { libc::_exit(EXIT_EXCEPTION) };
    } else if !DUMP_CORE.load(Relaxed) {
        crash_log!(
            LOG_EMERG,
            SD_MESSAGE_CRASH_NO_COREDUMP,
            "Caught <{}>, not dumping core.",
            signal_name(sig)
        );
    } else {
        dump_core(sig, siginfo);
    }

    let vt = CRASH_CHVT.load(Relaxed);
    if vt >= 0 {
        let _ = chvt(vt);
    }

    // Let the kernel reap children for us.
    let _ = set_signal_handler(
        libc::SIGCHLD,
        SigHandler::SigIgn,
        SaFlags::SA_NOCLDSTOP | SaFlags::SA_NOCLDWAIT | SaFlags::SA_RESTART,
    );

    if CRASH_SHELL.load(Relaxed) {
        crash_shell();
    }
    freeze_or_exit_or_reboot();
}

pub fn install_crash_handler() {
    // SA_NODEFER, so that the signal can be raised again from the handler.
    let flags = SaFlags::SA_NODEFER | SaFlags::SA_SIGINFO;
    for sig in SIGNALS_CRASH_HANDLER {
        if let Err(e) = set_signal_handler(sig, SigHandler::SigAction(crash), flags) {
            sd_basic::log_debug_errno!(e, "I had trouble setting up the crash handler, ignoring");
        }
    }
}

/// Makes a panic end like upstream's failed assertions: in abort(), and thus the crash handler.
/// Nothing must be unwound before that, since PID 1 must not exit.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let message = info.payload_as_str().unwrap_or("explicit panic");
        match info.location() {
            Some(l) => crash_log(
                LOG_CRIT,
                None,
                None,
                format_args!(
                    "Assertion '{message}' failed at {}:{}. Aborting.",
                    l.file(),
                    l.line()
                ),
            ),
            None => crash_log(
                LOG_CRIT,
                None,
                None,
                format_args!("Assertion '{message}' failed. Aborting."),
            ),
        }
        std::process::abort();
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_messages_are_cut_off() {
        let mut b = Buffer::new();
        for _ in 0..1000 {
            write!(b, "0123").unwrap();
        }
        assert_eq!(b.as_bytes().len(), 2048);
        assert!(b.as_bytes().ends_with(b"0123"));
    }

    #[test]
    fn signals_have_short_names() {
        assert_eq!(signal_name(libc::SIGSEGV), "SEGV");
        assert_eq!(signal_name(libc::SIGABRT), "ABRT");
        assert_eq!(signal_name(0), "n/a");
    }
}
