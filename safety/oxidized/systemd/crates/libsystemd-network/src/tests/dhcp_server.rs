use fuzz_harness::Target;
use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use sd_basic::ether_addr_util::HwAddrData;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::socket_util::socketpair;
use sd_basic::time::{USEC_PER_DAY, USEC_PER_HOUR, now, usec_add};
use sd_basic::tmpfile_util::mkdtemp_open;
use sd_basic::{Errno, Result};
use sd_event::{EventLoop, HasEventLoop};
use sd_varlink::json::Value;

use crate::dhcp_message::DhcpMessage;
use crate::dhcp_protocol::*;
use crate::dhcp_server_request::DhcpRequest;
use crate::sd_dhcp_client_id::DhcpClientId;
use crate::sd_dhcp_lease::DhcpLeaseServerType;
use crate::sd_dhcp_server::{DhcpServer, DhcpServerEvent};
use crate::sd_dhcp_server_lease::{DhcpServerLease, dhcp_server_leases_file_get_server_address};

struct Test {
    event: EventLoop<Test>,
    lease_changes: u32,
}

impl HasEventLoop for Test {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

type Server = Rc<DhcpServer<Test>>;

fn test() -> Test {
    Test {
        event: EventLoop::new().unwrap(),
        lease_changes: 0,
    }
}

/// Address of the server, and one of those that are `n` behind it.
const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;

fn lo(n: u32) -> Ipv4Addr {
    (u32::from(LOOPBACK) + n).into()
}

/// Gives the server a socket whose other end is returned.
fn set_socket(server: &Server) -> OwnedFd {
    let (a, b) = socketpair(
        libc::AF_UNIX,
        libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )
    .unwrap();
    *server.socket_fd.borrow_mut() = Some(Rc::new(a));
    b
}

fn new_server() -> (Server, OwnedFd) {
    let server = DhcpServer::new(4242).unwrap();
    server.configure_pool(LOOPBACK, 8, 0, 0).unwrap();
    server.attach_event(0).unwrap();
    let socket = set_socket(&server);
    (server, socket)
}

fn client_id(raw: &[u8]) -> DhcpClientId {
    let mut id = DhcpClientId::default();
    id.set_raw(raw).unwrap();
    id
}

fn new_message() -> DhcpMessage {
    let mut message = DhcpMessage::new();
    let hw_addr = HwAddrData::new(b"ABCDEF").unwrap();
    message
        .init_header(BOOTREQUEST, 0x12345678, libc::ARPHRD_ETHER, Some(&hw_addr))
        .unwrap();
    message
}

fn set_message_type(message: &mut DhcpMessage, message_type: u8) {
    message.remove_option(SD_DHCP_OPTION_MESSAGE_TYPE);
    message
        .append_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE, message_type)
        .unwrap();
}

fn set_address(message: &mut DhcpMessage, code: u8, address: Ipv4Addr) {
    message.remove_option(code);
    message.append_option_address(code, address).unwrap();
}

fn set_client_id(message: &mut DhcpMessage, id: &DhcpClientId) {
    message.remove_option(SD_DHCP_OPTION_CLIENT_IDENTIFIER);
    message.append_option_client_id(id).unwrap();
}

fn process_one(m: &mut Test, server: &Server, message: &DhcpMessage) -> Result<u8> {
    server.process_message(m, &message.build().unwrap(), None)
}

