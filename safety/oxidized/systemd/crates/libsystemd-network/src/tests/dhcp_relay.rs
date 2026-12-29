use fuzz_harness::Target;
use std::net::Ipv4Addr;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::rc::Rc;

use sd_basic::Errno;
use sd_basic::ether_addr_util::HwAddrData;
use sd_basic::socket_util::{next_datagram_size_fd, recvmsg_safe, socketpair};
use sd_basic::time::USEC_INFINITY;
use sd_event::{EventLoop, Fired, HasEventLoop, PRIORITY_IMPORTANT};

use crate::dhcp_message::DhcpMessage;
use crate::dhcp_protocol::*;
use crate::ip_util::udp_packet_verify;
use crate::sd_dhcp_relay::{DHCP_RELAY_IFINDEX_UNBOUND, DhcpRelay, DhcpRelayInterface};
use crate::tlv_util::TlvFlags;

const XID: u32 = 12345;

struct Test {
    event: EventLoop<Test>,
    server_messages: Vec<u8>,
    client_messages: Vec<u8>,
}

impl HasEventLoop for Test {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

type Relay = Rc<DhcpRelay<Test>>;
type Interface = Rc<DhcpRelayInterface<Test>>;

fn hw_addr() -> HwAddrData {
    HwAddrData::new(b"ABC123").unwrap()
}

fn addr(s: &str) -> Ipv4Addr {
    s.parse().unwrap()
}

#[test]
fn ref_unref() {
    let relay = DhcpRelay::<Test>::new();
    let upstream = relay.add_interface(4242, true).unwrap();
    let downstream = relay.add_interface(4343, false).unwrap();
    let indexes = |relay: &Relay| {
        relay
            .interfaces
            .borrow()
            .keys()
            .copied()
            .collect::<Vec<_>>()
    };
    assert_eq!(indexes(&relay), [4242, 4343]);
    assert!(Rc::ptr_eq(
        &relay.interfaces.borrow()[&4242].upgrade().unwrap(),
        &upstream
    ));

    // The interfaces keep the relay alive.
    drop(relay);
    assert_eq!(indexes(&upstream.relay), [4242, 4343]);
    drop(downstream);
    assert_eq!(indexes(&upstream.relay), [4242]);
    let relay = Rc::downgrade(&upstream.relay);
    drop(upstream);
    assert_eq!(relay.strong_count(), 0);

    // The other way around.
    let relay = DhcpRelay::<Test>::new();
    let upstream = relay.add_interface(4242, true).unwrap();
    drop(relay.add_interface(4343, false).unwrap());
    assert_eq!(indexes(&relay), [4242]);
    drop(upstream);
    assert!(indexes(&relay).is_empty());
}

/// Not from upstream.
#[test]
fn settings() {
    let relay = DhcpRelay::<Test>::new();
    for (ifindex, is_upstream) in [(0, true), (-1, true), (DHCP_RELAY_IFINDEX_UNBOUND, false)] {
        assert_eq!(
            relay.add_interface(ifindex, is_upstream).err(),
            Some(Errno::EINVAL)
        );
    }
    let upstream = relay
        .add_interface(DHCP_RELAY_IFINDEX_UNBOUND, true)
        .unwrap();
    let downstream = relay.add_interface(1, false).unwrap();
    assert_eq!(relay.add_interface(1, true).err(), Some(Errno::EEXIST));

    assert_eq!(
        upstream.downstream_set_circuit_id(b"id"),
        Err(Errno::EINVAL)
    );
    assert_eq!(downstream.upstream_set_priority(1), Err(Errno::EINVAL));

    assert_eq!(downstream.get_address(), None);
    assert_eq!(
        downstream.set_address(addr("192.0.2.1"), 33),
        Err(Errno::EINVAL)
    );
    for (prefixlen, broadcast) in [
        (24, "192.0.2.255"),
        (26, "192.0.2.63"),
        (32, "192.0.2.1"),
        (0, "255.255.255.255"),
    ] {
        downstream
            .set_address(addr("192.0.2.1"), prefixlen)
            .unwrap();
        assert_eq!(
            downstream.get_address(),
            Some((addr("192.0.2.1"), prefixlen))
        );
        assert_eq!(downstream.subnet_broadcast.get(), addr(broadcast));
    }
}

fn set_socket(interface: &Interface) -> OwnedFd {
    let (a, b) = socketpair(
        libc::AF_UNIX,
        libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )
    .unwrap();
    *interface.socket_fd.borrow_mut() = Some(Rc::new(a));
    b
}

/// The relay and its two interfaces, along with the server's and the client's end of the sockets.
fn new_relay(m: &mut Test) -> (Relay, Interface, OwnedFd, Interface, OwnedFd) {
    let relay = DhcpRelay::<Test>::new();
    relay.attach_event(0).unwrap();
    assert_eq!(relay.attach_event(0), Err(Errno::EBUSY));
    relay.set_server_address(addr("198.51.100.1")).unwrap();
    relay.set_remote_id(b"test-remote-id");
    relay.set_server_identifier_override(true);

    let upstream = relay.add_interface(4242, true).unwrap();
    upstream.set_ifname("test-upstream");
    assert_eq!(upstream.get_address(), None);
    upstream.set_address(addr("198.51.100.2"), 24).unwrap();
    assert_eq!(upstream.get_address(), Some((addr("198.51.100.2"), 24)));
    let server = set_socket(&upstream);
    upstream.start(m).unwrap();
    assert_eq!(relay.set_server_port(1), Err(Errno::EBUSY));

    let downstream = relay.add_interface(4343, false).unwrap();
    downstream.set_ifname("test-downstream");
    downstream.set_address(addr("192.0.2.1"), 24).unwrap();
    assert_eq!(downstream.start(m), Err(Errno::EADDRNOTAVAIL));
    downstream
        .downstream_set_gateway_address(addr("203.0.113.1"))
        .unwrap();
    downstream
        .downstream_set_circuit_id(b"test-circuit-id")
        .unwrap();
    downstream
        .downstream_set_virtual_subnet_selection(b"test-virtual-net")
        .unwrap();
    let client = set_socket(&downstream);
    downstream.start(m).unwrap();
    assert_eq!(
        downstream.downstream_set_circuit_id(b"other"),
        Err(Errno::EBUSY)
    );

    (relay, upstream, server, downstream, client)
}

fn receive(fd: &OwnedFd) -> Vec<u8> {
    let mut buf = vec![0; next_datagram_size_fd(fd.as_fd()).unwrap()];
    let size = recvmsg_safe(fd.as_fd(), &mut buf, 0, libc::MSG_DONTWAIT)
        .unwrap()
        .size;
    buf.truncate(size);
    buf
}

fn parse(buf: &[u8], op: u8) -> DhcpMessage {
    DhcpMessage::parse(buf, op, Some(XID), libc::ARPHRD_ETHER, Some(&hw_addr())).unwrap()
}

fn fake_server_handler(m: &mut Test, relay: &Relay, fd: &OwnedFd) {
    let message = parse(&receive(fd), BOOTREQUEST);
    assert_eq!(message.header.hops, 1);

    let downstream = relay.downstream_get(&message).unwrap();
    assert!(!downstream.upstream);
    assert_eq!(message.header.giaddr, downstream.gateway_address.get());

    let agent_info = message
        .get_option_sub_tlv(
            SD_DHCP_OPTION_RELAY_AGENT_INFORMATION,
            TlvFlags::DHCP4_SUBOPTION,
        )
        .unwrap();
    let mut tags = Vec::new();
    for (tag, _) in agent_info.iter() {
        let data = agent_info.get_alloc(tag).unwrap();
        let expected = match tag as u8 {
            SD_DHCP_RELAY_AGENT_CIRCUIT_ID => b"test-circuit-id".to_vec(),
            SD_DHCP_RELAY_AGENT_REMOTE_ID => b"test-remote-id".to_vec(),
            SD_DHCP_RELAY_AGENT_VIRTUAL_SUBNET_SELECTION => b"test-virtual-net".to_vec(),
            SD_DHCP_RELAY_AGENT_LINK_SELECTION | SD_DHCP_RELAY_AGENT_SERVER_IDENTIFIER_OVERRIDE => {
                vec![192, 0, 2, 1]
            }
            // Nobody knows with this kind of socket.
            SD_DHCP_RELAY_AGENT_FLAGS => vec![0],
            tag => panic!("{tag}"),
        };
        assert_eq!(data, expected, "{tag}");
        tags.push(tag);
    }
    assert_eq!(tags, [1, 2, 5, 10, 11, 151]);

    m.server_messages
        .push(message.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE).unwrap());
}

