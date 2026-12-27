//! What the packet sockets need that `sd_basic::socket_util` does not have.

use std::os::fd::BorrowedFd;

use nix::sys::socket::{ControlMessage, MsgFlags, SockaddrIn, sendmsg};
use sd_basic::socket_util::Sockaddr;
use sd_basic::{Errno, Result};
use std::io::IoSlice;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::AsRawFd;

pub const ETH_P_IP: u16 = libc::ETH_P_IP as u16;
pub const ETH_P_ARP: u16 = libc::ETH_P_ARP as u16;

/// `BPF_STMT()`
pub const fn bpf_stmt(code: u32, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

/// `BPF_JUMP()`
pub const fn bpf_jump(code: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

/// `setsockopt()` with an integer, a struct or an array that has the layout the kernel expects.
pub fn setsockopt<T: Copy>(fd: BorrowedFd<'_>, level: i32, optname: i32, value: &T) -> Result {
    // SAFETY: the pointer goes with its size.
    Errno::result(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            level,
            optname,
            std::ptr::from_ref(value).cast(),
            size_of::<T>() as libc::socklen_t,
        )
    })
    .map(drop)
}

/// `SO_ATTACH_FILTER`
pub fn socket_attach_filter(fd: BorrowedFd<'_>, filter: &[libc::sock_filter]) -> Result {
    let program = libc::sock_fprog {
        len: filter.len().try_into().ok().ok_or(Errno::E2BIG)?,
        filter: filter.as_ptr().cast_mut(),
    };
    // SAFETY: the program refers to the slice with its length, and the kernel only reads it.
    Errno::result(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_FILTER,
            (&raw const program).cast(),
            size_of::<libc::sock_fprog>() as libc::socklen_t,
        )
    })
    .map(drop)
}

/// `struct sockaddr_ll`, long enough for addresses that are larger than its member for them.
pub fn sockaddr_ll(protocol: u16, ifindex: i32, hatype: u16, addr: &[u8]) -> Sockaddr {
    let mut data = Vec::with_capacity(18);
    data.extend(protocol.to_be_bytes());
    data.extend(ifindex.to_ne_bytes());
    data.extend(hatype.to_ne_bytes());
    data.extend([0, addr.len() as u8]);
    data.extend(addr);
    data.resize(data.len().max(18), 0);
    Sockaddr::Other {
        family: libc::AF_PACKET,
        data,
    }
}

/// Sends a datagram, from the address `source` unless that is 0.0.0.0.
pub fn send_from(
    fd: BorrowedFd<'_>,
    payload: &[u8],
    source: Ipv4Addr,
    destination: SocketAddrV4,
) -> Result {
    let pktinfo = libc::in_pktinfo {
        ipi_ifindex: 0,
        ipi_spec_dst: libc::in_addr {
            s_addr: u32::from(source).to_be(),
        },
        ipi_addr: libc::in_addr { s_addr: 0 },
    };
    let control = [ControlMessage::Ipv4PacketInfo(&pktinfo)];
    let control: &[ControlMessage] = if source.is_unspecified() {
        &[]
    } else {
        &control
    };
    let iov = [IoSlice::new(payload)];
    sendmsg(
        fd.as_raw_fd(),
        &iov,
        control,
        MsgFlags::MSG_NOSIGNAL,
        Some(&SockaddrIn::from(destination)),
    )
    .map(drop)
}