#[test]
fn basic() {
    let mut m = test();
    assert_eq!(DhcpServer::<Test>::new(0).err(), Some(Errno::EINVAL));
    let server = DhcpServer::<Test>::new(4242).unwrap();

    server.attach_event(0).unwrap();
    assert_eq!(server.attach_event(0), Err(Errno::EBUSY));
    server.detach_event();
    server.attach_event(0).unwrap();
    assert_eq!(server.attach_event(0), Err(Errno::EBUSY));

    assert_eq!(server.start(&mut m), Err(Errno::EUNATCH));

    assert_eq!(
        server.configure_pool(Ipv4Addr::UNSPECIFIED, 28, 0, 0),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        server.configure_pool(LOOPBACK, 38, 0, 0),
        Err(Errno::ERANGE)
    );
    server.configure_pool(LOOPBACK, 8, 0, 0).unwrap();
    server.configure_pool(LOOPBACK, 8, 0, 0).unwrap();
    assert_eq!(
        server.configure_pool(Ipv4Addr::UNSPECIFIED, 8, 0, 1),
        Err(Errno::EINVAL)
    );
    server.configure_pool(LOOPBACK, 8, 0, 1).unwrap();

    let _socket = set_socket(&server);
    server.start(&mut m).unwrap();
    server.start(&mut m).unwrap();
    assert!(server.is_running());
    server.stop(&mut m);
    server.stop(&mut m);
    assert!(!server.is_running());
    server.start(&mut m).unwrap();
    server.stop(&mut m);
}

#[test]
fn configure_pool() {
    let address = Ipv4Addr::new(192, 0, 2, 1);
    let server = DhcpServer::<Test>::new(4242).unwrap();
    let pool = || (server.pool_offset(), server.pool_size());

    server.configure_pool(address, 24, 0, 0).unwrap();
    assert_eq!(pool(), (1, 254));
    server.configure_pool(address, 24, 0, 254).unwrap();
    assert_eq!(
        server.configure_pool(address, 24, 0, 255),
        Err(Errno::ERANGE)
    );

    server.configure_pool(address, 24, 254, 0).unwrap();
    assert_eq!(pool(), (254, 1));
    server.configure_pool(address, 24, 254, 1).unwrap();
    for (offset, size) in [
        (254, 2),
        (255, 0),
        (255, 1),
        (256, 0),
        (256, 1),
        (u32::MAX, 0),
        (u32::MAX, 1),
    ] {
        assert_eq!(
            server.configure_pool(address, 24, offset, size),
            Err(Errno::ERANGE),
            "{offset} {size}"
        );
        assert_eq!(pool(), (254, 1));
    }

    server.configure_pool(address, 30, 2, 1).unwrap();
    assert_eq!(pool(), (2, 1));
    assert_eq!(server.configure_pool(address, 30, 3, 0), Err(Errno::ERANGE));
    assert_eq!(pool(), (2, 1));
    assert_eq!(server.configure_pool(address, 32, 0, 0), Err(Errno::ERANGE));
}

