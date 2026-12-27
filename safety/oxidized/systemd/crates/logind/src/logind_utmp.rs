//! `src/login/logind-utmp.c`: the terminals of sessions that get one late.
//!
//! sshd asks for a session before it has a terminal, and only tells utmp about it. This is good enough to show, and to
//! find out whether somebody is there.

use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::inotify_util::{INOTIFY_EVENT_MAX, inotify_add_watch, inotify_events, inotify_init1};
use sd_basic::io_util::loop_read;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::path_util::path_startswith;
use sd_basic::pidref::PidRef;
use sd_basic::process_util::pid_is_valid;
use sd_basic::{Errno, Result, log_debug, log_full_errno, log_warning_errno};
use sd_event::PRIORITY_IDLE;

use crate::logind::Manager;
use crate::logind_core::manager_get_session_by_leader;
use crate::logind_session::{SessionType, TtyValidity, session_save};

const UTMPX_FILE: &str = "/var/run/utmp";

pub fn manager_read_utmp(m: &mut Manager) -> Result {
    let fd = match open(
        UTMPX_FILE,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => {
            log_debug!("{UTMPX_FILE} does not exist, ignoring.");
            return Ok(());
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to read {UTMPX_FILE}, ignoring");
            return Ok(());
        }
    };

    loop {
        let mut u = MaybeUninit::<libc::utmpx>::zeroed();
        // SAFETY: all zero is a valid utmpx, as is anything that is read into it.
        let buffer = unsafe {
            std::slice::from_raw_parts_mut(u.as_mut_ptr().cast::<u8>(), size_of::<libc::utmpx>())
        };
        match loop_read(fd.as_fd(), buffer, false) {
            Ok(n) if n == buffer.len() => (),
            Ok(_) => return Ok(()),
            Err(e) => {
                log_warning_errno!(e, "Failed to read {UTMPX_FILE}, ignoring");
                return Ok(());
            }
        }
        // SAFETY: as above.
        let u = unsafe { u.assume_init() };
        if u.ut_type != libc::USER_PROCESS || !pid_is_valid(u.ut_pid) {
            continue;
        }

        let line: Vec<u8> = u
            .ut_line
            .iter()
            .map(|c| *c as u8)
            .take_while(|c| *c != 0)
            .collect();
        let t = String::from_utf8_lossy(&line);
        let t = path_startswith(&t, "/dev/").unwrap_or(&t);
        if t.is_empty() {
            continue;
        }

        let Ok(Some(s)) = manager_get_session_by_leader(m, &PidRef::from_pid(u.ut_pid)) else {
            continue;
        };
        let session = &mut m[s];
        if session.type_ != SessionType::Tty {
            continue;
        }

        if session.tty_validity == Some(TtyValidity::FromUtmp) && session.tty.as_deref() != Some(t)
        {
            // A connection that is shared by several SSH sessions, so nothing in here can be trusted, now or later.
            session.tty = None;
            session.tty_validity = Some(TtyValidity::UtmpInconsistent);
            log_debug!(
                "Session '{}' has inconsistent TTY information, dropping TTY information.",
                session.id
            );
        } else if session.tty.is_some() || session.tty_validity.is_some() {
            continue;
        } else {
            session.tty = Some(t.into());
            session.tty_validity = Some(TtyValidity::FromUtmp);
            log_debug!(
                "Acquired TTY information '{t}' from utmp for session '{}'.",
                session.id
            );
        }
        let _ = session_save(m, s);
    }
}

fn manager_dispatch_utmp(m: &mut Manager, buffer: &[u8]) {
    const LOST: u32 = libc::IN_ATTRIB
        | libc::IN_DELETE_SELF
        | libc::IN_MOVE_SELF
        | libc::IN_Q_OVERFLOW
        | libc::IN_UNMOUNT;
    for event in inotify_events(buffer, LOG_DEBUG) {
        // The watch is for a file that may be gone, there can be another one with that name.
        if event.mask & LOST != 0 {
            manager_connect_utmp(m);
        }
        let _ = manager_read_utmp(m);
    }
}

pub fn manager_connect_utmp(m: &mut Manager) {
    let r = (|| {
        let fd = inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)?;
        let mask = libc::IN_MODIFY | libc::IN_MOVE_SELF | libc::IN_DELETE_SELF | libc::IN_ATTRIB;
        inotify_add_watch(fd.as_fd(), UTMPX_FILE, mask)?;
        let handler = Rc::new(|m: &mut Manager, _, fired| {
            let sd_event::Fired::Io { fd, .. } = fired else {
                return Ok(());
            };
            let mut buffer = [0; INOTIFY_EVENT_MAX];
            // SAFETY: the source owns the descriptor, and exists while its handler starts.
            let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
            match nix::unistd::read(fd, &mut buffer) {
                Ok(n) => manager_dispatch_utmp(m, &buffer[..n]),
                Err(Errno::EAGAIN | Errno::EINTR) => (),
                Err(e) => return Err(e),
            }
            Ok(())
        });
        m.daemon
            .event
            .add_io_owned(fd, libc::EPOLLIN as u32, handler)
    })();

    let source = match r {
        Ok(source) => {
            if let Err(e) = m.daemon.event.set_priority(source, PRIORITY_IDLE) {
                log_warning_errno!(e, "Failed to adjust utmp event source priority, ignoring");
            }
            m.daemon.event.set_description(source, "utmp");
            Some(source)
        }
        Err(e) => {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(
                level,
                e,
                "Failed to create inotify watch on {UTMPX_FILE}, ignoring"
            );
            None
        }
    };
    let mut old = std::mem::replace(&mut m.utmp_event_source, source);
    m.daemon.event.drop_source(&mut old);
}

pub fn manager_reconnect_utmp(m: &mut Manager) {
    if m.utmp_event_source.is_none() {
        manager_connect_utmp(m);
    }
}
