//! Kinds of event sources that sd-event leaves to its users: signals and children.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::rc::Rc;

use sd_basic::common_signal::{SignalInfo, sigrtmin18_handler};
use sd_basic::pidref::PidRef;
use sd_basic::signal_util::{sigprocmask, sigset_new};
use sd_basic::{Errno, Result};
use sd_event::pressure::PressureWatch;
use sd_event::{EventLoop, HasEventLoop, SourceId};

pub type SignalHandler<M> = Rc<dyn Fn(&mut M, &SignalInfo)>;

fn signal_fd(signo: i32) -> Result<OwnedFd> {
    let set = sigset_new(&[signo])?;
    sigprocmask(libc::SIG_BLOCK, Some(&set))?;
    // SAFETY: the kernel copies the set.
    let fd = unsafe { libc::signalfd(-1, &raw const set, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC) };
    // SAFETY: the descriptor is new and owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(Errno::result(fd)?) })
}

/// `sd_event_add_signal()` with `SD_EVENT_SIGNAL_PROCMASK`: blocks the signal, for all threads there will be.
pub fn add_signal<M: 'static>(
    event: &mut EventLoop<M>,
    signo: i32,
    handler: SignalHandler<M>,
) -> Result<SourceId> {
    let fd = signal_fd(signo)?;
    event.add_io_owned(
        fd,
        libc::EPOLLIN as u32,
        Rc::new(move |m, _, fired| {
            let sd_event::Fired::Io { fd, .. } = fired else {
                return Ok(());
            };
            // SAFETY: the source owns the descriptor, and exists while its handler runs.
            let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
            if let Some(si) = SignalInfo::try_read(fd)? {
                handler(m, &si);
            }
            Ok(())
        }),
    )
}

/// Lets the service manager and `systemctl kill` change logging, release memory and the like.
pub fn add_sigrtmin18<M: 'static>(event: &mut EventLoop<M>) -> Result<SourceId> {
    add_signal(
        event,
        libc::SIGRTMIN() + 18,
        Rc::new(|_, si| sigrtmin18_handler(si)),
    )
}

/// `sd_event_add_memory_pressure()` with the default handler.
pub fn add_memory_pressure<M: HasEventLoop + 'static>(
    event: &mut EventLoop<M>,
) -> Result<SourceId> {
    event.add_pressure(PressureWatch::new("memory")?, None)
}

/// How a child ended, as in `siginfo_t`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildStatus {
    pub pid: libc::pid_t,
    /// `CLD_EXITED`, `CLD_KILLED` or `CLD_DUMPED`
    pub code: i32,
    /// The exit status, or the signal.
    pub status: i32,
}

pub type ChildHandler<M> = Rc<dyn Fn(&mut M, &PidRef, ChildStatus)>;

/// `event_add_child_pidref()` with `WEXITED`: calls `handler` once, after the child has been waited for.
pub fn add_child<M: HasEventLoop + 'static>(
    m: &mut M,
    child: PidRef,
    handler: ChildHandler<M>,
) -> Result<SourceId> {
    let fd = child.fd.as_ref().ok_or(Errno::EOPNOTSUPP)?.as_raw_fd();
    m.event_loop().add_io(
        fd,
        libc::EPOLLIN as u32,
        Rc::new(move |m, source, _| {
            // SAFETY: all zero is a valid siginfo_t.
            let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: the pointer refers to a siginfo_t.
            Errno::result(unsafe {
                libc::waitid(
                    libc::P_PIDFD,
                    fd as libc::id_t,
                    &raw mut si,
                    libc::WEXITED | libc::WNOHANG,
                )
            })?;
            // SAFETY: the field is there for SIGCHLD, and zero if there is nothing to report.
            let pid = unsafe { si.si_pid() };
            if pid == 0 {
                return Ok(());
            }
            // SAFETY: as above.
            let status = unsafe { si.si_status() };
            m.event_loop().remove(source);
            handler(
                m,
                &child,
                ChildStatus {
                    pid,
                    code: si.si_code,
                    status,
                },
            );
            Ok(())
        }),
    )
}