#[test]
fn process_message() {
    let mut test = test();
    let m = &mut test;
    let mut message = new_message();
    message.append_option_hostname(0, false, "TESTHN").unwrap();

    let (server, _socket) = new_server();
    server
        .set_static_lease(Some(lo(42)), b"\x01ABCDEG", None)
        .unwrap();
    server.start(m).unwrap();

    set_message_type(&mut message, DHCP_DISCOVER);
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_OFFER));

    // No message type.
    message.remove_option(SD_DHCP_OPTION_MESSAGE_TYPE);
    assert_eq!(process_one(m, &server, &message), Err(Errno::ENODATA));
    set_message_type(&mut message, DHCP_DISCOVER);

    // Invalid values in the header.
    message.header.op = 0;
    assert_eq!(process_one(m, &server, &message), Err(Errno::EBADMSG));
    message.header.op = BOOTREQUEST;
    message.header.htype = 0;
    assert_eq!(process_one(m, &server, &message), Err(Errno::EBADMSG));
    message.header.htype = 1;
    message.header.hlen = 0;
    assert_eq!(process_one(m, &server, &message), Err(Errno::EBADMSG));
    message.header.hlen = 6;

    // Rebooting, without and with an invalid address.
    set_message_type(&mut message, DHCP_REQUEST);
    assert_eq!(process_one(m, &server, &message), Err(Errno::ENODATA));
    set_address(
        &mut message,
        SD_DHCP_OPTION_REQUESTED_IP_ADDRESS,
        0x12345678.into(),
    );
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_NAK));

    // Selecting.
    set_address(&mut message, SD_DHCP_OPTION_SERVER_IDENTIFIER, LOOPBACK);
    set_address(&mut message, SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, lo(3));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));

    // For another server.
    set_address(
        &mut message,
        SD_DHCP_OPTION_SERVER_IDENTIFIER,
        0x12345678.into(),
    );
    assert_eq!(process_one(m, &server, &message), Ok(0));
    set_address(&mut message, SD_DHCP_OPTION_SERVER_IDENTIFIER, LOOPBACK);

    // Another address, and the previous one again.
    set_address(&mut message, SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, lo(4));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));
    set_address(&mut message, SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, lo(3));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));

    // With a client ID, and with another address.
    set_client_id(&mut message, &client_id(b"\x01ABCDEF"));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));
    set_address(&mut message, SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, lo(30));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));

    // The client gets a static lease.
    assert_eq!(
        server.set_static_lease(Some(lo(31)), b"\x01ABCDEF", None),
        Err(Errno::EBUSY)
    );
    server.stop(m);
    server
        .set_static_lease(Some(lo(31)), b"\x01ABCDEF", None)
        .unwrap();
    server.start(m).unwrap();

    set_message_type(&mut message, DHCP_DISCOVER);
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_OFFER));

    // Neither bound nor static, bound, and static.
    set_message_type(&mut message, DHCP_REQUEST);
    set_address(&mut message, SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, lo(29));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_NAK));
    set_address(&mut message, SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, lo(30));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_NAK));
    set_address(&mut message, SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, lo(31));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));

    message.header.ciaddr = lo(31);
    set_message_type(&mut message, DHCP_RELEASE);
    assert_eq!(process_one(m, &server, &message), Ok(0));
    assert!(server.get_bound_leases().is_empty());
    message.header.ciaddr = Ipv4Addr::UNSPECIFIED;
    set_message_type(&mut message, DHCP_REQUEST);

    server.stop(m);
    server.set_static_lease(None, b"\x01ABCDEF", None).unwrap();
    server.start(m).unwrap();

    set_address(&mut message, SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, lo(29));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));

    // The address of a static lease, for another client.
    set_client_id(&mut message, &client_id(b"\x01ABCDEH"));
    set_address(&mut message, SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, lo(42));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_NAK));

    // For the right client, but another address, and with the right one twice.
    set_client_id(&mut message, &client_id(b"\x01ABCDEG"));
    set_address(&mut message, SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, lo(41));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_NAK));
    set_address(&mut message, SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, lo(42));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));
}

#[test]
fn rapid_commit_ipv6_only_preferred() {
    let mut test = test();
    let m = &mut test;
    let mut message = new_message();
    set_message_type(&mut message, DHCP_DISCOVER);
    message
        .append_option_flag(SD_DHCP_OPTION_RAPID_COMMIT)
        .unwrap();

    let (server, _socket) = new_server();
    server
        .set_ipv6_only_preferred_usec(MIN_V6ONLY_WAIT_USEC)
        .unwrap();
    server.start(m).unwrap();

    assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));

    // The reply would have the option, so there has to be an offer first.
    let prl = BTreeSet::from([SD_DHCP_OPTION_IPV6_ONLY_PREFERRED]);
    message.append_option_parameter_request_list(&prl).unwrap();
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_OFFER));

    server.set_ipv6_only_preferred_usec(0).unwrap();
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));
}

