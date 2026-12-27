//! `src/coredump/coredump-worker.c`: receives one core file from the kernel, in a process of its own.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use nix::sys::socket::{MsgFlags, recv, send};
use sd_basic::errno::errno_is_transient;
use sd_basic::fd_util::fd_nonblock;
use sd_basic::log::{LogTarget, log_get_target, log_on_console, log_set_target_and_open};
use sd_basic::process_util::set_oom_score_adjust;
use sd_basic::socket_util::next_datagram_size_fd;
use sd_basic::time::Usec;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};
use sd_daemon_shared::daemon::{event_loop, set_signal_exit};
use sd_daemon_shared::{Daemon, application};
use sd_event::{Fired, SourceId};
use sd_shared::log_error_synthetic;

use crate::coredump_config::CoredumpConfig;
use crate::coredump_context::{
    CoredumpContext, coredump_context_is_journald, coredump_context_new,
    coredump_context_parse_from_peer,
};
use crate::coredump_kernel_helper::log_process;
use crate::coredump_send::coredump_send_to_container;
use crate::coredump_submit::coredump_submit;

const COREDUMP_REQ_SIZE_MAX: usize = 4096;

// From linux/coredump.h
const COREDUMP_KERNEL: u64 = 1 << 0;
const COREDUMP_USERSPACE: u64 = 1 << 1;
const COREDUMP_REJECT: u64 = 1 << 2;
const COREDUMP_WAIT: u64 = 1 << 3;
/// Request and acknowledgement are both `{ u32, u32, u64 }`, at least.
const COREDUMP_REQ_SIZE_VER0: usize = 16;
const COREDUMP_ACK_SIZE_VER0: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CoredumpHandshakeState {
    WaitingRequest,
    SendingAck,
    WaitingMarker,
    Done,
}

struct HandshakeContext {
    daemon: Daemon<HandshakeContext>,
    state: CoredumpHandshakeState,
    /// The size that the kernel says the acknowledgement may have.
    size_ack: u32,
}

application!(HandshakeContext, daemon);

macro_rules! log_debug_synthetic {
    ($errno:expr, $($arg:tt)+) => {{
        log_debug!($($arg)+);
        Err($errno)
    }};
}

/// `None` stands for "try again".
fn transient<T>(r: Result<T>, what: &str) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if errno_is_transient(e) => Ok(None),
        Err(e) => Err(log_debug_errno!(e, "Failed to {what}")),
    }
}

fn handshake_process_request(hc: &mut HandshakeContext, s: SourceId, fd: BorrowedFd<'_>) -> Result {
    let Some(n) = transient(next_datagram_size_fd(fd), "determine coredump request size")? else {
        return Ok(());
    };
    if n < COREDUMP_REQ_SIZE_VER0 {
        return log_debug_synthetic!(
            Errno::EBADMSG,
            "Acquired coredump request size is too small ({n} < {COREDUMP_REQ_SIZE_VER0})."
        );
    }
    if n > COREDUMP_REQ_SIZE_MAX {
        return log_debug_synthetic!(
            Errno::EBADMSG,
            "Acquired coredump request size is too large ({n} > {COREDUMP_REQ_SIZE_MAX})."
        );
    }

    let mut buf = [0; COREDUMP_REQ_SIZE_MAX];
    let r = recv(fd.as_raw_fd(), &mut buf[..n], MsgFlags::empty());
    let Some(n) = transient(r, "receive coredump request")? else {
        return Ok(());
    };
    if n < COREDUMP_REQ_SIZE_VER0 {
        return log_debug_synthetic!(
            Errno::EBADMSG,
            "Received coredump request size is too small ({n} < {COREDUMP_REQ_SIZE_VER0})."
        );
    }
    let word = |i: usize| u32::from_ne_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
    let (size, size_ack) = (word(0), word(4));
    let mut mask = [0; 8];
    mask.copy_from_slice(&buf[8..16]);
    let mask = u64::from_ne_bytes(mask);
    if n != size as usize {
        return log_debug_synthetic!(
            Errno::EBADMSG,
            "Received coredump request size does not match with the size specified in the request ({n} != {size})."
        );
    }
    if (size_ack as usize) < COREDUMP_ACK_SIZE_VER0 {
        return log_debug_synthetic!(
            Errno::EBADMSG,
            "Received coredump request with too small ack size ({size_ack} < {COREDUMP_ACK_SIZE_VER0})."
        );
    }
    let required = COREDUMP_KERNEL | COREDUMP_USERSPACE | COREDUMP_REJECT | COREDUMP_WAIT;
    if mask & required != required {
        return log_debug_synthetic!(
            Errno::EBADMSG,
            "Received coredump request with insufficient flags ({mask:x})."
        );
    }

    hc.size_ack = size_ack;
    log_debug!("Received coredump request, sending coredump ack.");
    hc.state = CoredumpHandshakeState::SendingAck;
    hc.daemon
        .event
        .set_io_events(s, libc::EPOLLOUT as u32)
        .map_err(|e| log_debug_errno!(e, "Failed to set IO events"))
}

