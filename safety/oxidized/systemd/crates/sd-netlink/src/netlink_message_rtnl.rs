//! `netlink-message-rtnl.c`: the headers of `NETLINK_ROUTE` messages.

use sd_basic::{Errno, Result};

use crate::Netlink;
use crate::linux::{
    NLM_F_ACK, NLM_F_APPEND, NLM_F_CREATE, NLM_F_EXCL, NLM_F_REPLACE, NLM_F_REQUEST,
};
use crate::netlink_message::{Message, NLMSG_HDRLEN};
use crate::netlink_types_rtnl::*;

fn is_neigh(t: u16) -> bool {
    matches!(t, RTM_NEWNEIGH | RTM_GETNEIGH | RTM_DELNEIGH)
}

fn is_route(t: u16) -> bool {
    matches!(t, RTM_NEWROUTE | RTM_GETROUTE | RTM_DELROUTE)
}

fn is_nexthop(t: u16) -> bool {
    matches!(t, RTM_NEWNEXTHOP | RTM_GETNEXTHOP | RTM_DELNEXTHOP)
}

fn is_link(t: u16) -> bool {
    matches!(
        t,
        RTM_NEWLINK
            | RTM_SETLINK
            | RTM_GETLINK
            | RTM_DELLINK
            | RTM_NEWLINKPROP
            | RTM_DELLINKPROP
            | RTM_GETLINKPROP
    )
}

fn is_addr(t: u16) -> bool {
    matches!(t, RTM_NEWADDR | RTM_GETADDR | RTM_DELADDR)
}

fn is_addrlabel(t: u16) -> bool {
    matches!(t, RTM_NEWADDRLABEL | RTM_DELADDRLABEL | RTM_GETADDRLABEL)
}

fn is_routing_policy_rule(t: u16) -> bool {
    matches!(t, RTM_NEWRULE | RTM_DELRULE | RTM_GETRULE)
}

fn is_traffic_control(t: u16) -> bool {
    matches!(
        t,
        RTM_NEWQDISC | RTM_DELQDISC | RTM_GETQDISC | RTM_NEWTCLASS | RTM_DELTCLASS | RTM_GETTCLASS
    )
}

fn is_mdb(t: u16) -> bool {
    matches!(t, RTM_NEWMDB | RTM_DELMDB | RTM_GETMDB)
}

fn is_nsid(t: u16) -> bool {
    matches!(t, RTM_NEWNSID | RTM_DELNSID | RTM_GETNSID)
}

fn check(valid: bool) -> Result {
    if valid { Ok(()) } else { Err(Errno::EINVAL) }
}

/// Functions for the fields of a header, by their type and offset in there. `EINVAL` for other types of messages.
macro_rules! header_fields {
    ($is:ident: $($get:ident $(, $set:ident)?: $type:ty = $raw:ty, $at:literal;)*) => {
        $(pub fn $get(&self) -> Result<$type> {
            check($is(self.message_type()))?;
            Ok(<$raw>::from_ne_bytes(self.get(NLMSG_HDRLEN + $at)) as $type)
        }

        $(pub fn $set(&mut self, value: $type) -> Result {
            check($is(self.message_type()))?;
            self.put(NLMSG_HDRLEN + $at, (value as $raw).to_ne_bytes());
            Ok(())
        })?)*
    };
}

/// Prefix lengths must not be larger than the address family permits, `ERANGE`.
macro_rules! prefixlen_fields {
    ($($is:ident, $set:ident: $at:literal;)*) => {
        $(pub fn $set(&mut self, prefixlen: u8) -> Result {
            check($is(self.message_type()))?;
            let max = match self.rtnl_get_family()? {
                libc::AF_INET => 32,
                libc::AF_INET6 => 128,
                _ => 0,
            };
            if prefixlen > max {
                return Err(Errno::ERANGE);
            }
            self.put(NLMSG_HDRLEN + $at, [prefixlen]);
            Ok(())
        })*
    };
}

