//! `src/shared/event-util.c`, and what sd-event has beyond the loop itself that programs with a
//! defined end need: signals, and leaving with an exit code.

use std::os::fd::{AsFd, RawFd};
use std::rc::Rc;

use sd_basic::errno::errno_of;
use sd_basic::pidfd_util::pidfd_send_signal;
use sd_basic::pidref::PidRef;
use sd_basic::sd_daemon::sd_watchdog_enabled;
use sd_basic::signal_util::{signalfd_new, sigprocmask_many};
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result};
use sd_event::{Enabled, EventLoop, HasEventLoop, SourceId};

use crate::daemon_util::sd_notify;

pub trait HasExit: HasEventLoop {
    /// Set once the loop is to end.
    fn exit_code(&mut self) -> &mut Option<i32>;

    /// In place of `sd_event_add_exit()`. Whatever is still set up may change the code.
    fn on_exit(&mut self) {}
}

/// `sd_event_exit()`: the last caller determines the code.
pub fn event_exit<M: HasExit>(m: &mut M, code: i32) {
    *m.exit_code() = Some(code);
}

/// `sd_event_loop()`: runs until somebody called `event_exit()`, and returns the code.
pub fn event_loop<M: HasExit>(m: &mut M) -> Result<i32> {
    while m.exit_code().is_none() {
        sd_event::run(m, USEC_INFINITY)?;
    }
    m.on_exit();
    Ok(m.exit_code().unwrap_or(0))
}

fn read_siginfo(fd: RawFd) -> Option<libc::signalfd_siginfo> {
    // SAFETY: a plain struct of integers.
    let mut si: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
    let size = size_of_val(&si);
    // SAFETY: the kernel writes at most the size of the struct, and any contents are valid.
    let n = unsafe { libc::read(fd, (&raw mut si).cast(), size) };
    (n == size as isize).then_some(si)
}

/// `sd_event_add_signal()` with `SD_EVENT_SIGNAL_PROCMASK`: the signals stay blocked afterwards.
pub fn event_add_signal<M: 'static>(
    event: &mut EventLoop<M>,
    signals: &[i32],
    handler: impl Fn(&mut M, &libc::signalfd_siginfo) -> Result + 'static,
) -> Result<SourceId> {
    sigprocmask_many(libc::SIG_BLOCK, signals)?;
    let fd = signalfd_new(signals, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC)?;
    event.add_io_owned(
        fd,
        libc::EPOLLIN as u32,
        Rc::new(move |m, _, fired| match fired {
            sd_event::Fired::Io { fd, .. } => read_siginfo(fd).map_or(Ok(()), |si| handler(m, &si)),
            _ => Err(Errno::EINVAL),
        }),
    )
}

/// `sd_event_set_signal_exit()`: SIGINT and SIGTERM end the loop.
pub fn event_set_signal_exit<M: HasExit + 'static>(m: &mut M) -> Result {
    event_add_signal(
        m.event_loop(),
        &[libc::SIGINT, libc::SIGTERM],
        |m: &mut M, _| {
            event_exit(m, 0);
            Ok(())
        },
    )
    .map(drop)
}

/// The part of a siginfo_t that comes with a signal somebody sent.
#[repr(C)]
struct SentSiginfo {
    signo: i32,
    errno: i32,
    code: i32,
    #[cfg(target_pointer_width = "64")]
    pad: i32,
    pid: libc::pid_t,
    uid: libc::uid_t,
    value: usize,
}

/// The kernel refuses codes that are not negative from us, so two bits tell that the signal was passed on, and that the code
/// was positive or 0 before.
fn forwarded_si_code(code: i32) -> i32 {
    const SI_FLAG_FORWARD: i32 = 1 << 30;
    const SI_FLAG_POSITIVE: i32 = 1 << 29;
    if code & (SI_FLAG_FORWARD | SI_FLAG_POSITIVE) != 0 {
        i32::MIN
    } else if code >= 0 {
        (-code - 1) | SI_FLAG_POSITIVE | SI_FLAG_FORWARD
    } else {
        code | SI_FLAG_FORWARD
    }
}

