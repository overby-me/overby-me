use crate::errno::errno_is_privilege;
use crate::io_util::fd_wait_for_event;
use crate::log::LOG_DEBUG;
use crate::time::{USEC_PER_SEC, Usec};
use crate::{Errno, Result};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};

const LOOPBACK_SETUP_TIMEOUT_USEC: Usec = 5 * USEC_PER_SEC;
const LOOPBACK_IFINDEX: u32 = 1;

const NLMSG_HDRLEN: usize = 16;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_ACK: u16 = 4;
const IFA_LOCAL: u16 = 2;
const IFA_FLAGS: u16 = 8;
const IFA_F_NOPREFIXROUTE: u32 = 0x200;

/// Just enough of rtnetlink for a few requests on the loopback interface.
struct Rtnl {
    fd: OwnedFd,
    seq: u32,
}

impl Rtnl {
    fn open() -> Result<Self> {
        let kind = libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        // SAFETY: takes no pointers.
        let fd =
            Errno::result(unsafe { libc::socket(libc::AF_NETLINK, kind, libc::NETLINK_ROUTE) })?;
        // SAFETY: the kernel just returned it, nobody else owns it.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self { fd, seq: 0 })
    }

    /// Returns the payload of the answer, which is empty for a mere acknowledgement.
    fn call(&mut self, kind: u16, flags: u16, payload: &[u8]) -> Result<Vec<u8>> {
        self.seq += 1;
        let mut m = Vec::with_capacity(NLMSG_HDRLEN + payload.len());
        m.extend(((NLMSG_HDRLEN + payload.len()) as u32).to_ne_bytes());
        m.extend(kind.to_ne_bytes());
        m.extend((NLM_F_REQUEST | flags).to_ne_bytes());
        m.extend(self.seq.to_ne_bytes());
        m.extend(0u32.to_ne_bytes());
        m.extend(payload);
        nix::unistd::write(&self.fd, &m)?;

        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if fd_wait_for_event(self.fd.as_fd(), libc::POLLIN, LOOPBACK_SETUP_TIMEOUT_USEC)? == 0 {
                return Err(Errno::ETIMEDOUT);
            }
            let n = nix::unistd::read(&self.fd, &mut buf)?;
            let mut rest = &buf[..n];
            while rest.len() >= NLMSG_HDRLEN {
                let word =
                    |i: usize| u32::from_ne_bytes([rest[i], rest[i + 1], rest[i + 2], rest[i + 3]]);
                let len = (word(0) as usize).clamp(NLMSG_HDRLEN, rest.len());
                let (kind, seq) = (word(4) as u16, word(8));
                let body = &rest[NLMSG_HDRLEN..len];
                if seq == self.seq {
                    if i32::from(kind) != libc::NLMSG_ERROR {
                        return Ok(body.to_vec());
                    }
                    let e = body
                        .first_chunk()
                        .map(|b| i32::from_ne_bytes(*b))
                        .ok_or(Errno::EBADMSG)?;
                    return if e == 0 {
                        Ok(Vec::new())
                    } else {
                        Err(Errno::from_raw(-e))
                    };
                }
                rest = &rest[len.next_multiple_of(4).min(rest.len())..];
            }
        }
    }

    /// Requests about the interface itself start with a struct ifinfomsg.
    fn link(&mut self, kind: u16, ack: u16, flags: u32, change: u32) -> Result<Vec<u8>> {
        let mut m = vec![0u8; 4];
        for word in [LOOPBACK_IFINDEX, flags, change] {
            m.extend(word.to_ne_bytes());
        }
        self.call(kind, ack, &m)
    }

    fn is_up(&mut self) -> Result<bool> {
        let link = self.link(libc::RTM_GETLINK, 0, 0, 0)?;
        let flags = link
            .get(8..12)
            .and_then(|b| b.first_chunk())
            .ok_or(Errno::EBADMSG)?;
        Ok(u32::from_ne_bytes(*flags) & libc::IFF_UP as u32 != 0)
    }

    fn add_address(&mut self, family: i32, prefixlen: u8, address: &[u8], flags: u32) -> Result {
        // struct ifaddrmsg: the flags there are too small for all of them.
        let mut m = vec![family as u8, prefixlen, 0, libc::RT_SCOPE_HOST];
        m.extend(LOOPBACK_IFINDEX.to_ne_bytes());
        for (kind, value) in [
            (
                IFA_FLAGS,
                &(libc::IFA_F_PERMANENT | flags).to_ne_bytes()[..],
            ),
            (IFA_LOCAL, address),
        ] {
            m.extend((4 + value.len() as u16).to_ne_bytes());
            m.extend(kind.to_ne_bytes());
            m.extend(value);
        }
        self.call(libc::RTM_NEWADDR, NLM_F_ACK, &m).map(drop)
    }
}

fn log_address(r: Result, address: &str) {
    match r {
        Ok(()) => log_debug!("Successfully added address {address} to loopback interface"),
        Err(e @ Errno::EEXIST) => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "{address} has already been added to loopback interface"
            );
        }
        Err(e) => {
            log_debug_errno!(e, "Failed to add address {address} to loopback interface");
        }
    }
}

/// Brings the loopback interface up. The addresses are what the kernel adds then as well, but only
/// some time later. Whether that works does not count.
pub fn loopback_setup() -> Result {
    let mut rtnl =
        Rtnl::open().map_err(|e| log_warning_errno!(e, "Failed to open netlink, ignoring"))?;
    let r = rtnl.add_address(libc::AF_INET, 8, &[127, 0, 0, 1], 0);
    log_address(r, "127.0.0.1");
    let v6 = std::net::Ipv6Addr::LOCALHOST.octets();
    let r = rtnl.add_address(libc::AF_INET6, 128, &v6, IFA_F_NOPREFIXROUTE);
    log_address(r, "::1");

    let up = libc::IFF_UP as u32;
    match rtnl.link(libc::RTM_SETLINK, NLM_F_ACK, up, up) {
        Ok(_) => {
            log_debug!("Successfully brought loopback interface up");
            Ok(())
        }
        Err(e) => {
            log_debug_errno!(e, "Failed to bring loopback interface up");
            // The usual situation in a container without privileges.
            if errno_is_privilege(e) {
                match rtnl.is_up() {
                    Ok(true) => {
                        log_debug!(
                            "Configuring loopback failed, but device is already up, suppressing failure."
                        );
                        return Ok(());
                    }
                    Ok(false) => {}
                    Err(e) => {
                        log_debug_errno!(
                            e,
                            "Failed to check if loopback device might already be up, ignoring"
                        );
                    }
                }
            }
            Err(log_warning_errno!(
                e,
                "Failed to configure loopback network device, ignoring"
            ))
        }
    }
}

#[cfg(test)]
#[path = "tests/loopback_setup.rs"]
mod tests;