impl Message {
    // struct ifaddrmsg
    header_fields! { is_addr:
        addr_get_family: i32 = u8, 0;
        addr_get_prefixlen: u8 = u8, 1;
        addr_get_scope, addr_set_scope: u8 = u8, 3;
        addr_get_ifindex: i32 = u32, 4;
    }

    // struct ifinfomsg
    header_fields! { is_link:
        link_get_family, link_set_family: i32 = u8, 0;
        link_get_type, link_set_type: u16 = u16, 2;
        link_get_ifindex: i32 = i32, 4;
        link_get_flags: u32 = u32, 8;
    }

    // struct rtmsg
    header_fields! { is_route:
        route_get_family: i32 = u8, 0;
        route_get_dst_prefixlen: u8 = u8, 1;
        route_get_src_prefixlen: u8 = u8, 2;
        route_get_tos, route_set_tos: u8 = u8, 3;
        route_get_table, route_set_table: u8 = u8, 4;
        route_get_protocol: u8 = u8, 5;
        route_get_scope, route_set_scope: u8 = u8, 6;
        route_get_type, route_set_type: u8 = u8, 7;
        route_get_flags, route_set_flags: u32 = u32, 8;
    }

    // struct nhmsg
    header_fields! { is_nexthop:
        nexthop_get_family: i32 = u8, 0;
        nexthop_get_protocol: u8 = u8, 2;
        nexthop_get_flags, nexthop_set_flags: u32 = u32, 4;
    }

    // struct ndmsg
    header_fields! { is_neigh:
        neigh_get_family: i32 = u8, 0;
        neigh_get_ifindex: i32 = i32, 4;
        neigh_get_state, neigh_set_state: u16 = u16, 8;
        neigh_get_flags, neigh_set_flags: u8 = u8, 10;
    }

    // struct ifaddrlblmsg
    header_fields! { is_addrlabel:
        addrlabel_get_prefixlen: u8 = u8, 2;
    }

    // struct fib_rule_hdr
    header_fields! { is_routing_policy_rule:
        routing_policy_rule_get_family: i32 = u8, 0;
        routing_policy_rule_get_dst_prefixlen: u8 = u8, 1;
        routing_policy_rule_get_src_prefixlen: u8 = u8, 2;
        routing_policy_rule_get_tos, routing_policy_rule_set_tos: u8 = u8, 3;
        routing_policy_rule_get_table, routing_policy_rule_set_table: u8 = u8, 4;
        routing_policy_rule_get_action, routing_policy_rule_set_action: u8 = u8, 7;
        routing_policy_rule_get_flags, routing_policy_rule_set_flags: u32 = u32, 8;
    }

    // struct tcmsg
    header_fields! { is_traffic_control:
        traffic_control_get_ifindex: i32 = i32, 4;
        traffic_control_get_handle: u32 = u32, 8;
        traffic_control_get_parent: u32 = u32, 12;
    }

    prefixlen_fields! {
        is_addr, addr_set_prefixlen: 1;
        is_route, route_set_dst_prefixlen: 1;
        is_route, route_set_src_prefixlen: 2;
        is_routing_policy_rule, routing_policy_rule_set_dst_prefixlen: 1;
        is_routing_policy_rule, routing_policy_rule_set_src_prefixlen: 2;
    }

    pub fn addrlabel_set_prefixlen(&mut self, prefixlen: u8) -> Result {
        check(is_addrlabel(self.message_type()))?;
        if prefixlen > 128 {
            return Err(Errno::ERANGE);
        }
        self.put(NLMSG_HDRLEN + 2, [prefixlen]);
        Ok(())
    }

    /// Only the flags in `change` are changed.
    pub fn link_set_flags(&mut self, flags: u32, change: u32) -> Result {
        check(is_link(self.message_type()) && change != 0)?;
        self.put(NLMSG_HDRLEN + 8, flags.to_ne_bytes());
        self.put(NLMSG_HDRLEN + 12, change.to_ne_bytes());
        Ok(())
    }

