//! `src/coredump/coredump-receive.c`: the service behind `systemd-coredump.socket`.

use std::os::fd::BorrowedFd;

use sd_basic::log::log_setup;
use sd_basic::pidref::pidref_set_pidfd_consume;
use sd_basic::socket_util::{cmsg_space, next_datagram_size_fd, recvmsg_safe};
use sd_basic::{Errno, Result, log_debug, log_error_errno};
use sd_shared::log_error_synthetic;

use crate::coredump_config::CoredumpConfig;
use crate::coredump_context::{coredump_context_new, coredump_context_parse_iovw};
use crate::coredump_submit::coredump_submit;

enum State {
    Payload,
    InputFdDone,
    PidFdDone,
}

/// Every field is a message. Up to three empty messages with a descriptor each follow: the core file, the pidfd
/// and the mount tree. Older versions, which may be the ones outside of a container, leave out the later ones.
pub fn coredump_receive(fd: BorrowedFd<'_>) -> Result {
    log_setup();
    log_debug!("Processing coredump received via socket...");
    let config = CoredumpConfig::load();

    let mut context = coredump_context_new();
    let mut state = State::Payload;
    loop {
        let l = next_datagram_size_fd(fd)
            .map_err(|e| log_error_errno!(e, "Failed to determine datagram size to read"))?;
        let mut iovec = vec![0; l];
        let mut mh = recvmsg_safe(
            fd,
            &mut iovec,
            cmsg_space(size_of::<i32>()),
            libc::MSG_CMSG_CLOEXEC,
        )
        .map_err(|e| log_error_errno!(e, "Failed to receive datagram"))?;

        if mh.size == 0 {
            let found = if mh.fds.len() == 1 {
                mh.fds.pop()
            } else {
                None
            };
            let Some(found) = found else {
                // The end of a stream of packets looks like an empty message, too.
                if mh.fds.is_empty() && !matches!(state, State::Payload) {
                    break;
                }
                return Err(log_error_synthetic!(
                    Errno::EBADMSG,
                    "Received zero length message with zero or more than one file descriptor(s), expected one."
                ));
            };
            state = match state {
                State::Payload => {
                    context.input_fd = Some(found);
                    State::InputFdDone
                }
                State::InputFdDone => {
                    context.pidref = pidref_set_pidfd_consume(found)
                        .map_err(|e| log_error_errno!(e, "Failed to initialize pidref"))?;
                    context.got_pidfd = true;
                    State::PidFdDone
                }
                State::PidFdDone => {
                    context.mount_tree_fd = Some(found);
                    break;
                }
            };
            continue;
        }

        if !matches!(state, State::Payload) {
            return Err(log_error_synthetic!(
                Errno::EBADMSG,
                "Received unexpected message with non-zero length."
            ));
        }
        if !mh.fds.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EBADMSG,
                "Received payload message with file descriptor(s), expected none."
            ));
        }
        iovec.truncate(mh.size);
        context.iovw.push(iovec);
    }

    coredump_context_parse_iovw(&mut context)?;
    coredump_submit(&config, &mut context)
}
