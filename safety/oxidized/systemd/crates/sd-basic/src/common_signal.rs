//! SIGRTMIN+18, with which every long-running service can be told to do something for debugging. The
//! value sent along says what, e.g. `kill -s RTMIN+18 -q 768 1` has PID 1 trim its memory.

use crate::errno::errno_is_transient;
use crate::log::{LOG_DEBUG, LogTarget, log_set_max_level, log_set_target_and_open};
use crate::process_util::pid_get_comm;
use crate::sd_messages::SD_MESSAGE_MEMORY_TRIM;
use crate::signal_util::{si_code_from_process, signal_to_string};
use crate::string_util::strna;
use crate::time::{format_timespan, now};
use crate::{Errno, Result};
use std::os::fd::{AsRawFd, BorrowedFd};

/// Added to a log level.
pub const LOG_LEVEL_BASE: i32 = 0x100;
pub const LOG_LEVEL_END: i32 = LOG_LEVEL_BASE + LOG_DEBUG;
pub const CONSOLE: i32 = 0x200;
pub const JOURNAL: i32 = 0x201;
pub const KMSG: i32 = 0x202;
pub const NULL: i32 = 0x203;
pub const MEMORY_PRESSURE: i32 = 0x300;
pub const MALLOC_INFO: i32 = 0x301;
/// From here on up to `PRIVATE_END` a service has commands of its own.
pub const PRIVATE_BASE: i32 = 0x500;
pub const PRIVATE_END: i32 = 0xfff;

/// What we want to know of a `struct signalfd_siginfo`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignalInfo {
    pub signo: i32,
    pub code: i32,
    /// Of the sender, if [`si_code_from_process`].
    pub pid: libc::pid_t,
    /// Only meaningful if `code` is `SI_QUEUE`.
    pub value: i32,
}

impl SignalInfo {
    /// Takes the next signal from a signalfd. A short read is `EIO`.
    pub fn read(fd: BorrowedFd) -> Result<Self> {
        // SAFETY: made of integers only, which may be zero.
        let mut si: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        let size = size_of_val(&si);
        // SAFETY: there is room for `size` bytes, and the integers may have any value.
        let n = Errno::result(unsafe { libc::read(fd.as_raw_fd(), (&raw mut si).cast(), size) })?;
        if n as usize != size {
            return Err(Errno::EIO);
        }
        Ok(Self {
            signo: si.ssi_signo as i32,
            code: si.ssi_code,
            pid: si.ssi_pid as i32,
            value: si.ssi_int,
        })
    }

    /// Like [`Self::read`], `None` if there is nothing to read.
    pub fn try_read(fd: BorrowedFd) -> Result<Option<Self>> {
        match Self::read(fd) {
            Err(e) if errno_is_transient(e) => Ok(None),
            r => r.map(Some),
        }
    }
}

/// `sd_event_trim_memory()`: hands unused memory of the allocator back to the kernel.
pub fn trim_memory() {
    log_debug!("Memory pressure event, trimming malloc() memory.");

    // SAFETY: only looks at the state of the allocator, which has locks for that.
    let mallinfo = || unsafe { libc::mallinfo2() };
    let before = mallinfo();
    let start = now(libc::CLOCK_MONOTONIC);
    // SAFETY: gives back unused memory only, which nothing points to.
    let trimmed = unsafe { libc::malloc_trim(0) };
    let period = now(libc::CLOCK_MONOTONIC) - start;
    let after = mallinfo();
    log_debug!(
        "{}",
        if trimmed > 0 {
            "Successfully trimmed some memory."
        } else {
            "Couldn't trim any memory."
        }
    );

    let l = before.hblkhd.saturating_sub(after.hblkhd) + before.arena.saturating_sub(after.arena);
    log_struct!(
        LOG_DEBUG,
        ["MESSAGE_ID" => SD_MESSAGE_MEMORY_TRIM, "TRIMMED_BYTES" => l, "TRIMMED_USEC" => period],
        "Memory trimming took {}, returned {l}B to OS.",
        format_timespan(period, 0)
    );
}

/// `malloc_info()` as text.
fn malloc_info() -> Result<String> {
    let mut buffer: *mut libc::c_char = std::ptr::null_mut();
    let mut size = 0;
    // SAFETY: both variables outlive the stream, which is closed below.
    let f = unsafe { libc::open_memstream(&raw mut buffer, &raw mut size) };
    if f.is_null() {
        return Err(Errno::last());
    }
    // SAFETY: the stream is open.
    let r = Errno::result(unsafe { libc::malloc_info(0, f) });
    // SAFETY: the stream is open, and not used afterwards.
    unsafe { libc::fclose(f) };
    // SAFETY: closing the stream has set the buffer and its size.
    let text = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(buffer.cast(), size) })
        .into_owned();
    // SAFETY: the buffer is from malloc() and ours, and the text is a copy.
    unsafe { libc::free(buffer.cast()) };
    r.map(|_| text)
}

/// Does what the signal asks for. Services with commands of their own look at those first.
pub fn sigrtmin18_handler(si: &SignalInfo) {
    let name = signal_to_string(si.signo);
    if !si_code_from_process(si.code) {
        log_notice!(
            "Received control signal {name} with unexpected .si_code {}, ignoring.",
            si.code
        );
        return;
    }
    let comm = pid_get_comm(si.pid).ok();
    let sender = format!("process {} ({})", si.pid, strna(comm.as_deref()));
    if si.code != libc::SI_QUEUE {
        log_notice!(
            "Received control signal {name} from {sender} without command value, ignoring."
        );
        return;
    }
    log_debug!(
        "Received control signal {name} from {sender} with command {:#010x}.",
        si.value
    );

    match si.value {
        v @ LOG_LEVEL_BASE..=LOG_LEVEL_END => drop(log_set_max_level(v - LOG_LEVEL_BASE)),
        CONSOLE => log_set_target_and_open(LogTarget::Console),
        JOURNAL => log_set_target_and_open(LogTarget::Journal),
        KMSG => log_set_target_and_open(LogTarget::Kmsg),
        NULL => log_set_target_and_open(LogTarget::Null),
        MEMORY_PRESSURE => trim_memory(),
        MALLOC_INFO => match malloc_info() {
            Ok(text) => log_info!("{text}"),
            Err(e) => drop(log_error_errno!(e, "Failed to invoke malloc_info()")),
        },
        v => {
            log_notice!("Received control signal {name} with unknown command {v:#010x}, ignoring.")
        }
    }
}

#[cfg(test)]
#[path = "tests/common_signal.rs"]
mod tests;