fn fake_client_handler(m: &mut Test, fd: &OwnedFd) {
    let mut packet = receive(fd);
    // The first one is sent to a hardware address.
    if m.client_messages.is_empty() {
        packet = udp_packet_verify(&packet, DHCP_PORT_CLIENT, true)
            .unwrap()
            .to_vec();
    }
    let message = parse(&packet, BOOTREPLY);
    assert_eq!(message.header.hops, 0);
    assert!(!message.has_option(SD_DHCP_OPTION_RELAY_AGENT_INFORMATION));
    m.client_messages
        .push(message.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE).unwrap());
}

fn send_message(fd: &OwnedFd, message: &DhcpMessage, message_type: u8) {
    let mut message = message.clone();
    message
        .append_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE, message_type)
        .unwrap();
    message
        .send_udp(fd.as_fd(), Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED, 0)
        .unwrap();
}

fn test() -> Test {
    Test {
        event: EventLoop::new().unwrap(),
        server_messages: Vec::new(),
        client_messages: Vec::new(),
    }
}

#[test]
fn forwarding() {
    let mut test = test();
    let m = &mut test;
    let (relay, upstream, server, downstream, client) = new_relay(m);
    let (server, client) = (Rc::new(server), Rc::new(client));

    let (relay2, server2, client2) = (relay.clone(), server.clone(), client.clone());
    let handle_server = move |m: &mut Test, _, _: Fired| {
        fake_server_handler(m, &relay2, &server2);
        Ok(())
    };
    let handle_client = move |m: &mut Test, _, _: Fired| {
        fake_client_handler(m, &client2);
        Ok(())
    };
    let id = m
        .event
        .add_io(
            server.as_raw_fd(),
            libc::EPOLLIN as u32,
            Rc::new(handle_server),
        )
        .unwrap();
    m.event.set_priority(id, PRIORITY_IMPORTANT).unwrap();
    m.event
        .add_io(
            client.as_raw_fd(),
            libc::EPOLLIN as u32,
            Rc::new(handle_client),
        )
        .unwrap();

    let mut message = DhcpMessage::new();
    message
        .init_header(BOOTREQUEST, XID, libc::ARPHRD_ETHER, Some(&hw_addr()))
        .unwrap();

    // To the server. Those of the types from 100 on are invalid for a reason that differs, and must be dropped.
    send_message(&client, &message, DHCP_DISCOVER);
    send_message(&client, &message, DHCP_REQUEST);
    let mut invalid = message.clone();
    invalid.header.op = BOOTREPLY;
    send_message(&client, &invalid, 100);
    let mut invalid = message.clone();
    invalid.header.hops = 17;
    send_message(&client, &invalid, 101);
    let mut invalid = message.clone();
    invalid.header.giaddr = downstream.address.get();
    send_message(&client, &invalid, 102);
    let mut invalid = message.clone();
    invalid
        .append_option_flag(SD_DHCP_OPTION_RELAY_AGENT_INFORMATION)
        .unwrap();
    send_message(&client, &invalid, 103);
    send_message(&client, &message, DHCP_RELEASE);

    // To the client.
    message.header.op = BOOTREPLY;
    message.header.giaddr = downstream.gateway_address.get();
    message.header.yiaddr = addr("120.86.52.18");
    send_message(&server, &message, DHCP_OFFER);
    let mut valid = message.clone();
    valid.header.ciaddr = addr("120.86.52.18");
    send_message(&server, &valid, DHCP_ACK);
    let mut invalid = message.clone();
    invalid.header.op = BOOTREQUEST;
    send_message(&server, &invalid, 200);
    let mut invalid = message.clone();
    invalid.header.giaddr = Ipv4Addr::UNSPECIFIED;
    send_message(&server, &invalid, 201);
    let mut invalid = message.clone();
    invalid.header.giaddr = addr("135.214.18.0");
    send_message(&server, &invalid, 202);
    send_message(&server, &message, DHCP_NAK);

    while m.server_messages.len() < 3 || m.client_messages.len() < 3 {
        sd_event::run(m, USEC_INFINITY).unwrap();
    }
    while sd_event::run(m, 0).unwrap() {}
    assert_eq!(
        m.server_messages,
        [DHCP_DISCOVER, DHCP_REQUEST, DHCP_RELEASE]
    );
    assert_eq!(m.client_messages, [DHCP_OFFER, DHCP_ACK, DHCP_NAK]);

    assert!(relay.is_running());
    upstream.stop(m);
    downstream.stop(m);
    assert!(!relay.is_running());
}