#[test]
fn static_lease_client_id_change() {
    let mut test = test();
    let m = &mut test;
    let id_mac = client_id(b"\x01ABCDEF");
    // According to RFC 4361, as networkd sends them.
    let id_duid = client_id(&[0xff, 0x12, 0x34, 0x56, 0x78, 0x00, 0x04, 0xde, 0xad]);
    let id_duid_other = client_id(&[0xff, 0x12, 0x34, 0x56, 0x78, 0x00, 0x04, 0xbe, 0xef]);

    let (server, _socket) = new_server();
    server
        .set_static_lease(Some(lo(42)), id_mac.get_raw().unwrap(), None)
        .unwrap();
    server.start(m).unwrap();
    let check_bound_lease = |id: &DhcpClientId| {
        let leases = server.get_bound_leases();
        assert_eq!(leases.len(), 1);
        assert_eq!((leases[0].address, &leases[0].client_id), (lo(42), id));
    };

    let mut message = new_message();
    set_address(&mut message, SD_DHCP_OPTION_SERVER_IDENTIFIER, LOOPBACK);
    set_address(&mut message, SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, lo(42));

    // A client ID made from the hardware address, and then a DUID, from the same host.
    for id in [&id_mac, &id_duid] {
        set_client_id(&mut message, id);
        set_message_type(&mut message, DHCP_DISCOVER);
        assert_eq!(process_one(m, &server, &message), Ok(DHCP_OFFER));
        set_message_type(&mut message, DHCP_REQUEST);
        assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));
        check_bound_lease(id);
    }

    // Another host with the same hardware address, and one with the client ID that the host had before.
    for (last, id) in [(b'F', &id_duid_other), (b'X', &id_mac)] {
        message.header.chaddr[5] = last;
        set_client_id(&mut message, id);
        set_message_type(&mut message, DHCP_DISCOVER);
        assert_eq!(process_one(m, &server, &message), Err(Errno::EADDRINUSE));
        set_message_type(&mut message, DHCP_REQUEST);
        assert_eq!(process_one(m, &server, &message), Ok(DHCP_NAK));
        check_bound_lease(&id_duid);
    }
    message.header.chaddr[5] = b'F';

    // The host goes back to the first one.
    set_client_id(&mut message, &id_mac);
    set_message_type(&mut message, DHCP_DISCOVER);
    message
        .append_option_flag(SD_DHCP_OPTION_RAPID_COMMIT)
        .unwrap();
    assert_eq!(process_one(m, &server, &message), Ok(DHCP_ACK));
    check_bound_lease(&id_mac);
}

#[test]
fn static_lease_special_addresses() {
    let server = DhcpServer::<Test>::new(4242).unwrap();
    server.configure_pool(LOOPBACK, 8, 0, 0).unwrap();
    for (address, last, usable) in [
        (Ipv4Addr::new(127, 0, 0, 0), b'G', false),
        (Ipv4Addr::new(127, 255, 255, 255), b'H', false),
        (lo(42), b'I', true),
    ] {
        let id = [1, b'A', b'B', b'C', b'D', b'E', last];
        server.set_static_lease(Some(address), &id, None).unwrap();
        let mut req = DhcpRequest::new(DhcpMessage::new());
        req.client_id = client_id(&id);
        assert_eq!(server.get_static_lease(&req).is_some(), usable, "{address}");
    }
}

#[test]
fn set_static_lease() {
    let server = DhcpServer::<Test>::new(4242).unwrap();
    let set = |address: u32, id: u32| {
        server.set_static_lease(Some(address.into()), &id.to_ne_bytes(), None)
    };

    assert_eq!(set(0x01020304, 0x01020304), Ok(()));
    assert_eq!(set(0x01020304, 0x01020304), Err(Errno::EEXIST));
    assert_eq!(set(0x01020304, 0x01020305), Err(Errno::EEXIST));
    assert_eq!(set(0x01020305, 0x01020304), Err(Errno::EEXIST));

    assert_eq!(set(0x01020305, 0x01020305), Ok(()));
    assert_eq!(set(0, 0x01020305), Ok(()));
    assert_eq!(set(0x01020306, 0x01020305), Ok(()));
    assert_eq!(set(0, 0x01020305), Ok(()));
    // These are not there.
    assert_eq!(set(0, 0x01020305), Ok(()));
    assert_eq!(set(0, 0x01020306), Ok(()));
}

#[test]
fn set_domain_name() {
    let server = DhcpServer::<Test>::new(4242).unwrap();
    for (name, expected) in [
        (Some("example.com"), Ok(true)),
        (Some("example.com"), Ok(false)),
        (Some("test.local"), Ok(true)),
        (None, Ok(true)),
        (None, Ok(false)),
        (Some("invalid..domain"), Err(Errno::EINVAL)),
        (Some(""), Ok(true)),
        (None, Ok(true)),
        (Some("sub.example.com"), Ok(true)),
        (Some("local"), Ok(true)),
    ] {
        assert_eq!(server.set_domain_name(name), expected, "{name:?}");
    }
}