    /// The address family, whatever kind of message this is.
    pub fn rtnl_get_family(&self) -> Result<i32> {
        let t = self.message_type();
        if is_link(t)
            || is_route(t)
            || is_neigh(t)
            || is_addr(t)
            || is_routing_policy_rule(t)
            || is_nexthop(t)
        {
            // It is the first byte in all of them.
            Ok(self.get::<1>(NLMSG_HDRLEN)[0].into())
        } else {
            Err(Errno::EOPNOTSUPP)
        }
    }

    fn new_rtnl(nl: &Netlink, nlmsg_type: u16, extra_flags: u16, family: i32) -> Result<Self> {
        let mut m = Self::new(nl, nlmsg_type, NLM_F_REQUEST | NLM_F_ACK | extra_flags)?;
        m.put(NLMSG_HDRLEN, [family as u8]);
        Ok(m)
    }

    pub fn new_route(nl: &Netlink, nlmsg_type: u16, family: i32, protocol: u8) -> Result<Self> {
        check(is_route(nlmsg_type))?;
        check(
            (nlmsg_type == RTM_GETROUTE && family == libc::AF_UNSPEC)
                || matches!(family, libc::AF_INET | libc::AF_INET6),
        )?;
        let extra = if nlmsg_type == RTM_NEWROUTE {
            NLM_F_CREATE | NLM_F_APPEND
        } else {
            0
        };
        let mut m = Self::new_rtnl(nl, nlmsg_type, extra, family)?;
        m.put(NLMSG_HDRLEN + 5, [protocol]);
        Ok(m)
    }

    pub fn new_nexthop(nl: &Netlink, nlmsg_type: u16, family: i32, protocol: u8) -> Result<Self> {
        check(match nlmsg_type {
            RTM_DELNEXTHOP => family == libc::AF_UNSPEC && protocol == libc::RTPROT_UNSPEC,
            RTM_GETNEXTHOP => protocol == libc::RTPROT_UNSPEC,
            RTM_NEWNEXTHOP => matches!(family, libc::AF_UNSPEC | libc::AF_INET | libc::AF_INET6),
            _ => false,
        })?;
        let extra = if nlmsg_type == RTM_NEWNEXTHOP {
            NLM_F_CREATE | NLM_F_REPLACE
        } else {
            0
        };
        let mut m = Self::new_rtnl(nl, nlmsg_type, extra, family)?;
        m.put(NLMSG_HDRLEN + 1, [libc::RT_SCOPE_UNIVERSE, protocol]);
        Ok(m)
    }

    pub fn new_neigh(nl: &Netlink, nlmsg_type: u16, ifindex: i32, family: i32) -> Result<Self> {
        check(is_neigh(nlmsg_type))?;
        check(matches!(
            family,
            libc::AF_UNSPEC | libc::AF_INET | libc::AF_INET6 | libc::AF_BRIDGE
        ))?;
        let extra = match (nlmsg_type, family) {
            (RTM_NEWNEIGH, libc::AF_BRIDGE) => NLM_F_CREATE | NLM_F_APPEND,
            (RTM_NEWNEIGH, _) => NLM_F_CREATE | NLM_F_REPLACE,
            _ => 0,
        };
        let mut m = Self::new_rtnl(nl, nlmsg_type, extra, family)?;
        m.put(NLMSG_HDRLEN + 4, ifindex.to_ne_bytes());
        Ok(m)
    }

    /// With the index 0 the interface is new, or chosen by an attribute with the name.
    pub fn new_link(nl: &Netlink, nlmsg_type: u16, ifindex: i32) -> Result<Self> {
        check(is_link(nlmsg_type))?;
        let extra = match nlmsg_type {
            RTM_NEWLINK if ifindex == 0 => NLM_F_CREATE | NLM_F_EXCL,
            RTM_NEWLINKPROP => NLM_F_CREATE | NLM_F_EXCL | NLM_F_APPEND,
            _ => 0,
        };
        let mut m = Self::new_rtnl(nl, nlmsg_type, extra, libc::AF_UNSPEC)?;
        m.put(NLMSG_HDRLEN + 4, ifindex.to_ne_bytes());
        Ok(m)
    }

