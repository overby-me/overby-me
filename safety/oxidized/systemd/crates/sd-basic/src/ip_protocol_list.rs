use crate::parse_util::safe_atoi;
use crate::{Errno, Result};

const IP_PROTOCOL_NAMES: &[(i32, &str)] = &[
    (0, "ip"),
    (1, "icmp"),
    (2, "igmp"),
    (4, "ipip"),
    (6, "tcp"),
    (8, "egp"),
    (12, "pup"),
    (17, "udp"),
    (22, "idp"),
    (29, "tp"),
    (33, "dccp"),
    (41, "ipv6"),
    (43, "routing"),
    (44, "fragment"),
    (46, "rsvp"),
    (47, "gre"),
    (50, "esp"),
    (51, "ah"),
    (58, "icmpv6"),
    (59, "none"),
    (60, "dstopts"),
    (92, "mtp"),
    (94, "beetph"),
    (98, "encap"),
    (103, "pim"),
    (108, "comp"),
    (115, "l2tp"),
    (132, "sctp"),
    (135, "mh"),
    (136, "udplite"),
    (137, "mpls"),
    (143, "ethernet"),
    (144, "aggfrag"),
    (255, "raw"),
    (256, "smc"),
    (262, "mptcp"),
];

pub fn ip_protocol_to_name(id: i32) -> Option<&'static str> {
    IP_PROTOCOL_NAMES.iter().find(|p| p.0 == id).map(|p| p.1)
}

pub fn ip_protocol_from_name(name: &str) -> Result<i32> {
    match name {
        "hopopts" => Ok(libc::IPPROTO_HOPOPTS),
        _ => IP_PROTOCOL_NAMES
            .iter()
            .find(|p| p.1 == name)
            .map(|p| p.0)
            .ok_or(Errno::EINVAL),
    }
}

/// A name in any case, or a number, which must have a name unless `relaxed`. Empty is 0.
pub fn parse_ip_protocol_full(s: &str, relaxed: bool) -> Result<i32> {
    if s.is_empty() {
        return Ok(libc::IPPROTO_IP);
    }
    if let Ok(p) = ip_protocol_from_name(&s.to_ascii_lowercase()) {
        return Ok(p);
    }
    let p = safe_atoi(s)?;
    if p < 0 {
        return Err(Errno::ERANGE);
    }
    if !relaxed && ip_protocol_to_name(p).is_none() {
        return Err(Errno::EPROTONOSUPPORT);
    }
    Ok(p)
}

pub fn parse_ip_protocol(s: &str) -> Result<i32> {
    parse_ip_protocol_full(s, false)
}

pub fn ip_protocol_to_tcp_udp(id: i32) -> Option<&'static str> {
    if matches!(id, libc::IPPROTO_TCP | libc::IPPROTO_UDP) {
        ip_protocol_to_name(id)
    } else {
        None
    }
}

pub fn ip_protocol_from_tcp_udp(ip_protocol: &str) -> Result<i32> {
    ip_protocol_from_name(ip_protocol).and_then(|id| match id {
        libc::IPPROTO_TCP | libc::IPPROTO_UDP => Ok(id),
        _ => Err(Errno::EINVAL),
    })
}

#[cfg(test)]
#[path = "tests/ip_protocol_list.rs"]
mod tests;
