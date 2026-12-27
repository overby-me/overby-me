/// `<linux/if_ether.h>`
pub const ETH_P_LLDP: u16 = 0x88cc;

#[cfg(test)]
pub use crate::tests::lldp_rx::lldp_network_bind_raw_socket;

/// Gets the frames to the three addresses that LLDP uses.
#[cfg(not(test))]
pub fn lldp_network_bind_raw_socket(ifindex: i32) -> sd_basic::Result<std::os::fd::OwnedFd> {
    use std::os::fd::AsFd;

    use libc::{BPF_ABS, BPF_H, BPF_JEQ, BPF_JMP, BPF_K, BPF_LD, BPF_RET, BPF_W};
    use sd_basic::ether_addr_util::ETH_ALEN;
    use sd_basic::socket_util::{bind, socket};

    use crate::socket_util::{bpf_jump, bpf_stmt, setsockopt, sockaddr_ll, socket_attach_filter};

    // Offsets in struct ethhdr.
    const H_DEST: u32 = 0;
    const H_PROTO: u32 = 12;
    let equals = |k, jt| bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, k, jt, 0);
    let drop_packet = bpf_stmt(BPF_RET | BPF_K, 0);
    let filter = [
        bpf_stmt(BPF_LD | BPF_W | BPF_ABS, H_DEST),
        equals(0x0180_c200, 1),
        drop_packet,
        bpf_stmt(BPF_LD | BPF_H | BPF_ABS, H_DEST + 4),
        equals(0x0000, 3),
        equals(0x0003, 2),
        equals(0x000e, 1),
        drop_packet,
        bpf_stmt(BPF_LD | BPF_H | BPF_ABS, H_PROTO),
        equals(ETH_P_LLDP.into(), 1),
        drop_packet,
        bpf_stmt(BPF_RET | BPF_K, u32::MAX),
    ];

    let s = socket(
        libc::AF_PACKET,
        libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        ETH_P_LLDP.to_be().into(),
    )?;
    let fd = s.as_fd();
    socket_attach_filter(fd, &filter)?;
    // Customer bridge, non-TPMR bridge, and nearest bridge.
    for last in [0x00, 0x03, 0x0e] {
        let mreq = libc::packet_mreq {
            mr_ifindex: ifindex,
            mr_type: libc::PACKET_MR_MULTICAST as u16,
            mr_alen: ETH_ALEN as u16,
            mr_address: [0x01, 0x80, 0xc2, 0x00, 0x00, last, 0, 0],
        };
        setsockopt(fd, libc::SOL_PACKET, libc::PACKET_ADD_MEMBERSHIP, &mreq)?;
    }
    bind(fd, &sockaddr_ll(0, ifindex, 0, &[]))?;
    Ok(s)
}
