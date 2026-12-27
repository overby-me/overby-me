//! `netlink-types.c`: which attributes there are, and what type they have.

use sd_basic::{Errno, Result};

use crate::Netlink;
use crate::netlink_types_nfnl::nfnl_get_policy;
use crate::netlink_types_rtnl::RTNL;
use crate::netlink_types_sdnl::sdnl_get_policy;

/// The type of an attribute, c.f. `struct nla_policy` of the kernel.
#[derive(Clone, Copy)]
pub enum Policy {
    Binary,
    Flag,
    U8,
    U16,
    U32,
    U64,
    S8,
    S16,
    S32,
    S64,
    /// With the maximum length, not counting the NUL, or 0 if there is none.
    String(usize),
    InAddr,
    EtherAddr,
    CacheInfo,
    Sockaddr,
    /// With the size of the header in front of the attributes.
    Nested(&'static PolicySet, usize),
    NestedUnionByString(&'static PolicySetUnionByString),
    NestedUnionByFamily(&'static PolicySetUnionByFamily),
}

/// The attributes of a message or container by number.
pub struct PolicySet(pub(crate) &'static [(u16, Policy)]);

impl PolicySet {
    pub fn get(&self, attr_type: u16) -> Option<Policy> {
        self.0.iter().find(|p| p.0 == attr_type).map(|p| p.1)
    }
}

/// Another attribute beside the container says what is in it.
pub struct PolicySetUnionByString {
    pub match_attribute: u16,
    pub elements: &'static [(&'static str, &'static PolicySet)],
}

impl PolicySetUnionByString {
    pub fn get(&self, string: &str) -> Option<&'static PolicySet> {
        self.elements.iter().find(|e| e.0 == string).map(|e| e.1)
    }
}

/// The address family in the header of the message says what is in the container.
pub struct PolicySetUnionByFamily(pub(crate) &'static [(i32, &'static PolicySet)]);

impl PolicySetUnionByFamily {
    pub fn get(&self, family: i32) -> Option<&'static PolicySet> {
        self.0.iter().find(|e| e.0 == family).map(|e| e.1)
    }
}

/// Defines sets of attributes, together with a constant for every number unless there is one already.
macro_rules! policies {
    ($($set:ident = { $($attr:ident $(= $value:literal)? => $policy:expr,)* })*) => {
        $(pub(crate) static $set: PolicySet = PolicySet(&[$(($attr, $policy)),*]);)*
        $($($(pub const $attr: u16 = $value;)?)*)*
    };
}

pub(crate) static EMPTY: PolicySet = PolicySet(&[]);

mod basic {
    use super::Policy::{String, U32};
    use super::PolicySet;

    policies! {
        ERROR = {
            NLMSGERR_ATTR_MSG = 1 => String(0),
            NLMSGERR_ATTR_OFFS = 2 => U32,
        }
    }
}

pub(crate) use basic::ERROR;
pub use basic::NLMSGERR_ATTR_MSG;

pub(crate) const NLMSG_NOOP: u16 = libc::NLMSG_NOOP as u16;
pub(crate) const NLMSG_ERROR: u16 = libc::NLMSG_ERROR as u16;
pub(crate) const NLMSG_DONE: u16 = libc::NLMSG_DONE as u16;

/// `struct nlmsgerr`
pub(crate) const NLMSGERR_SIZE: usize = 20;

/// `EOPNOTSUPP` for types of messages that we know nothing about.
pub(crate) fn netlink_get_policy_set_and_header_size(
    nl: &Netlink,
    nlmsg_type: u16,
    nlmsg_flags: u16,
) -> Result<(&'static PolicySet, usize)> {
    let policy = match (nlmsg_type, nl.protocol()) {
        (NLMSG_DONE, _) => return Ok((&EMPTY, 0)),
        (NLMSG_ERROR, _) => return Ok((&ERROR, NLMSGERR_SIZE)),
        (_, libc::NETLINK_GENERIC) => return nl.genl_get_policy_set_and_header_size(nlmsg_type),
        (_, libc::NETLINK_ROUTE) => RTNL.get(nlmsg_type),
        (_, libc::NETLINK_NETFILTER) => nfnl_get_policy(nlmsg_type),
        (_, libc::NETLINK_SOCK_DIAG) => sdnl_get_policy(nlmsg_type, nlmsg_flags),
        _ => None,
    };
    match policy {
        Some(Policy::Nested(set, size)) => Ok((set, size)),
        _ => Err(Errno::EOPNOTSUPP),
    }
}
