//! ARP for the detection of address conflicts.

use std::net::Ipv4Addr;
use std::os::fd::{BorrowedFd, OwnedFd};

use sd_basic::ether_addr_util::{ETH_ALEN, EtherAddr};
use sd_basic::socket_util::sendmsg_fds;
use sd_basic::{Errno, Result};

use crate::socket_util::{ETH_P_ARP, bpf_jump, bpf_stmt, sockaddr_ll, socket_attach_filter};

/// `sizeof(struct ether_arp)`
pub const ETHER_ARP_SIZE: usize = 28;

const ARPHRD_ETHER: u16 = libc::ARPHRD_ETHER;
const ETHERTYPE_IP: u16 = 0x0800;
const ARPOP_REQUEST: u16 = libc::ARPOP_REQUEST;
const ARPOP_REPLY: u16 = libc::ARPOP_REPLY;

const ETHER_ADDR_BROADCAST: EtherAddr = [0xff; ETH_ALEN];

/// Lets requests and replies through that somebody else sent and that are about the address.
fn arp_filter(a: Ipv4Addr, mac: &EtherAddr) -> [libc::sock_filter; 34] {
    use libc::{
        BPF_ABS, BPF_B, BPF_H, BPF_IMM, BPF_JEQ, BPF_JGE, BPF_JMP, BPF_K, BPF_LD, BPF_LDX, BPF_LEN,
        BPF_RET, BPF_W, BPF_X,
    };
    // Offsets in struct ether_arp.
    const AR_HRD: u32 = 0;
    const AR_PRO: u32 = 2;
    const AR_HLN: u32 = 4;
    const AR_PLN: u32 = 5;
    const AR_OP: u32 = 6;
    const ARP_SHA: u32 = 8;
    const ARP_SPA: u32 = 14;
    const ARP_TPA: u32 = 24;

    const IGNORE: libc::sock_filter = bpf_stmt(BPF_RET | BPF_K, 0);
    const ACCEPT: libc::sock_filter = bpf_stmt(BPF_RET | BPF_K, u32::MAX);
    let equals = |k, jt, jf| bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, k, jt, jf);
    let equals_x = |jt, jf| bpf_jump(BPF_JMP | BPF_JEQ | BPF_X, 0, jt, jf);
    let [a0, a1, a2, a3, a4, a5] = *mac;

    [
        bpf_stmt(BPF_LD | BPF_W | BPF_LEN, 0),
        bpf_jump(BPF_JMP | BPF_JGE | BPF_K, ETHER_ARP_SIZE as u32, 1, 0),
        IGNORE,
        bpf_stmt(BPF_LD | BPF_H | BPF_ABS, AR_HRD),
        equals(ARPHRD_ETHER.into(), 1, 0),
        IGNORE,
        bpf_stmt(BPF_LD | BPF_H | BPF_ABS, AR_PRO),
        equals(ETHERTYPE_IP.into(), 1, 0),
        IGNORE,
        bpf_stmt(BPF_LD | BPF_B | BPF_ABS, AR_HLN),
        equals(ETH_ALEN as u32, 1, 0),
        IGNORE,
        bpf_stmt(BPF_LD | BPF_B | BPF_ABS, AR_PLN),
        equals(4, 1, 0),
        IGNORE,
        bpf_stmt(BPF_LD | BPF_H | BPF_ABS, AR_OP),
        equals(ARPOP_REQUEST.into(), 2, 0),
        equals(ARPOP_REPLY.into(), 1, 0),
        IGNORE,
        // The sender must be somebody else.
        bpf_stmt(BPF_LDX | BPF_IMM, u32::from_be_bytes([a0, a1, a2, a3])),
        bpf_stmt(BPF_LD | BPF_W | BPF_ABS, ARP_SHA),
        equals_x(0, 4),
        bpf_stmt(BPF_LDX | BPF_IMM, u16::from_be_bytes([a4, a5]).into()),
        bpf_stmt(BPF_LD | BPF_H | BPF_ABS, ARP_SHA + 4),
        equals_x(0, 1),
        IGNORE,
        // The address of the sender or the target must be ours.
        bpf_stmt(BPF_LDX | BPF_IMM, u32::from(a)),
        bpf_stmt(BPF_LD | BPF_W | BPF_ABS, ARP_SPA),
        equals_x(0, 1),
        ACCEPT,
        bpf_stmt(BPF_LD | BPF_W | BPF_ABS, ARP_TPA),
        equals_x(0, 1),
        ACCEPT,
        IGNORE,
    ]
}

