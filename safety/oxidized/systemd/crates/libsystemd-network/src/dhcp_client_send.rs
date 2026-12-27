//! The messages of the DHCPv4 client and the sockets for them.

use std::net::{IpAddr, Ipv4Addr};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use sd_basic::ether_addr_util::ETH_ALEN;
use sd_basic::socket_util::{
    Sockaddr, bind, getsockopt_int, setsockopt_int, socket, socket_bind_to_ifindex,
};
use sd_basic::time::{USEC_PER_SEC, usec_sub_unsigned};
use sd_basic::{Errno, Result};
use sd_event::{Handler, HasEventLoop};

use crate::dhcp_message::DhcpMessage;
use crate::dhcp_protocol::*;
use crate::event_util::{
    event_add_io, event_source_disable_unref, event_source_get_io_fd, weak_handler,
};
use crate::ip_util::IPV4_MIN_REASSEMBLY_SIZE;
use crate::network_common::usec_to_u16_sec;
use crate::sd_dhcp_client::{DhcpClient, log_dhcp_client};
use crate::sd_dhcp_lease::DhcpLease;
use crate::socket_util::{ETH_P_IP, bpf_jump, bpf_stmt, sockaddr_ll, socket_attach_filter};

/// What is requested in anonymous mode: the options that Windows 10 requests in its own, RFC 7844 section 3.6.
const DEFAULT_REQ_OPTS_ANONYMIZE: [u8; 13] = [
    SD_DHCP_OPTION_SUBNET_MASK,
    SD_DHCP_OPTION_ROUTER,
    SD_DHCP_OPTION_DOMAIN_NAME_SERVER,
    SD_DHCP_OPTION_DOMAIN_NAME,
    SD_DHCP_OPTION_ROUTER_DISCOVERY,
    SD_DHCP_OPTION_STATIC_ROUTE,
    SD_DHCP_OPTION_VENDOR_SPECIFIC_INFORMATION,
    SD_DHCP_OPTION_NETBIOS_NAME_SERVER,
    SD_DHCP_OPTION_NETBIOS_NODE_TYPE,
    SD_DHCP_OPTION_NETBIOS_SCOPE,
    SD_DHCP_OPTION_CLASSLESS_STATIC_ROUTE,
    SD_DHCP_OPTION_PRIVATE_CLASSLESS_STATIC_ROUTE,
    SD_DHCP_OPTION_PRIVATE_PROXY_AUTODISCOVERY,
];