/// Not from upstream: what is in a reply, and the events of the socket.
#[test]
fn reply() {
    let mut test = test();
    let m = &mut test;
    let (server, socket) = new_server();
    server
        .set_static_lease(Some(lo(42)), b"\x01ABCDEF", Some("host.example.com"))
        .unwrap();
    server
        .set_servers(DhcpLeaseServerType::Dns, &[Ipv4Addr::UNSPECIFIED, lo(1)])
        .unwrap();
    server.set_router(Some(Ipv4Addr::UNSPECIFIED));
    server.set_domain_name(Some("example.com")).unwrap();
    server.set_boot_filename(Some("boot.img")).unwrap();
    server.set_boot_server_address(lo(7));
    server.set_callback(Some(Rc::new(|m, _, event| {
        assert_eq!(event, DhcpServerEvent::LeaseChanged);
        m.lease_changes += 1;
    })));
    server.start(m).unwrap();
    assert_eq!(
        server.set_servers(DhcpLeaseServerType::Ntp, &[]),
        Err(Errno::EBUSY)
    );

    let mut message = new_message();
    set_message_type(&mut message, DHCP_DISCOVER);
    message
        .append_option_flag(SD_DHCP_OPTION_RAPID_COMMIT)
        .unwrap();
    message
        .append_option_sec(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME, USEC_PER_DAY)
        .unwrap();
    nix::unistd::write(&socket, &message.build().unwrap()).unwrap();
    assert_eq!(sd_event::run(m, 0), Ok(true));
    assert_eq!(m.lease_changes, 1);

    let mut buf = [0; 1500];
    let n = nix::unistd::read(&socket, &mut buf).unwrap();
    // The whole packet, as it is sent to a hardware address.
    assert_eq!(&buf[12..20], [127, 0, 0, 1, 127, 0, 0, 43]);
    let reply = DhcpMessage::parse(
        &buf[28..n],
        BOOTREPLY,
        Some(0x12345678),
        libc::ARPHRD_ETHER,
        None,
    )
    .unwrap();
    assert_eq!((reply.header.yiaddr, reply.header.siaddr), (lo(42), lo(7)));
    assert_eq!(
        reply.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE),
        Ok(DHCP_ACK)
    );
    assert_eq!(
        reply.get_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER),
        Ok(LOOPBACK)
    );
    assert_eq!(
        reply.get_option_address(SD_DHCP_OPTION_SUBNET_MASK),
        Ok(Ipv4Addr::new(255, 0, 0, 0))
    );
    assert_eq!(
        reply.get_option_address(SD_DHCP_OPTION_ROUTER),
        Ok(LOOPBACK)
    );
    assert_eq!(
        reply.get_option_addresses(SD_DHCP_OPTION_DOMAIN_NAME_SERVER),
        Ok(vec![LOOPBACK, lo(1)])
    );
    assert_eq!(
        reply.get_option_sec(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME, true),
        Ok(12 * USEC_PER_HOUR)
    );
    assert_eq!(
        reply
            .get_option_string(SD_DHCP_OPTION_BOOT_FILENAME)
            .as_deref(),
        Ok("boot.img")
    );
    assert_eq!(
        reply
            .get_option_string(SD_DHCP_OPTION_DOMAIN_NAME)
            .as_deref(),
        Ok("example.com")
    );
    assert_eq!(
        reply.get_option_hostname().as_deref(),
        Ok("host.example.com")
    );
    assert_eq!(reply.get_option_flag(SD_DHCP_OPTION_RAPID_COMMIT), Ok(()));

    assert_eq!(
        server.get_lease_address_by_name("host.example.com"),
        Ok(lo(42))
    );
    assert_eq!(
        server.get_lease_address_by_name("other.example.com"),
        Err(Errno::ENOENT)
    );

    server.forcerenew(m).unwrap();
    let n = nix::unistd::read(&socket, &mut buf).unwrap();
    let message = DhcpMessage::parse(&buf[..n], BOOTREPLY, None, libc::ARPHRD_ETHER, None).unwrap();
    assert_eq!(
        message.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE),
        Ok(DHCP_FORCERENEW)
    );
    server.stop(m);
}