pub fn arp_update_filter(fd: BorrowedFd<'_>, a: Ipv4Addr, mac: &EtherAddr) -> Result {
    // Tests answer with packets of zeroes.
    if cfg!(test) {
        Ok(())
    } else {
        socket_attach_filter(fd, &arp_filter(a, mac))
    }
}

#[cfg(not(test))]
pub fn arp_network_bind_raw_socket(ifindex: i32, a: Ipv4Addr, mac: &EtherAddr) -> Result<OwnedFd> {
    use sd_basic::socket_util::{bind, socket};
    use std::os::fd::AsFd;

    let fd = socket(
        libc::AF_PACKET,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )?;
    arp_update_filter(fd.as_fd(), a, mac)?;
    bind(
        fd.as_fd(),
        &sockaddr_ll(ETH_P_ARP, ifindex, 0, &ETHER_ADDR_BROADCAST),
    )?;
    Ok(fd)
}

#[cfg(test)]
thread_local! {
    /// The other end of the socket that was opened last.
    pub static TEST_FD: std::cell::RefCell<Option<OwnedFd>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub fn arp_network_bind_raw_socket(
    _ifindex: i32,
    _a: Ipv4Addr,
    _mac: &EtherAddr,
) -> Result<OwnedFd> {
    let (ours, theirs) = sd_basic::socket_util::socketpair(
        libc::AF_UNIX,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )?;
    TEST_FD.set(Some(theirs));
    Ok(ours)
}

/// A request for the address `pa`, or if `announce` the claim that it is ours.
pub fn arp_send_packet(
    fd: BorrowedFd<'_>,
    ifindex: i32,
    pa: Ipv4Addr,
    ha: &EtherAddr,
    announce: bool,
) -> Result {
    let spa = if announce { pa } else { Ipv4Addr::UNSPECIFIED };
    let mut arp = Vec::with_capacity(ETHER_ARP_SIZE);
    arp.extend(ARPHRD_ETHER.to_be_bytes());
    arp.extend(ETHERTYPE_IP.to_be_bytes());
    arp.extend([ETH_ALEN as u8, 4]);
    arp.extend(ARPOP_REQUEST.to_be_bytes());
    arp.extend(ha);
    arp.extend(spa.octets());
    arp.extend([0; ETH_ALEN]);
    arp.extend(pa.octets());

    let link = sockaddr_ll(ETH_P_ARP, ifindex, 0, &ETHER_ADDR_BROADCAST);
    // The sockets of tests are connected.
    let link = if cfg!(test) { None } else { Some(&link) };
    let n = sendmsg_fds(fd, &[&arp], &[], link, 0)?;
    if n == arp.len() {
        Ok(())
    } else {
        Err(Errno::EIO)
    }
}

pub fn arp_send_probe(fd: BorrowedFd<'_>, ifindex: i32, pa: Ipv4Addr, ha: &EtherAddr) -> Result {
    arp_send_packet(fd, ifindex, pa, ha, false)
}

pub fn arp_send_announcement(
    fd: BorrowedFd<'_>,
    ifindex: i32,
    pa: Ipv4Addr,
    ha: &EtherAddr,
) -> Result {
    arp_send_packet(fd, ifindex, pa, ha, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;

    #[test]
    fn filter() {
        let (ours, theirs) = nix::sys::socket::socketpair(
            nix::sys::socket::AddressFamily::Unix,
            nix::sys::socket::SockType::Datagram,
            None,
            nix::sys::socket::SockFlag::SOCK_NONBLOCK,
        )
        .unwrap();
        let (mac, other) = ([1, 2, 3, 4, 5, 6], [1, 2, 3, 4, 5, 7]);
        let (a, b) = (Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 2));
        socket_attach_filter(ours.as_fd(), &arp_filter(a, &mac)).unwrap();

        let mut buf = [0; 64];
        let mut receive = || nix::unistd::read(&ours, &mut buf);
        for (address, ha, announce, accepted) in [
            (a, other, false, true),
            (a, other, true, true),
            (a, mac, true, false),
            (b, other, true, false),
        ] {
            arp_send_packet(theirs.as_fd(), 1, address, &ha, announce).unwrap();
            assert_eq!(
                receive(),
                if accepted {
                    Ok(ETHER_ARP_SIZE)
                } else {
                    Err(Errno::EAGAIN)
                }
            );
        }
        nix::unistd::write(&theirs, &[0; ETHER_ARP_SIZE]).unwrap();
        assert_eq!(receive(), Err(Errno::EAGAIN));
    }
}