/// Lets IPv4 packets through that can be replies for a client: UDP to its port, not fragmented, and with its number, type and
/// address in the header of the message. `hw_addr` is empty if the address is not part of the messages.
fn client_filter(port: u16, arp_type: u16, xid: u32, hw_addr: &[u8]) -> Vec<libc::sock_filter> {
    use libc::{
        BPF_ABS, BPF_ADD, BPF_ALU, BPF_AND, BPF_B, BPF_H, BPF_IND, BPF_JEQ, BPF_JGE, BPF_JMP,
        BPF_K, BPF_LD, BPF_LDX, BPF_LEN, BPF_MISC, BPF_MSH, BPF_RET, BPF_TAX, BPF_TXA, BPF_W,
        BPF_X,
    };
    const UDPHDR_SIZE: u32 = 8;
    // Offsets in the IP header.
    const FRAG_OFF: u32 = 6;
    const PROTOCOL: u32 = 9;
    // Behind the IP header, whose length is in X.
    const DEST: u32 = 2;
    const OP: u32 = UDPHDR_SIZE;
    const HTYPE: u32 = UDPHDR_SIZE + 1;
    const HLEN: u32 = UDPHDR_SIZE + 2;
    const XID: u32 = UDPHDR_SIZE + 4;
    const CHADDR: u32 = UDPHDR_SIZE + 28;
    const MAGIC: u32 = UDPHDR_SIZE + 236;

    const IGNORE: libc::sock_filter = bpf_stmt(BPF_RET | BPF_K, 0);
    let load = |size, offset| bpf_stmt(BPF_LD | size | BPF_ABS, offset);
    let load_udp = |size, offset| bpf_stmt(BPF_LD | size | BPF_IND, offset);
    let and = |mask| bpf_stmt(BPF_ALU | BPF_AND | BPF_K, mask);
    // Skips the IGNORE that follows it.
    let require = |value| bpf_jump(BPF_JMP | BPF_JEQ | BPF_K, value, 1, 0);

    let mut filter = vec![
        // The packet has at least the headers of IP, whose length varies, UDP and DHCP.
        bpf_stmt(BPF_LDX | BPF_B | BPF_MSH, 0),
        bpf_stmt(BPF_MISC | BPF_TXA, 0),
        bpf_stmt(
            BPF_ALU | BPF_ADD | BPF_K,
            UDPHDR_SIZE + DHCP_MESSAGE_HEADER_SIZE as u32,
        ),
        bpf_stmt(BPF_MISC | BPF_TAX, 0),
        bpf_stmt(BPF_LD | BPF_W | BPF_LEN, 0),
        bpf_jump(BPF_JMP | BPF_JGE | BPF_X, 0, 1, 0),
        IGNORE,
        load(BPF_B, PROTOCOL),
        require(libc::IPPROTO_UDP as u32),
        IGNORE,
        // There are neither more fragments nor is this a later one. The filter cannot put them together, and only the first has
        // the header of UDP.
        load(BPF_B, FRAG_OFF),
        and(0x20),
        require(0),
        IGNORE,
        load(BPF_H, FRAG_OFF),
        and(0x1fff),
        require(0),
        IGNORE,
        bpf_stmt(BPF_LDX | BPF_B | BPF_MSH, 0),
        load_udp(BPF_H, DEST),
        require(port.into()),
        IGNORE,
        load_udp(BPF_B, OP),
        require(BOOTREPLY.into()),
        IGNORE,
        load_udp(BPF_B, HTYPE),
        require(arp_type.into()),
        IGNORE,
        load_udp(BPF_W, XID),
        require(xid),
        IGNORE,
        load_udp(BPF_B, HLEN),
        require(hw_addr.len() as u32),
        IGNORE,
    ];
    if let Ok([a0, a1, a2, a3, a4, a5]) = <[u8; ETH_ALEN]>::try_from(hw_addr) {
        filter.extend([
            load_udp(BPF_W, CHADDR),
            require(u32::from_be_bytes([a0, a1, a2, a3])),
            IGNORE,
            load_udp(BPF_H, CHADDR + 4),
            require(u16::from_be_bytes([a4, a5]).into()),
            IGNORE,
        ]);
    }
    filter.extend([
        load_udp(BPF_W, MAGIC),
        require(DHCP_MAGIC_COOKIE),
        IGNORE,
        bpf_stmt(BPF_RET | BPF_K, u32::MAX),
    ]);
    filter
}

