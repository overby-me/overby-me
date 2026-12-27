//! What C's sd-event has built in: leaving the loop on a signal, and the watchdog of the service manager.

use std::os::fd::{AsRawFd, BorrowedFd};
use std::rc::Rc;

use sd_basic::common_signal::SignalInfo;
use sd_basic::env_util::getenv;
use sd_basic::parse_util::{parse_pid, safe_atou64};
use sd_basic::sd_daemon::sd_notify;
use sd_basic::signal_util::{signalfd_new, sigprocmask_many};
use sd_basic::time::{USEC_INFINITY, Usec, now, usec_add};
use sd_basic::{Errno, Result};
use sd_event::{Enabled, HasEventLoop, SourceId};

/// `sd_event_set_signal_exit()`, which is about SIGINT and SIGTERM: from now on they call `on_exit`.
pub fn set_signal_exit<M: HasEventLoop + 'static>(
    m: &mut M,
    signals: &[i32],
    on_exit: fn(&mut M),
) -> Result {
    sigprocmask_many(libc::SIG_BLOCK, signals)?;
    let fd = signalfd_new(signals, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC)?;
    let raw = fd.as_raw_fd();
    let handler = Rc::new(move |m: &mut M, _, _| {
        // SAFETY: the source, which is being dispatched, owns the descriptor.
        if SignalInfo::try_read(unsafe { BorrowedFd::borrow_raw(raw) })?.is_some() {
            on_exit(m);
        }
        Ok(())
    });
    let id = m
        .event_loop()
        .add_io_owned(fd, libc::EPOLLIN as u32, handler)?;
    m.event_loop().set_description(id, "signal-exit");
    Ok(())
}

/// How often the service manager wants to hear of us, if at all.
pub fn sd_watchdog_enabled() -> Result<Option<Usec>> {
    let Some(s) = getenv("WATCHDOG_USEC") else {
        return Ok(None);
    };
    let usec = safe_atou64(&s)?;
    if usec == 0 || usec == USEC_INFINITY {
        return Err(Errno::EINVAL);
    }
    if let Some(p) = getenv("WATCHDOG_PID")
        && parse_pid(&p)? != std::process::id() as libc::pid_t
    {
        return Ok(None);
    }
    Ok(Some(usec))
}

/// `sd_event_set_watchdog()`. Returns whether there is one.
pub fn set_watchdog<M: HasEventLoop + 'static>(m: &mut M) -> Result<bool> {
    let Some(period) = sd_watchdog_enabled()? else {
        return Ok(false);
    };
    let _ = sd_notify(false, "WATCHDOG=1");

    let next = move || usec_add(now(libc::CLOCK_MONOTONIC), period / 2);
    let handler = Rc::new(move |m: &mut M, id: SourceId, _| {
        let _ = sd_notify(false, "WATCHDOG=1");
        m.event_loop().set_time(id, next())?;
        m.event_loop().set_enabled(id, Enabled::OneShot)
    });
    let id =
        m.event_loop()
            .add_time(libc::CLOCK_MONOTONIC, next(), (period / 4).max(1), handler)?;
    m.event_loop().set_description(id, "watchdog");
    // It must not have to wait for all that is going on.
    m.event_loop()
        .set_priority(id, sd_event::PRIORITY_IMPORTANT)?;
    Ok(true)
}
