use crate::{Errno, Result};

/// By number; 0 is `AF_UNSPEC`, which has no name.
const AF_NAMES: [&str; 46] = [
    "",
    "AF_UNIX",
    "AF_INET",
    "AF_AX25",
    "AF_IPX",
    "AF_APPLETALK",
    "AF_NETROM",
    "AF_BRIDGE",
    "AF_ATMPVC",
    "AF_X25",
    "AF_INET6",
    "AF_ROSE",
    "AF_DECnet",
    "AF_NETBEUI",
    "AF_SECURITY",
    "AF_KEY",
    "AF_NETLINK",
    "AF_PACKET",
    "AF_ASH",
    "AF_ECONET",
    "AF_ATMSVC",
    "AF_RDS",
    "AF_SNA",
    "AF_IRDA",
    "AF_PPPOX",
    "AF_WANPIPE",
    "AF_LLC",
    "AF_IB",
    "AF_MPLS",
    "AF_CAN",
    "AF_TIPC",
    "AF_BLUETOOTH",
    "AF_IUCV",
    "AF_RXRPC",
    "AF_ISDN",
    "AF_PHONET",
    "AF_IEEE802154",
    "AF_CAIF",
    "AF_ALG",
    "AF_NFC",
    "AF_VSOCK",
    "AF_KCM",
    "AF_QIPCRTR",
    "AF_SMC",
    "AF_XDP",
    "AF_MCTP",
];

/// One more than the highest family we know.
pub fn af_max() -> i32 {
    AF_NAMES.len() as i32
}

pub fn af_to_name(id: i32) -> Option<&'static str> {
    if id <= 0 {
        None
    } else {
        AF_NAMES.get(id as usize).copied()
    }
}

/// Without the `AF_`; `*` for `AF_UNSPEC`.
pub fn af_to_name_short(id: i32) -> &'static str {
    if id == libc::AF_UNSPEC {
        "*"
    } else {
        af_to_name(id).map_or("unknown", |n| &n[3..])
    }
}

pub fn af_from_name(name: &str) -> Result<i32> {
    match name {
        "" => Err(Errno::EINVAL),
        "AF_LOCAL" | "AF_FILE" => Ok(libc::AF_UNIX),
        "AF_ROUTE" => Ok(libc::AF_NETLINK),
        _ => AF_NAMES
            .iter()
            .position(|n| *n == name)
            .map(|i| i as i32)
            .ok_or(Errno::EINVAL),
    }
}

pub fn af_to_ipv4_ipv6(id: i32) -> Option<&'static str> {
    match id {
        libc::AF_INET => Some("ipv4"),
        libc::AF_INET6 => Some("ipv6"),
        _ => None,
    }
}

/// `AF_UNSPEC` for anything else.
pub fn af_from_ipv4_ipv6(af: &str) -> i32 {
    match af {
        "ipv4" => libc::AF_INET,
        "ipv6" => libc::AF_INET6,
        _ => libc::AF_UNSPEC,
    }
}

#[cfg(test)]
#[path = "tests/af_list.rs"]
mod tests;
