//! Talking to plymouth, the splash screen during boot.

use crate::errno::errno_is_disconnect;
use crate::io_util::loop_write;
use crate::socket_address::{Sockaddr, connect};
use crate::socket_util::socket;
use crate::{Errno, Result};
use std::os::fd::{AsFd, OwnedFd};

const PLYMOUTH_SOCKET: &[u8] = b"\0/org/freedesktop/plymouthd";

/// Whether the error only says that plymouth is not running, or is about to exit.
pub fn errno_is_no_plymouth(e: Errno) -> bool {
    matches!(e, Errno::EAGAIN | Errno::ENOENT) || errno_is_disconnect(e)
}

/// `flags` can be `SOCK_NONBLOCK`.
pub fn plymouth_connect(flags: i32) -> Result<OwnedFd> {
    let fd = socket(
        libc::AF_UNIX,
        libc::SOCK_STREAM | libc::SOCK_CLOEXEC | flags,
        0,
    )?;
    connect(fd.as_fd(), &Sockaddr::Unix(PLYMOUTH_SOCKET.to_vec()))?;
    Ok(fd)
}

pub fn plymouth_send_raw(raw: &[u8], flags: i32) -> Result {
    loop_write(plymouth_connect(flags)?.as_fd(), raw)
}

/// The packet that has plymouth ask for a password.
pub fn plymouth_build_password_packet(message: &str) -> Result<Vec<u8>> {
    let length = u8::try_from(message.len() + 1).map_err(|_e| Errno::EMSGSIZE)?;
    let mut packet = vec![b'*', 2, length];
    packet.extend_from_slice(message.as_bytes());
    packet.push(0);
    Ok(packet)
}

fn send_and_log(raw: &[u8], what: &str) -> Result {
    plymouth_send_raw(raw, libc::SOCK_NONBLOCK).map_err(|e| {
        let level = if errno_is_no_plymouth(e) {
            crate::log::LOG_DEBUG
        } else {
            crate::log::LOG_WARNING
        };
        log_full_errno!(level, e, "{what}")
    })
}

/// Shows a message, and pauses the animation or lets it go on.
pub fn plymouth_send_msg(text: &str, pause_spinner: bool) -> Result {
    let length = u8::try_from(text.len() + 1).map_err(|_e| Errno::EMSGSIZE)?;
    let mut message = vec![b'M', 2, length];
    message.extend_from_slice(text.as_bytes());
    message.extend_from_slice(&[0, if pause_spinner { b'A' } else { b'a' }, 0]);
    send_and_log(&message, "Failed to communicate with plymouth, ignoring")
}

pub fn plymouth_hide_splash() -> Result {
    send_and_log(b"H\0", "Failed to communicate with plymouth")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_packet_has_length_and_terminator() {
        assert_eq!(
            plymouth_build_password_packet("Hi?").unwrap(),
            b"*\x02\x04Hi?\0"
        );
        assert!(plymouth_build_password_packet(&"x".repeat(254)).is_ok());
        assert_eq!(
            plymouth_build_password_packet(&"x".repeat(255)),
            Err(Errno::EMSGSIZE)
        );
    }
}