/// Not from upstream: which interface a message goes to.
#[test]
fn choice_of_interface() {
    let mut test = test();
    let m = &mut test;
    let (relay, upstream, server, downstream, _client) = new_relay(m);

    // The replies for both could not be told apart.
    let other = relay.add_interface(4344, false).unwrap();
    other.set_address(addr("192.0.2.129"), 24).unwrap();
    other
        .downstream_set_gateway_address(addr("203.0.113.1"))
        .unwrap();
    other.downstream_set_circuit_id(b"test-circuit-id").unwrap();
    other
        .downstream_set_virtual_subnet_selection(b"test-virtual-net")
        .unwrap();
    let _other_client = set_socket(&other);
    assert_eq!(other.start(m), Err(Errno::EEXIST));
    assert!(!other.is_running());
    other.stop(m);
    assert_eq!(relay.downstream_interfaces.borrow().len(), 1);
    other
        .downstream_set_circuit_id(b"other-circuit-id")
        .unwrap();
    other.start(m).unwrap();

    let mut message = DhcpMessage::new();
    message
        .init_header(BOOTREPLY, XID, libc::ARPHRD_ETHER, Some(&hw_addr()))
        .unwrap();
    message.header.giaddr = addr("203.0.113.1");
    assert_eq!(relay.downstream_get(&message).err(), Some(Errno::ENOTUNIQ));
    other.stop(m);
    assert!(Rc::ptr_eq(
        &relay.downstream_get(&message).unwrap(),
        &downstream
    ));
    message.header.giaddr = addr("203.0.113.2");
    assert_eq!(relay.downstream_get(&message).err(), Some(Errno::ENODEV));

    // The upstream interface with the highest priority, and the first one of those.
    let mut interfaces = vec![upstream];
    for (ifindex, priority) in [(10, 0), (11, 5), (12, 5), (13, -5)] {
        let i = relay.add_interface(ifindex, true).unwrap();
        i.upstream_set_priority(priority).unwrap();
        let _ = set_socket(&i);
        i.start(m).unwrap();
        interfaces.push(i);
    }
    for expected in [11, 12, 4242, 10, 13] {
        let i = relay.upstream_get().unwrap();
        assert_eq!(i.ifindex, expected);
        i.stop(m);
    }
    assert_eq!(relay.upstream_get().err(), Some(Errno::ENETDOWN));
    drop(server);
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_dhcp_relay() {
    sd_basic::log::fuzz_setup_logging();
    Target::new("fuzz-dhcp-relay").run(|data| {
        let mut test = test();
        let m = &mut test;
        let (_relay, upstream, _server, downstream, _client) = new_relay(m);
        let _ = downstream.downstream_process_message(m, data, None);
        let _ = upstream.upstream_process_message(m, data, None);
        upstream.stop(m);
        downstream.stop(m);
    });
}