impl<M: HasEventLoop + 'static> DhcpClient<M> {
    fn client_set_bpf(&self, fd: BorrowedFd<'_>) -> Result {
        let hw_addr = self.hw_addr.borrow();
        let hw_addr = if self.arp_type.get() == libc::ARPHRD_INFINIBAND {
            &[]
        } else {
            hw_addr.bytes()
        };
        let filter = client_filter(
            self.port.get(),
            self.arp_type.get(),
            self.xid.get(),
            hw_addr,
        );
        socket_attach_filter(fd, &filter)
    }

    fn client_open_raw_socket(&self) -> Result<OwnedFd> {
        let socket_type = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        let socket = socket(libc::AF_PACKET, socket_type, 0)?;
        let fd = socket.as_fd();
        // The address of bind() would be enough, but BPF programs of control groups look at this.
        socket_bind_to_ifindex(fd, self.ifindex.get())?;
        self.client_set_bpf(fd)?;
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_TIMESTAMP, 1)?;
        setsockopt_int(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PRIORITY,
            self.socket_priority.get(),
        )?;
        setsockopt_int(fd, libc::SOL_PACKET, libc::PACKET_AUXDATA, 1)?;
        bind(fd, &sockaddr_ll(ETH_P_IP, self.ifindex.get(), 0, &[]))?;
        Ok(socket)
    }

    fn client_open_udp_socket(&self, address: Ipv4Addr) -> Result<OwnedFd> {
        let socket_type = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        let socket = socket(libc::AF_INET, socket_type, 0)?;
        let fd = socket.as_fd();
        socket_bind_to_ifindex(fd, self.ifindex.get())?;
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_TIMESTAMP, 1)?;
        setsockopt_int(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PRIORITY,
            self.socket_priority.get(),
        )?;
        setsockopt_int(
            fd,
            libc::IPPROTO_IP,
            libc::IP_TOS,
            self.ip_service_type.get().into(),
        )?;
        setsockopt_int(fd, libc::IPPROTO_IP, libc::IP_FREEBIND, 1)?;
        bind(
            fd,
            &Sockaddr::from_in_addr(IpAddr::V4(address), self.port.get()),
        )?;
        Ok(socket)
    }

    /// The socket that is open already, `EBADF` if there is none of that domain.
    fn client_get_socket<'a>(&self, m: &'a mut M, domain: i32) -> Result<BorrowedFd<'a>> {
        let fd = event_source_get_io_fd(m.event_loop(), &self.receive_message)?;
        if getsockopt_int(fd, libc::SOL_SOCKET, libc::SO_DOMAIN)? == domain {
            Ok(fd)
        } else {
            Err(Errno::EBADF)
        }
    }

    fn receive_handler(self: &Rc<Self>, domain: i32) -> (Handler<M>, &'static str) {
        if domain == libc::AF_PACKET {
            (
                weak_handler(self, |c, m| c.client_receive_message(m, true)),
                "dhcp4-receive-message-raw",
            )
        } else {
            (
                weak_handler(self, |c, m| c.client_receive_message(m, false)),
                "dhcp4-receive-message-udp",
            )
        }
    }

    /// Unit tests set one socket for everything, which stays open.
    #[cfg(test)]
    fn client_send_test(
        self: &Rc<Self>,
        m: &mut M,
        domain: i32,
        send: &dyn Fn(BorrowedFd<'_>) -> Result,
        expect_reply: bool,
    ) -> Option<Result> {
        let test_socket = self.test_socket.borrow();
        let fd = test_socket.as_ref()?;
        if let Err(e) = send(fd.as_fd()) {
            return Some(Err(e));
        }
        let e = m.event_loop();
        event_source_disable_unref(e, &self.receive_message);
        if expect_reply {
            let (handler, description) = self.receive_handler(domain);
            let id = e
                .add_io(
                    std::os::fd::AsRawFd::as_raw_fd(fd),
                    libc::EPOLLIN as u32,
                    handler,
                )
                .unwrap();
            e.set_description(id, description);
            self.receive_message.set(Some(id));
        }
        Some(Ok(()))
    }

    /// Sends with the socket that is open or a new one, on which the reply is expected then.
    fn client_send(
        self: &Rc<Self>,
        m: &mut M,
        domain: i32,
        open: impl FnOnce() -> Result<OwnedFd>,
        send: impl Fn(BorrowedFd<'_>) -> Result,
        expect_reply: bool,
    ) -> Result {
        #[cfg(test)]
        if let Some(r) = self.client_send_test(m, domain, &send, expect_reply) {
            return r;
        }

        let opened = match self.client_get_socket(m, domain) {
            Ok(fd) => {
                send(fd)?;
                None
            }
            Err(_) => {
                let fd = open()?;
                send(fd.as_fd())?;
                Some(fd)
            }
        };
        if !expect_reply {
            event_source_disable_unref(m.event_loop(), &self.receive_message);
            return Ok(());
        }
        let Some(fd) = opened else { return Ok(()) };
        let (handler, description) = self.receive_handler(domain);
        let priority = self.event_priority.get().unwrap_or_default();
        event_add_io(
            m.event_loop(),
            &self.receive_message,
            fd,
            handler,
            priority,
            description,
        )
    }

    fn client_send_raw(
        self: &Rc<Self>,
        m: &mut M,
        message: &DhcpMessage,
        expect_reply: bool,
    ) -> Result {
        let send = |fd: BorrowedFd<'_>| {
            message.send_raw(
                fd,
                self.ifindex.get(),
                Ipv4Addr::UNSPECIFIED,
                self.port.get(),
                &self.bcast_addr.borrow(),
                Ipv4Addr::BROADCAST,
                self.server_port.get(),
                self.ip_service_type.get().into(),
            )
        };
        self.client_send(
            m,
            libc::AF_PACKET,
            || self.client_open_raw_socket(),
            send,
            expect_reply,
        )
    }

    fn client_send_udp(
        self: &Rc<Self>,
        m: &mut M,
        message: &DhcpMessage,
        expect_reply: bool,
    ) -> Result {
        let lease = self.get_lease()?;
        let address = lease.get_address().ok().ok_or(Errno::EADDRNOTAVAIL)?;
        let send = |fd: BorrowedFd<'_>| {
            message.send_udp(
                fd,
                Ipv4Addr::UNSPECIFIED,
                lease.server_address,
                self.server_port.get(),
            )
        };
        self.client_send(
            m,
            libc::AF_INET,
            || self.client_open_udp_socket(address),
            send,
            expect_reply,
        )
    }

    /// The address for the header, and the one for the option REQUESTED_IP_ADDRESS, RFC 2131 section 4.3.2.
    fn client_addresses(
        &self,
        message_type: u8,
        lease: Option<&DhcpLease>,
    ) -> Result<(Ipv4Addr, Ipv4Addr)> {
        let none = Ipv4Addr::UNSPECIFIED;
        let leased = lease.map(|l| l.address).ok_or(Errno::EADDRNOTAVAIL);
        Ok(match (message_type, self.state.get()) {
            // RFC 7844, section 3: an anonymous client should not suggest one.
            (DHCP_DISCOVER, _) if self.anonymize.get() => (none, none),
            (DHCP_DISCOVER, _) | (DHCP_REQUEST, DhcpState::Rebooting) => {
                (none, self.last_addr.get())
            }
            (DHCP_REQUEST, DhcpState::Requesting) | (DHCP_DECLINE, _) => (none, leased?),
            (DHCP_REQUEST, DhcpState::Renewing | DhcpState::Rebinding) | (DHCP_RELEASE, _) => {
                (leased?, none)
            }
            _ => return Err(Errno::EINVAL),
        })
    }

    fn client_new_message(&self, m: &mut M, message_type: u8) -> Result<DhcpMessage> {
        let mut message = DhcpMessage::new();
        message.init_header(
            BOOTREQUEST,
            self.xid.get(),
            self.arp_type.get(),
            Some(&self.hw_addr.borrow()),
        )?;

        // Some servers ignore messages where this is 0.
        let elapsed = usec_sub_unsigned(
            m.event_loop().now(libc::CLOCK_BOOTTIME),
            self.start_time.get(),
        );
        message.header.secs = usec_to_u16_sec(if elapsed == 0 { USEC_PER_SEC } else { elapsed });

        // RFC 2131, section 4.1: this asks for replies by broadcast, which some interfaces need to receive them before they have an
        // address. But there are networks that drop broadcasts, so it cannot always be set.
        message.set_broadcast_flag(
            self.request_broadcast.get() || self.arp_type.get() != libc::ARPHRD_ETHER,
        );

        if self.bootp.get() {
            return Ok(message);
        }

        message.append_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE, message_type)?;

        let lease = self.lease.borrow().clone();
        let requesting = message_type == DHCP_REQUEST && self.state.get() == DhcpState::Requesting;
        if requesting || matches!(message_type, DHCP_RELEASE | DHCP_DECLINE) {
            let server_address = lease.as_ref().ok_or(Errno::EADDRNOTAVAIL)?.server_address;
            message.append_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER, server_address)?;
        }

        // Is optional, but some servers reject messages without it.
        message.append_option_client_id(&self.client_id.borrow())?;

        let (ciaddr, requested) = self.client_addresses(message_type, lease.as_deref())?;
        message.header.ciaddr = ciaddr;
        if !requested.is_unspecified() {
            message.append_option_address(SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, requested)?;
        }

        // These must not contain anything else.
        if matches!(message_type, DHCP_RELEASE | DHCP_DECLINE) {
            return Ok(message);
        }

        // RFC 7844, section 3: neither should those of anonymous clients, except for this list.
        if self.anonymize.get() {
            message.append_option(
                SD_DHCP_OPTION_PARAMETER_REQUEST_LIST,
                &DEFAULT_REQ_OPTS_ANONYMIZE,
            )?;
            return Ok(message);
        }
        message.append_option_parameter_request_list(&self.req_opts.borrow())?;

        // The size of packets, not of messages. Some servers send larger ones than the default if it is missing, and RFC 3442 wants
        // it to be at least the MTU, for long lists of routes.
        let mtu = u16::try_from(self.mtu.get())
            .unwrap_or(u16::MAX)
            .max(IPV4_MIN_REASSEMBLY_SIZE as u16);
        message.append_option_u16(SD_DHCP_OPTION_MAXIMUM_MESSAGE_SIZE, mtu)?;

        // The flag asks the server to update the DNS records of type A.
        let hostname = self.hostname.borrow();
        message.append_option_hostname(
            DHCP_FQDN_FLAG_S,
            true,
            hostname.as_deref().unwrap_or_default(),
        )?;
        if let Some(options) = &*self.vendor_options.borrow() {
            message.append_option_sub_tlv(SD_DHCP_OPTION_VENDOR_SPECIFIC_INFORMATION, options)?;
        }
        let vendor_class = self.vendor_class_identifier.borrow();
        message.append_option_string(
            SD_DHCP_OPTION_VENDOR_CLASS_IDENTIFIER,
            vendor_class.as_deref().unwrap_or_default(),
        )?;
        message.append_option_length_prefixed_data(
            SD_DHCP_OPTION_USER_CLASS,
            1,
            &self.user_class.borrow(),
        )?;
        if self.rapid_commit.get() && message_type == DHCP_DISCOVER {
            message.append_option_flag(SD_DHCP_OPTION_RAPID_COMMIT)?;
        }
        message.append_option_string(
            SD_DHCP_OPTION_MUD_URL,
            self.mudurl.borrow().as_deref().unwrap_or_default(),
        )?;
        if let Some(options) = &*self.extra_options.borrow() {
            message.append_option_tlv(options)?;
        }
        Ok(message)
    }

    pub(crate) fn dhcp_client_send_message(self: &Rc<Self>, m: &mut M, message_type: u8) -> Result {
        let message = self.client_new_message(m, message_type)?;
        let state = self.state.get();
        match message_type {
            DHCP_DISCOVER => self.client_send_raw(m, &message, true)?,
            DHCP_REQUEST if state == DhcpState::Renewing => {
                self.client_send_udp(m, &message, true)?
            }
            DHCP_REQUEST => self.client_send_raw(m, &message, true)?,
            DHCP_RELEASE => self.client_send_udp(m, &message, false)?,
            DHCP_DECLINE => self.client_send_raw(m, &message, false)?,
            _ => return Err(Errno::EINVAL),
        }
        let name = dhcp_message_type_to_string(message_type).unwrap_or("n/a");
        if self.bootp.get() {
            log_dhcp_client!(self, "BOOTREQUEST");
        } else if message_type == DHCP_REQUEST {
            log_dhcp_client!(self, "{} ({})", name, state);
        } else {
            log_dhcp_client!(self, "{}", name);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ip_util::udp_packet_build;
    use sd_basic::ether_addr_util::HwAddrData;

    #[test]
    fn filter() {
        const XID: u32 = 0x12345678;
        let flags = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        let (ours, theirs) = sd_basic::socket_util::socketpair(libc::AF_UNIX, flags, 0).unwrap();
        let hw_addr = HwAddrData::new(b"ABC123").unwrap();
        socket_attach_filter(
            ours.as_fd(),
            &client_filter(68, libc::ARPHRD_ETHER, XID, hw_addr.bytes()),
        )
        .unwrap();

        let mut message = DhcpMessage::new();
        message
            .init_header(BOOTREPLY, XID, libc::ARPHRD_ETHER, Some(&hw_addr))
            .unwrap();
        let message = message.build().unwrap();
        let none = Ipv4Addr::UNSPECIFIED;
        let headers = udp_packet_build(none, 67, none, 68, -1, &[&message]).unwrap();
        let packet = [&headers[..], &message].concat();

        let accepts = |packet: &[u8]| {
            nix::unistd::write(&theirs, packet).unwrap();
            let r = nix::unistd::read(&ours, &mut [0; 1024]);
            assert!(matches!(r, Ok(_) | Err(Errno::EAGAIN)));
            r.is_ok()
        };
        let with = |offset: usize, value: u8| {
            let mut packet = packet.clone();
            packet[offset] = value;
            packet
        };
        assert!(accepts(&packet));
        // Without the padding, and with one byte less than all headers.
        assert!(accepts(&packet[..20 + 8 + 240]));
        assert!(!accepts(&packet[..20 + 8 + 239]));
        // The Don't Fragment bit does not matter.
        assert!(accepts(&with(6, 0x40)));
        for (offset, value, what) in [
            (6, 0x20, "more fragments"),
            (7, 1, "a later fragment"),
            (9, 6, "TCP"),
            (20 + 3, 67, "the port"),
            (28, BOOTREQUEST, "the operation"),
            (28 + 1, 6, "the hardware type"),
            (28 + 2, 5, "the length of the address"),
            (28 + 7, 0, "the transaction ID"),
            (28 + 28, 0, "the start of the address"),
            (28 + 28 + 5, 0, "the end of the address"),
            (28 + 239, 0, "the magic number"),
        ] {
            assert!(!accepts(&with(offset, value)), "{what}");
        }

        // With 4 bytes of IP options.
        let mut with_options = with(0, 0x46);
        with_options.splice(20..20, [1; 4]);
        assert!(accepts(&with_options));
        with_options[24 + 8 + 28] = 0;
        assert!(!accepts(&with_options));
    }

    #[test]
    fn filter_without_address() {
        let flags = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        let (ours, theirs) = sd_basic::socket_util::socketpair(libc::AF_UNIX, flags, 0).unwrap();
        socket_attach_filter(
            ours.as_fd(),
            &client_filter(68, libc::ARPHRD_INFINIBAND, 1, &[]),
        )
        .unwrap();
        let mut message = DhcpMessage::new();
        message
            .init_header(BOOTREPLY, 1, libc::ARPHRD_INFINIBAND, None)
            .unwrap();
        let none = Ipv4Addr::UNSPECIFIED;
        let message = message.build().unwrap();
        let headers = udp_packet_build(none, 67, none, 68, -1, &[&message]).unwrap();
        nix::unistd::write(&theirs, &[&headers[..], &message].concat()).unwrap();
        assert_eq!(
            nix::unistd::read(&ours, &mut [0; 1024]),
            Ok(28 + message.len())
        );
    }
}
