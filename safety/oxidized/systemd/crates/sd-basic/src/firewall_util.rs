//! `src/shared/firewall-util.c`, the part about sets of nftables: NFTSet= adds addresses, cgroups and
//! the like to sets that somebody else has made.

use std::net::IpAddr;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use nix::sys::socket::{NetlinkAddr, bind};

use crate::in_addr_util::in_addr_prefix_range;
use crate::socket_util::socket;
use crate::time::{USEC_PER_SEC, Usec, now, usec_sub_unsigned};
use crate::{Errno, Result};

const NFNL_DEFAULT_TIMEOUT_USECS: Usec = USEC_PER_SEC;

// linux/netfilter/nfnetlink.h and nf_tables.h
const NFNL_SUBSYS_NFTABLES: u16 = 10;
const NFNL_MSG_BATCH_BEGIN: u16 = 16;
const NFNL_MSG_BATCH_END: u16 = 17;
const NFT_MSG_NEWSETELEM: u16 = 12;
const NFT_MSG_DELSETELEM: u16 = 14;
const NFTA_SET_ELEM_LIST_TABLE: u16 = 1;
const NFTA_SET_ELEM_LIST_SET: u16 = 2;
const NFTA_SET_ELEM_LIST_ELEMENTS: u16 = 3;
const NFTA_SET_ELEM_KEY: u16 = 1;
const NFTA_SET_ELEM_FLAGS: u16 = 3;
const NFTA_DATA_VALUE: u16 = 1;
const NFT_SET_ELEM_INTERVAL_END: u32 = 1;

const NFPROTO_UNSPEC: i32 = 0;
const NFPROTO_TABLE: [(i32, &str); 6] = [
    (3, "arp"),
    (7, "bridge"),
    (1, "inet"),
    (2, "ip"),
    (10, "ip6"),
    (5, "netdev"),
];

pub fn nfproto_is_valid(nfproto: i32) -> bool {
    nfproto == NFPROTO_UNSPEC || nfproto_to_string(nfproto).is_some()
}

/// The family of a table, as `nft` calls it.
pub fn nfproto_to_string(nfproto: i32) -> Option<&'static str> {
    NFPROTO_TABLE
        .iter()
        .find(|(p, _)| *p == nfproto)
        .map(|(_, s)| *s)
}

pub fn nfproto_from_string(s: &str) -> Option<i32> {
    NFPROTO_TABLE.iter().find(|(_, n)| *n == s).map(|(p, _)| *p)
}

/// A netlink message being put together, starting with `struct nlmsghdr` and `struct nfgenmsg`.
struct NfnlMessage(Vec<u8>);

impl NfnlMessage {
    fn new(message_type: u16, flags: i32, serial: u32, nfproto: i32, res_id: u16) -> Self {
        let mut m = Vec::new();
        m.extend(0u32.to_ne_bytes()); // the length, see finish()
        m.extend(message_type.to_ne_bytes());
        m.extend(((libc::NLM_F_REQUEST | libc::NLM_F_ACK | flags) as u16).to_ne_bytes());
        m.extend(serial.to_ne_bytes());
        m.extend(0u32.to_ne_bytes());
        m.extend([nfproto as u8, 0]);
        m.extend(res_id.to_be_bytes());
        Self(m)
    }

    fn append(&mut self, attribute: u16, data: &[u8]) {
        self.0.extend(((4 + data.len()) as u16).to_ne_bytes());
        self.0.extend(attribute.to_ne_bytes());
        self.0.extend(data);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
    }

    fn append_string(&mut self, attribute: u16, s: &str) {
        self.append(attribute, &[s.as_bytes(), b"\0"].concat());
    }

    fn container(&mut self, attribute: u16, f: impl FnOnce(&mut Self)) {
        let start = self.0.len();
        self.append(attribute | libc::NLA_F_NESTED as u16, &[]);
        f(self);
        let len = (self.0.len() - start) as u16;
        self.0[start..start + 2].copy_from_slice(&len.to_ne_bytes());
    }