/// Asks the kernel to send the core file, and to keep the process around until we are done.
fn handshake_send_ack(hc: &mut HandshakeContext, s: SourceId, fd: BorrowedFd<'_>) -> Result {
    let size = COREDUMP_ACK_SIZE_VER0.min(hc.size_ack as usize);
    let mut ack = [0; COREDUMP_ACK_SIZE_VER0];
    ack[..4].copy_from_slice(&(size as u32).to_ne_bytes());
    ack[8..].copy_from_slice(&(COREDUMP_KERNEL | COREDUMP_WAIT).to_ne_bytes());

    let r = send(fd.as_raw_fd(), &ack[..size], MsgFlags::MSG_NOSIGNAL);
    let Some(n) = transient(r, "send coredump ack")? else {
        return Ok(());
    };
    if n != size {
        return log_debug_synthetic!(
            Errno::ESTALE,
            "Sent size does not match with the size of coredump ack ({n} != {size})."
        );
    }

    log_debug!("Sent coredump ack, waiting for marker.");
    hc.state = CoredumpHandshakeState::WaitingMarker;
    hc.daemon
        .event
        .set_io_events(s, libc::EPOLLIN as u32)
        .map_err(|e| log_debug_errno!(e, "Failed to set IO events"))
}

fn handshake_process_marker(hc: &mut HandshakeContext, fd: BorrowedFd<'_>) -> Result {
    let mut mark = [0; 4];
    let r = recv(fd.as_raw_fd(), &mut mark, MsgFlags::empty());
    let Some(n) = transient(r, "receive marker")? else {
        return Ok(());
    };
    if n != mark.len() {
        return log_debug_synthetic!(Errno::EBADMSG, "Received marker with invalid size ({n}).");
    }

    // enum coredump_mark
    match u32::from_ne_bytes(mark) {
        0 => {
            log_debug!("Sent coredump ack message is accepted, reading coredump data.");
            hc.state = CoredumpHandshakeState::Done;
            hc.daemon.exit(0);
            Ok(())
        }
        1 => log_debug_synthetic!(
            Errno::ENOBUFS,
            "Sent coredump ack message is refused as its size is too small."
        ),
        2 => log_debug_synthetic!(
            Errno::EMSGSIZE,
            "Sent coredump ack message is refused as its size is too large."
        ),
        3 => log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Sent coredump ack message is refused as it contains unsupported flags."
        ),
        4 => log_debug_synthetic!(
            Errno::EINVAL,
            "Sent coredump ack message is refused as it contains conflicting flags."
        ),
        mark => log_debug_synthetic!(
            Errno::EBADMSG,
            "Sent coredump ack message is refused with unknown reason ({mark})."
        ),
    }
}

fn on_handshake_io(
    hc: &mut HandshakeContext,
    s: SourceId,
    fd: BorrowedFd<'_>,
    revents: u32,
) -> Result {
    if revents & (libc::EPOLLHUP | libc::EPOLLERR) as u32 != 0 {
        log_debug!("Received EPOLLHUP and/or EPOLLERR.");
        return Err(Errno::EIO);
    }
    match hc.state {
        CoredumpHandshakeState::WaitingRequest => handshake_process_request(hc, s, fd),
        CoredumpHandshakeState::SendingAck => handshake_send_ack(hc, s, fd),
        CoredumpHandshakeState::WaitingMarker => handshake_process_marker(hc, fd),
        CoredumpHandshakeState::Done => Ok(()),
    }
}

/// After this the core file can be read from the socket.
fn coredump_handshake(context: &CoredumpContext) -> Result {
    let input_fd = context.input_fd.as_ref().ok_or(Errno::EBADF)?;
    let mut hc = HandshakeContext {
        daemon: Daemon::new()
            .map_err(|e| log_error_errno!(e, "Failed to allocate sd-event object"))?,
        state: CoredumpHandshakeState::WaitingRequest,
        size_ack: 0,
    };
    hc.daemon
        .event
        .add_io(
            input_fd.as_raw_fd(),
            libc::EPOLLIN as u32,
            Rc::new(|hc: &mut HandshakeContext, s, fired| {
                if let Fired::Io { fd, revents } = fired {
                    // SAFETY: the context owns the descriptor, and outlives the event loop.
                    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
                    let r = on_handshake_io(hc, s, fd, revents);
                    hc.daemon.exit_on_failure(r);
                }
                Ok(())
            }),
        )
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to add IO event source for kernel coredump socket"
            )
        })?;
    set_signal_exit(&mut hc)
        .map_err(|e| log_error_errno!(e, "Failed to enable signal event sources"))?;

    log_debug!("Processing coredump request.");
    event_loop(&mut hc).map_err(|e| log_error_errno!(e, "Failed to process coredump request"))?;

    // Not if we were told to terminate.
    if hc.state != CoredumpHandshakeState::Done {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Processing coredump request is cancelled."
        ));
    }
    Ok(())
}

pub fn coredump_worker(config: &CoredumpConfig, coredump_fd: OwnedFd, timestamp: Usec) -> Result {
    // It might be journald that crashed.
    let saved_target = (!log_on_console()).then(|| {
        let target = log_get_target();
        log_set_target_and_open(LogTarget::Kmsg);
        target
    });

    // Only the manager is protected from the OOM killer.
    if let Err(e) = set_oom_score_adjust(500) {
        log_debug_errno!(e, "Failed to reset OOM score, ignoring");
    }

    let mut context = coredump_context_new();
    context.input_fd = Some(coredump_fd);
    context.timestamp = timestamp;
    coredump_context_parse_from_peer(&mut context)?;

    if let Some(target) = saved_target
        && !coredump_context_is_journald(&context)
    {
        log_set_target_and_open(target);
    }
    log_process(&context);

    coredump_handshake(&context)?;
    if let Some(fd) = &context.input_fd {
        let _ = fd_nonblock(fd.as_fd(), false);
    }

    if matches!(coredump_send_to_container(&mut context), Ok(true)) {
        return Ok(());
    }
    coredump_submit(config, &mut context)
}