fn forwarded_siginfo(ssi: &libc::signalfd_siginfo) -> libc::siginfo_t {
    let sent = SentSiginfo {
        signo: ssi.ssi_signo as i32,
        errno: ssi.ssi_errno,
        code: forwarded_si_code(ssi.ssi_code),
        #[cfg(target_pointer_width = "64")]
        pad: 0,
        pid: ssi.ssi_pid as libc::pid_t,
        uid: ssi.ssi_uid,
        value: ssi.ssi_ptr as usize,
    };
    // SAFETY: all zero is a valid siginfo_t.
    let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: SentSiginfo is a prefix of siginfo_t.
    unsafe { (&raw mut si).cast::<SentSiginfo>().write(sent) };
    si
}

/// Passes these signals on to the child, for which a pidfd is needed: `EOPNOTSUPP`.
pub fn event_forward_signals<M: 'static>(
    event: &mut EventLoop<M>,
    child: &PidRef,
    signals: &[i32],
) -> Result<Vec<SourceId>> {
    let pidfd = child.pidfd().ok_or(Errno::EOPNOTSUPP)?;
    let pidfd = Rc::new(pidfd.try_clone_to_owned().map_err(|e| errno_of(&e))?);
    let mut sources = Vec::with_capacity(signals.len());
    for signo in signals {
        let pidfd = Rc::clone(&pidfd);
        let added = event_add_signal(event, &[*signo], move |_, ssi| {
            let si = forwarded_siginfo(ssi);
            pidfd_send_signal(pidfd.as_fd(), si.si_signo, Some(&si), 0)
        });
        match added {
            Ok(source) => sources.push(source),
            Err(e) => {
                sources.into_iter().for_each(|s| event.remove(s));
                return Err(e);
            }
        }
    }
    Ok(sources)
}

/// `sd_event_set_watchdog()`: tells the service manager that the loop is alive, if it wants to know.
pub fn event_set_watchdog<M: HasEventLoop + 'static>(event: &mut EventLoop<M>) -> Result<bool> {
    let Some(period) = sd_watchdog_enabled(false)? else {
        return Ok(false);
    };
    let ping = move |m: &mut M, id: SourceId, _: sd_event::Fired| {
        sd_notify("WATCHDOG=1");
        // Late enough to come together with others, and early enough for the next one to be in time.
        m.event_loop().set_time_relative(id, period / 2)?;
        m.event_loop().set_enabled(id, Enabled::OneShot)
    };
    sd_notify("WATCHDOG=1");
    event
        .add_time_relative(libc::CLOCK_MONOTONIC, period / 2, period / 4, Rc::new(ping))
        .map(|_| true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_of_a_forwarded_signal() {
        assert_eq!(forwarded_si_code(libc::SI_USER), -1);
        assert_eq!(forwarded_si_code(libc::SI_QUEUE), i32::MIN);
        // Any other negative one has these bits as well.
        assert_eq!(forwarded_si_code(libc::SI_TKILL), i32::MIN);
        assert_eq!(forwarded_si_code(libc::SI_KERNEL), -0x81);
    }

    #[test]
    fn a_forwarded_signal_tells_who_sent_it() {
        // SAFETY: a plain struct of integers.
        let mut ssi: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        ssi.ssi_signo = libc::SIGUSR1 as u32;
        ssi.ssi_pid = 47;
        ssi.ssi_uid = 11;
        ssi.ssi_ptr = 0x1234;
        let si = forwarded_siginfo(&ssi);
        assert_eq!((si.si_signo, si.si_code), (libc::SIGUSR1, -1));
        // SAFETY: these were set.
        let (pid, uid, value) = unsafe { (si.si_pid(), si.si_uid(), si.si_value()) };
        assert_eq!((pid, uid, value.sival_ptr as usize), (47, 11, 0x1234));
    }
}