    fn append_setelem(&mut self, index: u16, key: &[u8], flags: u32) {
        self.container(index, |m| {
            m.container(NFTA_SET_ELEM_KEY, |m| m.append(NFTA_DATA_VALUE, key));
            if flags != 0 {
                m.append(NFTA_SET_ELEM_FLAGS, &flags.to_be_bytes());
            }
        });
    }

    fn finish(mut self) -> Vec<u8> {
        let len = self.0.len() as u32;
        self.0[..4].copy_from_slice(&len.to_ne_bytes());
        self.0
    }
}

/// The elements to add or remove with one message: the keys, and whether each is the end of a range.
type Elements<'a> = &'a [(&'a [u8], bool)];

/// What `nft` sends for `add element` and `delete element`: a batch with a single message in it.
fn setelem_batch(
    serial: u32,
    add: bool,
    nfproto: i32,
    table: &str,
    set: &str,
    elements: Elements,
) -> Vec<u8> {
    let nft_type = NFNL_SUBSYS_NFTABLES << 8
        | if add {
            NFT_MSG_NEWSETELEM
        } else {
            NFT_MSG_DELSETELEM
        };
    let flags = if add { libc::NLM_F_CREATE } else { 0 };
    let mut m = NfnlMessage::new(nft_type, flags, serial + 1, nfproto, serial as u16);
    m.append_string(NFTA_SET_ELEM_LIST_TABLE, table);
    m.append_string(NFTA_SET_ELEM_LIST_SET, set);
    m.container(NFTA_SET_ELEM_LIST_ELEMENTS, |m| {
        for (i, (key, is_end)) in elements.iter().enumerate() {
            m.append_setelem(
                i as u16,
                key,
                if *is_end {
                    NFT_SET_ELEM_INTERVAL_END
                } else {
                    0
                },
            );
        }
    });
    let limit = |message_type, serial| {
        NfnlMessage::new(
            message_type,
            0,
            serial,
            NFPROTO_UNSPEC,
            NFNL_SUBSYS_NFTABLES,
        )
        .finish()
    };
    [
        limit(NFNL_MSG_BATCH_BEGIN, serial),
        m.finish(),
        limit(NFNL_MSG_BATCH_END, serial + 2),
    ]
    .concat()
}

/// The serials that are acknowledged in what was received, with the results.
fn acknowledgements(mut buffer: &[u8]) -> Vec<(u32, Result)> {
    let u32_at = |b: &[u8], i: usize| u32::from_ne_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let mut acks = Vec::new();
    while buffer.len() >= 16 {
        let len = u32_at(buffer, 0) as usize;
        if len < 16 || len > buffer.len() {
            break;
        }
        let message_type = u16::from_ne_bytes([buffer[4], buffer[5]]);
        if i32::from(message_type) == libc::NLMSG_ERROR && len >= 20 {
            let error = -(u32_at(buffer, 16) as i32);
            acks.push((
                u32_at(buffer, 8),
                if error == 0 {
                    Ok(())
                } else {
                    Err(Errno::from_raw(error))
                },
            ));
        }
        buffer = &buffer[len.next_multiple_of(4).min(buffer.len())..];
    }
    acks
}

/// A connection to the kernel, `sd_nfnl_socket_open()`.
pub struct Nfnl {
    fd: OwnedFd,
    serial: u32,
}

impl Nfnl {
    pub fn open() -> Result<Self> {
        let fd = socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            libc::NETLINK_NETFILTER,
        )?;
        bind(fd.as_raw_fd(), &NetlinkAddr::new(0, 0))?;
        Ok(Self { fd, serial: 0 })
    }

    /// Waits for the kernel to say what it did about the message after the one that begins the batch.
    fn call_batch(&mut self, serial: u32, batch: &[u8]) -> Result {
        nix::unistd::write(self.fd.as_fd(), batch)?;

        let deadline = now(libc::CLOCK_MONOTONIC) + NFNL_DEFAULT_TIMEOUT_USECS;
        loop {
            let left = usec_sub_unsigned(deadline, now(libc::CLOCK_MONOTONIC));
            let mut pfd = [nix::poll::PollFd::new(
                self.fd.as_fd(),
                nix::poll::PollFlags::POLLIN,
            )];
            let timeout = nix::poll::PollTimeout::try_from(left.div_ceil(1000) as i32)
                .map_err(|_e| Errno::EINVAL)?;
            match nix::poll::poll(&mut pfd, timeout) {
                Ok(0) => return Err(Errno::ETIMEDOUT),
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(e) => return Err(e),
            }
            let mut buffer = [0; 8192];
            let n = match nix::unistd::read(self.fd.as_fd(), &mut buffer) {
                Ok(n) => n,
                Err(Errno::EAGAIN | Errno::EINTR) => continue,
                Err(e) => return Err(e),
            };
            for (s, r) in acknowledgements(&buffer[..n]) {
                // Some errors, e.g. missing privileges, are about the batch as a whole. Replies to
                // earlier batches that came too late are skipped.
                if s == serial + 1 || (s == serial && r.is_err()) {
                    return r;
                }
            }
        }
    }

    fn modify(
        &mut self,
        add: bool,
        nfproto: i32,
        table: &str,
        set: &str,
        elements: Elements,
    ) -> Result {
        if !nfproto_is_valid(nfproto) {
            return Err(Errno::EINVAL);
        }
        // One for each message of the batch.
        let serial = if self.serial > u32::MAX - 3 {
            1
        } else {
            self.serial + 1
        };
        self.serial = serial + 2;
        self.call_batch(
            serial,
            &setelem_batch(serial, add, nfproto, table, set, elements),
        )
    }
}

/// The first address, and the first one after the prefix.
fn ip_range(address: IpAddr, prefixlen: u8) -> Result<(Vec<u8>, Vec<u8>)> {
    match address {
        IpAddr::V4(a) => {
            let size = 1u64 << (32 - u32::from(prefixlen.min(32)));
            let start = u64::from(a.to_bits()) & !(size - 1);
            // 0 if there is nothing after it.
            let end = (start + size) as u32;
            Ok((
                (start as u32).to_be_bytes().to_vec(),
                end.to_be_bytes().to_vec(),
            ))
        }
        IpAddr::V6(_) => {
            let octets = |a| match a {
                IpAddr::V6(a) => a.octets().to_vec(),
                IpAddr::V4(a) => a.octets().to_vec(),
            };
            let (start, end) = in_addr_prefix_range(address, u32::from(prefixlen))?;
            Ok((octets(start), octets(end)))
        }
    }
}

/// For sets with `flags interval`.
pub fn nft_set_element_modify_iprange(
    nfnl: &mut Nfnl,
    add: bool,
    nfproto: i32,
    table: &str,
    set: &str,
    source: IpAddr,
    source_prefixlen: u8,
) -> Result {
    if source_prefixlen == 0 || (source.is_ipv6() && source_prefixlen < 8) {
        return Err(Errno::EINVAL);
    }
    let (start, end) = ip_range(source, source_prefixlen)?;
    nfnl.modify(add, nfproto, table, set, &[(&start, false), (&end, true)])
}

pub fn nft_set_element_modify_ip(
    nfnl: &mut Nfnl,
    add: bool,
    nfproto: i32,
    table: &str,
    set: &str,
    source: IpAddr,
) -> Result {
    let key = match source {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    };
    nfnl.modify(add, nfproto, table, set, &[(&key, false)])
}

/// Adds or removes an element whose key is `element`, in the byte order that the type of the set
/// wants, which is the one of the machine for cgroups, users, groups and interfaces.
pub fn nft_set_element_modify_any(
    nfnl: &mut Nfnl,
    add: bool,
    nfproto: i32,
    table: &str,
    set: &str,
    element: &[u8],
) -> Result {
    nfnl.modify(add, nfproto, table, set, &[(element, false)])
}

#[cfg(test)]
#[path = "tests/firewall_util.rs"]
mod tests;
