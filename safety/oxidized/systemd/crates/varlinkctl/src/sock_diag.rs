//! The listening sockets of the system, from the kernel's `sock_diag` netlink interface.

use nix::sys::socket::{MsgFlags, recv, send};
use sd_basic::socket_util::socket;
use sd_basic::{Errno, Result, log_warning_errno};
use std::os::fd::AsRawFd;

const NETLINK_SOCK_DIAG: i32 = 4;
const SOCK_DIAG_BY_FAMILY: u16 = 20;
const TCP_LISTEN: u8 = 10;
const UDIAG_SHOW_NAME: u32 = 1 << 0;
const UDIAG_SHOW_VFS: u32 = 1 << 1;
const UNIX_DIAG_NAME: u16 = 0;
const UNIX_DIAG_VFS: u16 = 1;

const NLMSG_HDRLEN: usize = 16;
const UNIX_DIAG_MSG_SIZE: usize = 16;

/// A listening `AF_UNIX` stream socket that is bound to the file system.
pub struct UnixSocket {
    /// As it was given to `bind()`, so possibly relative or without a trailing NUL.
    pub name: Vec<u8>,
    /// The lower 32 bits of the inode number.
    pub ino: u32,
    /// The device in the encoding of the kernel, not that of `stat()`.
    pub dev: u32,
}

fn u16_at(p: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(p.get(i..i + 2)?.try_into().ok()?))
}

fn u32_at(p: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(p.get(i..i + 4)?.try_into().ok()?))
}

/// Splits off a part with its length in front, and the padding after it.
fn split(p: &[u8], len: usize, header: usize) -> Option<(&[u8], &[u8])> {
    if len < header {
        return None;
    }
    Some((
        p.get(header..len)?,
        &p[len.next_multiple_of(4).min(p.len())..],
    ))
}

fn parse_socket(p: &[u8]) -> Option<UnixSocket> {
    let (socket_type, state) = (*p.get(1)?, *p.get(2)?);
    if i32::from(socket_type) != libc::SOCK_STREAM || state != TCP_LISTEN {
        return None;
    }
    let (mut name, mut vfs) = (None, None);
    let mut rest = p.get(UNIX_DIAG_MSG_SIZE..)?;
    while !rest.is_empty() {
        let len = usize::from(u16_at(rest, 0)?);
        let attribute = u16_at(rest, 2)?;
        let (value, next) = split(rest, len, 4)?;
        match attribute {
            UNIX_DIAG_NAME => name = Some(value.to_vec()),
            UNIX_DIAG_VFS => vfs = u32_at(value, 0).zip(u32_at(value, 4)),
            _ => {}
        }
        rest = next;
    }
    let (ino, dev) = vfs?;
    Some(UnixSocket {
        name: name?,
        ino,
        dev,
    })
}

pub fn listening_unix_sockets() -> Result<Vec<UnixSocket>> {
    let fd = socket(
        libc::AF_NETLINK,
        libc::SOCK_RAW | libc::SOCK_CLOEXEC,
        NETLINK_SOCK_DIAG,
    )?;

    let mut request = Vec::new();
    // struct nlmsghdr, then struct unix_diag_req.
    request.extend((NLMSG_HDRLEN as u32 + 24).to_ne_bytes());
    request.extend(SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    request.extend(((libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16).to_ne_bytes());
    request.extend([0; 8]);
    request.extend([libc::AF_UNIX as u8, 0, 0, 0]);
    request.extend((1u32 << TCP_LISTEN).to_ne_bytes());
    request.extend(0u32.to_ne_bytes());
    request.extend((UDIAG_SHOW_NAME | UDIAG_SHOW_VFS).to_ne_bytes());
    request.extend([0; 8]);
    send(fd.as_raw_fd(), &request, MsgFlags::empty())?;

    let mut sockets = Vec::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = match recv(fd.as_raw_fd(), &mut buf, MsgFlags::empty()) {
            Err(Errno::EINTR) => continue,
            r => r?,
        };
        let mut rest = &buf[..n];
        while !rest.is_empty() {
            let (len, message_type) = u32_at(rest, 0).zip(u16_at(rest, 4)).ok_or(Errno::EBADMSG)?;
            let (payload, next) = split(rest, len as usize, NLMSG_HDRLEN).ok_or(Errno::EBADMSG)?;
            rest = next;
            match i32::from(message_type) {
                libc::NLMSG_DONE => return Ok(sockets),
                libc::NLMSG_ERROR => {
                    let error = u32_at(payload, 0).ok_or(Errno::EBADMSG)? as i32;
                    let error = Errno::from_raw(error.saturating_neg());
                    if sockets.is_empty() {
                        return Err(error);
                    }
                    log_warning_errno!(error, "Error in AF_UNIX socket dump entry, ignoring");
                }
                _ => sockets.extend(parse_socket(payload)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixListener;

    #[test]
    fn finds_a_socket_of_ours() {
        // Not below $TMPDIR, which can be too long for the address of a socket.
        let path = format!("/tmp/sock-diag-{}", std::process::id());
        let _listener = UnixListener::bind(&path).unwrap();
        let st = std::fs::metadata(&path).unwrap();
        std::fs::remove_file(&path).unwrap();

        let name = path.as_bytes();
        let sockets = listening_unix_sockets().unwrap();
        let ours = sockets
            .iter()
            .find(|s| s.name.strip_suffix(&[0]).unwrap_or(&s.name) == name)
            .unwrap();
        assert_eq!(ours.ino, st.ino() as u32);
    }
}
