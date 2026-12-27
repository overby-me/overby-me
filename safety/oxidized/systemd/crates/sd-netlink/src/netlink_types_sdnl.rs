//! `netlink-types-sdnl.c`: the attributes of `NETLINK_SOCK_DIAG`, of which we only know what is about `AF_UNIX`.

use crate::linux::NLM_F_REQUEST;
use crate::netlink_types::Policy::{self, *};
use crate::netlink_types::{EMPTY, PolicySet};

pub const SOCK_DIAG_BY_FAMILY: u16 = 20;

policies! {
    UNIX_DIAG_MSG = {
        // Not NUL-terminated, so it is read with Message::read_data().
        UNIX_DIAG_NAME = 0 => String(0),
        UNIX_DIAG_VFS = 1 => Binary,
        UNIX_DIAG_RQLEN = 4 => Binary,
    }
    SDNL_REQ = {
        // `struct unix_diag_req`
        SOCK_DIAG_BY_FAMILY => Nested(&EMPTY, 24),
    }
    SDNL_MSG = {
        // `struct unix_diag_msg`
        SOCK_DIAG_BY_FAMILY => Nested(&UNIX_DIAG_MSG, 16),
    }
}

/// Requests and replies have the same type, but not the same content.
pub(crate) fn sdnl_get_policy(nlmsg_type: u16, flags: u16) -> Option<Policy> {
    if flags & NLM_F_REQUEST != 0 {
        SDNL_REQ.get(nlmsg_type)
    } else {
        SDNL_MSG.get(nlmsg_type)
    }
}