    pub fn new_addr(nl: &Netlink, nlmsg_type: u16, ifindex: i32, family: i32) -> Result<Self> {
        check(is_addr(nlmsg_type))?;
        let get = nlmsg_type == RTM_GETADDR;
        check(ifindex > 0 || (get && ifindex == 0))?;
        check(
            matches!(family, libc::AF_INET | libc::AF_INET6) || (get && family == libc::AF_UNSPEC),
        )?;
        let mut m = Self::new_rtnl(nl, nlmsg_type, 0, family)?;
        m.put(NLMSG_HDRLEN + 4, ifindex.to_ne_bytes());
        Ok(m)
    }

    pub fn new_addr_update(nl: &Netlink, ifindex: i32, family: i32) -> Result<Self> {
        let mut m = Self::new_addr(nl, RTM_NEWADDR, ifindex, family)?;
        m.set_flags(m.flags() | NLM_F_REPLACE)?;
        Ok(m)
    }

    pub fn new_addrlabel(nl: &Netlink, nlmsg_type: u16, ifindex: i32, family: i32) -> Result<Self> {
        check(is_addrlabel(nlmsg_type))?;
        let extra = if nlmsg_type == RTM_NEWADDRLABEL {
            NLM_F_CREATE | NLM_F_REPLACE
        } else {
            0
        };
        let mut m = Self::new_rtnl(nl, nlmsg_type, extra, family)?;
        m.put(NLMSG_HDRLEN + 4, ifindex.to_ne_bytes());
        Ok(m)
    }

    pub fn new_routing_policy_rule(nl: &Netlink, nlmsg_type: u16, family: i32) -> Result<Self> {
        check(is_routing_policy_rule(nlmsg_type))?;
        let extra = if nlmsg_type == RTM_NEWRULE {
            NLM_F_CREATE | NLM_F_EXCL
        } else {
            0
        };
        Self::new_rtnl(nl, nlmsg_type, extra, family)
    }

    pub fn new_traffic_control(
        nl: &Netlink,
        nlmsg_type: u16,
        ifindex: i32,
        handle: u32,
        parent: u32,
    ) -> Result<Self> {
        check(is_traffic_control(nlmsg_type))?;
        let new = matches!(nlmsg_type, RTM_NEWQDISC | RTM_NEWTCLASS);
        let extra = if new { NLM_F_CREATE | NLM_F_REPLACE } else { 0 };
        let mut m = Self::new_rtnl(nl, nlmsg_type, extra, libc::AF_UNSPEC)?;
        m.put(NLMSG_HDRLEN + 4, ifindex.to_ne_bytes());
        m.put(NLMSG_HDRLEN + 8, handle.to_ne_bytes());
        m.put(NLMSG_HDRLEN + 12, parent.to_ne_bytes());
        Ok(m)
    }

    pub fn new_mdb(nl: &Netlink, nlmsg_type: u16, ifindex: i32) -> Result<Self> {
        check(is_mdb(nlmsg_type))?;
        let extra = if nlmsg_type == RTM_NEWMDB {
            NLM_F_CREATE | NLM_F_REPLACE
        } else {
            0
        };
        let mut m = Self::new_rtnl(nl, nlmsg_type, extra, libc::AF_BRIDGE)?;
        m.put(NLMSG_HDRLEN + 4, ifindex.to_ne_bytes());
        Ok(m)
    }

    pub fn new_nsid(nl: &Netlink, nlmsg_type: u16) -> Result<Self> {
        check(is_nsid(nlmsg_type))?;
        Self::new_rtnl(nl, nlmsg_type, 0, libc::AF_UNSPEC)
    }
}
