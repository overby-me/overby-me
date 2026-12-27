//! `src/journal/journald-socket.c`: forwards entries in the export format.

use std::io::IoSlice;
use std::os::fd::AsFd;

use nix::sys::uio::writev;
use sd_basic::log::{LOG_WARNING, log_pri};
use sd_basic::socket_address::{
    SocketAddress, connect, socket_address_equal, socket_address_family,
};
use sd_basic::time::DualTimestamp;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full};
use sd_journal::log_debug_synthetic;

use crate::manager::Manager;

/// Whether there is somebody to forward to.
fn manager_open_forward_socket(m: &mut Manager) -> Result<bool> {
    let Some(addr) = m
        .config
        .forward_to_socket
        .as_ref()
        .filter(|_| m.namespace.is_none())
    else {
        return Ok(false);
    };
    if m.forward_socket_fd.is_some() {
        return Ok(true);
    }

    let family = socket_address_family(addr);
    if !matches!(
        family,
        libc::AF_UNIX | libc::AF_INET | libc::AF_INET6 | libc::AF_VSOCK
    ) {
        return Err(log_debug_synthetic!(
            Errno::ESOCKTNOSUPPORT,
            "Unsupported socket type for forward socket: {family}"
        ));
    }

    let fd = sd_basic::socket_util::socket(family, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
        .map_err(|e| log_debug_errno!(e, "Failed to create forward socket, ignoring"))?;
    connect(fd.as_fd(), &addr.sockaddr).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to connect to remote address for forwarding, ignoring"
        )
    })?;

    m.forward_socket_fd = Some(fd);
    log_debug!("Successfully connected to remote address for forwarding.");
    Ok(true)
}

/// Whether the value of `FIELD=value` has to be sent with its length in front,
/// see https://systemd.io/JOURNAL_EXPORT_FORMATS/#journal-export-format.
fn must_serialize(field: &[u8]) -> bool {
    field
        .iter()
        .skip_while(|c| **c != b'=')
        .skip(1)
        .any(|c| *c < b' ' && *c != b'\t')
}

pub fn manager_forward_socket(
    m: &mut Manager,
    iovec: &[&[u8]],
    ts: &DualTimestamp,
    priority: i32,
) -> Result {
    if log_pri(priority) > m.config.max_level_socket || !manager_open_forward_socket(m)? {
        return Ok(());
    }

    let mut out = Vec::with_capacity(iovec.iter().map(|i| i.len() + 10).sum::<usize>() + 80);
    for i in iovec {
        if must_serialize(i) {
            let Some(name) = i.iter().position(|c| *c == b'=').filter(|n| *n > 0) else {
                log_full!(
                    LOG_WARNING,
                    "Found invalid journal field, refusing to forward."
                );
                return Err(Errno::EBADMSG);
            };
            let value = &i[name + 1..];
            out.extend_from_slice(&i[..name]);
            out.push(b'\n');
            out.extend_from_slice(&(value.len() as u64).to_le_bytes());
            out.extend_from_slice(value);
        } else {
            out.extend_from_slice(i);
        }
        out.push(b'\n');
    }
    // systemd-journal-upload wants these two in entries.
    out.extend_from_slice(
        format!(
            "__REALTIME_TIMESTAMP={}\n__MONOTONIC_TIMESTAMP={}\n\n",
            ts.realtime, ts.monotonic
        )
        .as_bytes(),
    );

    if let Some(fd) = &m.forward_socket_fd
        && let Err(e) = writev(fd, &[IoSlice::new(&out)])
    {
        log_debug_errno!(e, "Failed to forward log message over socket");
        // It would probably fail again, so wait for a new connection.
        m.forward_socket_fd = None;
    }
    Ok(())
}

pub fn manager_reload_forward_socket(m: &mut Manager, old: Option<&SocketAddress>) {
    let same = match (&m.config.forward_to_socket, old) {
        (Some(a), Some(b)) => socket_address_equal(a, b),
        (a, b) => a.is_none() && b.is_none(),
    };
    // It is opened again when necessary.
    if !same {
        m.forward_socket_fd = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_need_the_length() {
        assert!(!must_serialize(b"A=b\tc"));
        assert!(must_serialize(b"A=b\nc"));
        assert!(must_serialize(b"A=\x01"));
        assert!(!must_serialize(b"A\n"));
        assert!(!must_serialize(b""));
    }
}