fn lease(i: u8) -> DhcpServerLease {
    DhcpServerLease {
        client_id: client_id(&[2, i]),
        htype: libc::ARPHRD_ETHER as u8,
        hw_addr: HwAddrData::new(&[3; 6]).unwrap(),
        address: Ipv4Addr::new(10, 0, 0, i),
        gateway: Ipv4Addr::UNSPECIFIED,
        expiration: usec_add(now(libc::CLOCK_BOOTTIME), USEC_PER_DAY),
        hostname: (i % 2 == 0).then(|| format!("host{i}")),
    }
}

/// Not from upstream: leases are saved and loaded as they are, except for the gateway.
#[test]
fn lease_file() {
    let mut test = test();
    let m = &mut test;
    let (dir_fd, dir) = mkdtemp_open(None, nix::fcntl::OFlag::empty()).unwrap();
    let new = || {
        let server = DhcpServer::<Test>::new(1).unwrap();
        server.attach_event(0).unwrap();
        server
            .configure_pool(Ipv4Addr::new(10, 0, 0, 1), 24, 0, 0)
            .unwrap();
        server
            .set_lease_file(Some(dir_fd.as_fd()), Some("sub/leases"))
            .unwrap();
        server
    };
    let server = new();
    let expired = DhcpServerLease {
        expiration: 1,
        ..lease(4)
    };
    for lease in [lease(2), lease(3), expired] {
        server.bound_leases.borrow_mut().put(lease).unwrap();
    }
    server.save_leases(&m.event).unwrap();
    let path = format!("{dir}/sub/leases");
    assert_eq!(
        dhcp_server_leases_file_get_server_address(Some(AT_FDCWD), &path),
        Ok((Ipv4Addr::new(10, 0, 0, 1), 24))
    );

    let loaded = new();
    let _socket = set_socket(&loaded);
    loaded.start(m).unwrap();
    assert_eq!(loaded.get_bound_leases(), server.get_bound_leases()[..2]);
    loaded.stop(m);

    let mut v = Value::NULL;
    loaded.bound_leases_append_json(&m.event, &mut v).unwrap();
    loaded.static_leases_append_json(&mut v).unwrap();
    let keys: Vec<_> = v["Leases"][0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(v.as_object().unwrap().len(), 1);
    assert_eq!(
        keys,
        [
            "ClientId",
            "AddressString",
            "Address",
            "Hostname",
            "HardwareAddressType",
            "HardwareAddressLength",
            "HardwareAddress",
            "ExpirationUSec",
            "ExpirationRealtimeUSec",
        ]
    );
    assert_eq!(v["Leases"][0]["AddressString"], "10.0.0.2");

    rm_rf(&dir, RemoveFlags::ROOT | RemoveFlags::PHYSICAL).unwrap();
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_dhcp_server() {
    sd_basic::log::fuzz_setup_logging();
    let (dir_fd, dir) = mkdtemp_open(None, nix::fcntl::OFlag::empty()).unwrap();
    Target::new("fuzz-dhcp-server").run(|data| {
        let mut test = test();
        let m = &mut test;
        let server = DhcpServer::<Test>::new(1).unwrap();
        server.attach_event(0).unwrap();
        let _socket = set_socket(&server);
        server
            .set_lease_file(Some(dir_fd.as_fd()), Some("leases"))
            .unwrap();
        server
            .configure_pool(Ipv4Addr::new(10, 0, 0, 1), 24, 0, 0)
            .unwrap();
        for i in [2, 3] {
            server.bound_leases.borrow_mut().put(lease(i)).unwrap();
        }
        for i in [3, 4] {
            server
                .set_static_lease(Some(Ipv4Addr::new(10, 0, 0, i)), &[2, i], None)
                .unwrap();
        }
        server.start(m).unwrap();
        let _ = server.process_message(m, data, None);
        server.save_leases(&m.event).unwrap();
        server.bound_leases.take();
        server.load_leases(&m.event).unwrap();
        server.stop(m);
    });
    rm_rf(&dir, RemoveFlags::ROOT | RemoveFlags::PHYSICAL).unwrap();
}
