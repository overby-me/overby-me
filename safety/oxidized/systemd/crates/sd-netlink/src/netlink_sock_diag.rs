//! `netlink-sock-diag.c`: questions about `AF_UNIX` sockets.

use sd_basic::{Errno, Result};

use crate::Netlink;
use crate::linux::{NLM_F_ACK, NLM_F_DUMP, NLM_F_REQUEST};
use crate::netlink_message::{Message, NLMSG_HDRLEN};
use crate::netlink_types_sdnl::SOCK_DIAG_BY_FAMILY;

const AF_UNIX: u8 = libc::AF_UNIX as u8;

/// `struct unix_diag_msg`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnixDiagMsg {
    pub family: u8,
    /// `SOCK_STREAM` or alike.
    pub socket_type: u8,
    /// `TCP_LISTEN` or alike.
    pub state: u8,
    pub ino: u32,
    pub cookie: [u32; 2],
}

impl Message {
    /// `sd_sock_diag_message_new_unix()`: about the socket with this inode and cookie, see `socket_get_cookie()`.
    pub fn new_unix_diag(nl: &Netlink, inode: libc::ino_t, cookie: u64, show: u32) -> Result<Self> {
        let mut m = Self::new(nl, SOCK_DIAG_BY_FAMILY, NLM_F_REQUEST | NLM_F_ACK)?;
        m.put(NLMSG_HDRLEN, [AF_UNIX]);
        m.put(NLMSG_HDRLEN + 8, (inode as u32).to_ne_bytes());
        m.put(NLMSG_HDRLEN + 12, show.to_ne_bytes());
        m.put(NLMSG_HDRLEN + 16, (cookie as u32).to_ne_bytes());
        m.put(NLMSG_HDRLEN + 20, ((cookie >> 32) as u32).to_ne_bytes());
        Ok(m)
    }

    /// `sd_sock_diag_message_new_unix_dump()`: about all sockets whose state is in the mask.
    pub fn new_unix_diag_dump(nl: &Netlink, states: u32, show: u32) -> Result<Self> {
        let mut m = Self::new(nl, SOCK_DIAG_BY_FAMILY, NLM_F_REQUEST | NLM_F_DUMP)?;
        m.put(NLMSG_HDRLEN, [AF_UNIX]);
        m.put(NLMSG_HDRLEN + 4, states.to_ne_bytes());
        m.put(NLMSG_HDRLEN + 12, show.to_ne_bytes());
        Ok(m)
    }

    /// `sd_sock_diag_message_get_unix()`: the header of a reply, in front of the attributes.
    pub fn get_unix_diag(&self) -> Result<UnixDiagMsg> {
        if self.message_type() != SOCK_DIAG_BY_FAMILY {
            return Err(Errno::EINVAL);
        }
        if self.data().len() < NLMSG_HDRLEN + 16 {
            return Err(Errno::EBADMSG);
        }
        let [family, socket_type, state, _] = self.get(NLMSG_HDRLEN);
        let u32_at = |at| u32::from_ne_bytes(self.get(NLMSG_HDRLEN + at));
        Ok(UnixDiagMsg {
            family,
            socket_type,
            state,
            ino: u32_at(4),
            cookie: [u32_at(8), u32_at(12)],
        })
    }
}
