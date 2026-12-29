use fuzz_harness::Target;
use std::net::Ipv4Addr;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::rc::Rc;

use sd_basic::Errno;
use sd_basic::ether_addr_util::HwAddrData;
use sd_basic::socket_util::{Sockaddr, bind, next_datagram_size_fd, socket, socketpair};
use sd_basic::time::{TripleTimestamp, USEC_INFINITY, USEC_PER_DAY, USEC_PER_SEC, Usec};
use sd_basic::virt::{Virtualization, detect_vm, running_in_userns};
use sd_event::{EventLoop, HasEventLoop, PRIORITY_IMPORTANT, PRIORITY_NORMAL};

use crate::dhcp_message::{Dhcp6rd, DhcpMessage};
use crate::dhcp_protocol::*;
use crate::dhcp_route::DhcpRoute;
use crate::ip_util::{udp_packet_build, udp_packet_verify};
use crate::sd_dhcp_client::{DhcpClient, DhcpClientEvent};
use crate::sd_dhcp_lease::{DhcpLeaseServerType, DhcpReply, dhcp_client_parse_message};
use crate::socket_util::{ETH_P_IP, sockaddr_ll};
use crate::tlv_util::{Tlv, TlvFlags};

const HW_ADDR: &[u8] = b"ABC123";
const SERVER_PORT: u16 = 1067;
const CLIENT_PORT: u16 = 1068;
const IPTOS_CLASS_CS3: u8 = 0x60;

const PREFIX: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 0);
const SERVER_ADDRESS: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 1);
const CLIENT_ADDRESS: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 100);
const BROADCAST: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 255);
const NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
const LIFETIME: Usec = USEC_PER_DAY;

const CLIENT_ID: (u8, [u8; 9]) = (0, [1, 2, 3, 4, 5, 6, 7, 8, 9]);
const USER_CLASS: [&str; 2] = ["user-class-hoge", "user-class-foo"];
const VENDOR_SPECIFIC: [&str; 2] = ["vendor-specific-hoge", "vendor-specific-foo"];
const VENDOR_CLASS: &str = "vendor-class";
const MUD_URL: &str = "https://mud-url.example.com";
const HOSTNAME: &str = "hogehoge.example.com";
const MTU: u16 = 3000;
const EXTRA_OPTIONS: [(u8, &str); 2] = [(163, "private_option_163"), (164, "private_option_164")];

/// Are not assigned.
const REQUESTED: std::ops::RangeInclusive<u8> = 178..=207;

type Client = Rc<DhcpClient<State>>;

struct State {
    event: EventLoop<State>,
    exit: bool,
    server_fd: OwnedFd,
    /// How often the server and the callback were called.
    n_server: usize,
    n_client: usize,
}

impl HasEventLoop for State {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl State {
    fn run_loop(&mut self) {
        while !self.exit {
            sd_event::run(self, USEC_INFINITY).unwrap();
        }
    }

    /// Lets a timer of the client fire now.
    fn fire(&mut self, timer: &std::cell::Cell<Option<sd_event::SourceId>>) {
        self.event
            .set_time_relative(timer.get().unwrap(), 0)
            .unwrap();
    }

    fn defer(&mut self, client: &Client, handler: impl Fn(&mut State, &Client) + 'static) {
        let client = client.clone();
        let handler: sd_event::Handler<State> = Rc::new(move |m, _, _| {
            handler(m, &client);
            Ok(())
        });
        self.event.add_defer(handler).unwrap();
    }

    /// The request that has come in.
    fn receive(&self, client: &Client, raw: bool, check_xid: bool) -> DhcpMessage {
        let mut buf = vec![0; next_datagram_size_fd(self.server_fd.as_fd()).unwrap()];
        nix::unistd::read(&self.server_fd, &mut buf).unwrap();
        let payload = if raw {
            udp_packet_verify(&buf, SERVER_PORT, true).unwrap()
        } else {
            &buf
        };
        let hw_addr = HwAddrData::new(HW_ADDR).unwrap();
        let xid = check_xid.then(|| client.xid.get());
        DhcpMessage::parse(
            payload,
            BOOTREQUEST,
            xid,
            libc::ARPHRD_ETHER,
            Some(&hw_addr),
        )
        .unwrap()
    }

    fn send(&self, raw: bool, message: &DhcpMessage) {
        let payload = message.build().unwrap();
        let headers = udp_packet_build(
            SERVER_ADDRESS,
            SERVER_PORT,
            message.header.yiaddr,
            CLIENT_PORT,
            IPTOS_CLASS_CS3.into(),
            &[&payload],
        )
        .unwrap();
        let packet = if raw {
            [&headers[..], &payload].concat()
        } else {
            payload
        };
        nix::unistd::write(&self.server_fd, &packet).unwrap();
    }

    fn reply(&self, client: &Client, raw: bool, request: &DhcpMessage, message_type: u8) {
        self.send(raw, &create_reply(client, request, message_type));
    }
}

fn setup(
    server: impl Fn(&mut State, &Client, usize) + 'static,
    callback: impl Fn(&mut State, &Client, usize, DhcpClientEvent) + 'static,
) -> (State, Client) {
    let flags = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    let (ours, server_fd) = socketpair(libc::AF_UNIX, flags, 0).unwrap();
    let (m, client) = setup_with(server_fd, server, callback);
    client.test_socket.replace(Some(ours));
    (m, client)
}

fn setup_with(
    server_fd: OwnedFd,
    server: impl Fn(&mut State, &Client, usize) + 'static,
    callback: impl Fn(&mut State, &Client, usize, DhcpClientEvent) + 'static,
) -> (State, Client) {
    let mut m = State {
        event: EventLoop::new().unwrap(),
        exit: false,
        server_fd,
        n_server: 0,
        n_client: 0,
    };

    let client = DhcpClient::new();
    client.attach_event(PRIORITY_NORMAL).unwrap();
    client.set_ifindex(42).unwrap();
    client
        .set_mac(HW_ADDR, Some(&[0xff; 6]), libc::ARPHRD_ETHER)
        .unwrap();
    client.set_callback(Some(Rc::new(move |m: &mut State, client, event| {
        m.n_client += 1;
        callback(m, client, m.n_client, event);
        Ok(())
    })));
    client.set_port(SERVER_PORT).unwrap();
    client.set_client_port(CLIENT_PORT).unwrap();
    client.set_ip_service_type(IPTOS_CLASS_CS3).unwrap();

    for option in REQUESTED {
        client.set_request_option(option).unwrap();
    }
    client.set_client_id(CLIENT_ID.0, &CLIENT_ID.1).unwrap();
    client.set_mtu(MTU.into()).unwrap();
    client.set_mud_url(MUD_URL).unwrap();
    client.set_hostname(Some(HOSTNAME)).unwrap();
    client
        .set_vendor_class_identifier(Some(VENDOR_CLASS))
        .unwrap();

    let mut vendor_options = Tlv::new(TlvFlags::DHCP4_SUBOPTION);
    for (tag, s) in (1..).zip(VENDOR_SPECIFIC) {
        vendor_options.append(tag, s.as_bytes()).unwrap();
    }
    client
        .set_vendor_options(Some(Rc::new(vendor_options)))
        .unwrap();
    client.set_user_class(&USER_CLASS).unwrap();
    let mut extra_options = Tlv::new(TlvFlags::DHCP4);
    for (code, s) in EXTRA_OPTIONS {
        extra_options.append(code.into(), s.as_bytes()).unwrap();
    }
    client
        .set_extra_options(Some(Rc::new(extra_options)))
        .unwrap();

    let c = client.clone();
    let handler: sd_event::Handler<State> = Rc::new(move |m, _, _| {
        m.n_server += 1;
        server(m, &c, m.n_server);
        Ok(())
    });
    let id = m
        .event
        .add_io(m.server_fd.as_raw_fd(), libc::EPOLLIN as u32, handler)
        .unwrap();
    m.event.set_priority(id, PRIORITY_IMPORTANT).unwrap();
    let timeout: sd_event::Handler<State> = Rc::new(|_, _, _| panic!("timed out"));
    m.event
        .add_time_relative(libc::CLOCK_BOOTTIME, 30 * USEC_PER_SEC, 0, timeout)
        .unwrap();
    (m, client)
}

fn create_reply(client: &Client, request: &DhcpMessage, message_type: u8) -> DhcpMessage {
    let mut m = DhcpMessage::new();
    let hw = request.get_hw_addr().unwrap();
    m.init_header(
        BOOTREPLY,
        request.header.xid,
        request.header.htype.into(),
        Some(&hw),
    )
    .unwrap();

    if client.bootp.get() {
        m.header.yiaddr = CLIENT_ADDRESS;
        m.header.siaddr = SERVER_ADDRESS;
        m.append_option_address(SD_DHCP_OPTION_SUBNET_MASK, NETMASK)
            .unwrap();
        m.append_option_address(SD_DHCP_OPTION_BROADCAST, BROADCAST)
            .unwrap();
        return m;
    }

    m.append_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE, message_type)
        .unwrap();
    m.append_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER, SERVER_ADDRESS)
        .unwrap();
    if message_type == DHCP_NAK {
        m.append_option_string(SD_DHCP_OPTION_ERROR_MESSAGE, "test error message")
            .unwrap();
        return m;
    }
    m.header.yiaddr = CLIENT_ADDRESS;
    m.append_option_address(SD_DHCP_OPTION_SUBNET_MASK, NETMASK)
        .unwrap();
    m.append_option_address(SD_DHCP_OPTION_BROADCAST, BROADCAST)
        .unwrap();
    m.append_option_sec(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME, LIFETIME)
        .unwrap();
    // These two make no sense, and have to be corrected.
    m.append_option_sec(SD_DHCP_OPTION_REBINDING_TIME, LIFETIME + USEC_PER_SEC)
        .unwrap();
    m.append_option_sec(SD_DHCP_OPTION_RENEWAL_TIME, LIFETIME - USEC_PER_SEC)
        .unwrap();
    m
}

fn verify_header(m: &DhcpMessage) {
    assert_eq!(m.header.op, BOOTREQUEST);
    assert_eq!(u16::from(m.header.htype), libc::ARPHRD_ETHER);
    assert_eq!(m.get_hw_addr().unwrap().bytes(), HW_ADDR);
}

fn verify_basic_options(m: &DhcpMessage, message_type: u8) {
    verify_header(m);
    assert_eq!(
        m.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE),
        Ok(message_type)
    );
    assert_eq!(
        m.get_option_client_id().unwrap().get(),
        Ok((CLIENT_ID.0, &CLIENT_ID.1[..]))
    );
}

fn verify_request(m: &DhcpMessage, message_type: u8) {
    verify_basic_options(m, message_type);

    let prl = m.get_option_parameter_request_list().unwrap();
    assert!(REQUESTED.into_iter().all(|code| prl.contains(&code)));
    assert_eq!(
        m.get_option_u16(SD_DHCP_OPTION_MAXIMUM_MESSAGE_SIZE),
        Ok(MTU)
    );
    assert_eq!(
        m.get_option_string(SD_DHCP_OPTION_MUD_URL).unwrap(),
        MUD_URL
    );
    assert_eq!(m.get_option_hostname().unwrap(), HOSTNAME);
    assert_eq!(
        m.get_option_string(SD_DHCP_OPTION_VENDOR_CLASS_IDENTIFIER)
            .unwrap(),
        VENDOR_CLASS
    );

    let code = SD_DHCP_OPTION_VENDOR_SPECIFIC_INFORMATION;
    let vendor_specific = m
        .get_option_sub_tlv(code, TlvFlags::DHCP4_SUBOPTION)
        .unwrap();
    assert_eq!(vendor_specific.iter().count(), VENDOR_SPECIFIC.len());
    for (tag, s) in (1..).zip(VENDOR_SPECIFIC) {
        assert_eq!(vendor_specific.get(tag), Ok(s.as_bytes()));
    }

    let user_class = m
        .get_option_length_prefixed_data(SD_DHCP_OPTION_USER_CLASS, 1)
        .unwrap();
    assert_eq!(user_class, USER_CLASS.map(str::as_bytes));
    for (code, s) in EXTRA_OPTIONS {
        assert_eq!(m.get_option_string(code).unwrap(), s);
    }
}

fn verify_anonymized_request(m: &DhcpMessage, message_type: u8) {
    verify_basic_options(m, message_type);
    let prl = m.get_option_parameter_request_list().unwrap();
    assert!(!REQUESTED.into_iter().any(|code| prl.contains(&code)));
    for code in [
        SD_DHCP_OPTION_MAXIMUM_MESSAGE_SIZE,
        SD_DHCP_OPTION_MUD_URL,
        SD_DHCP_OPTION_HOST_NAME,
        SD_DHCP_OPTION_FQDN,
        SD_DHCP_OPTION_VENDOR_CLASS_IDENTIFIER,
        SD_DHCP_OPTION_VENDOR_SPECIFIC_INFORMATION,
        SD_DHCP_OPTION_USER_CLASS,
        163,
        164,
    ] {
        assert!(!m.has_option(code));
    }
}

fn verify_server_address(m: &DhcpMessage) {
    assert_eq!(
        m.get_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER),
        Ok(SERVER_ADDRESS)
    );
}

fn verify_client_address(m: &DhcpMessage, header: bool) {
    if header {
        assert_eq!(m.header.ciaddr, CLIENT_ADDRESS);
    } else {
        assert_eq!(
            m.get_option_address(SD_DHCP_OPTION_REQUESTED_IP_ADDRESS),
            Ok(CLIENT_ADDRESS)
        );
    }
}

/// A request for the address that was offered.
fn verify_requesting(m: &DhcpMessage) {
    verify_request(m, DHCP_REQUEST);
    verify_server_address(m);
    verify_client_address(m, false);
}

fn verify_reply(client: &Client, state: DhcpState) {
    assert_eq!(client.get_state(), state);
    let lease = client.get_lease().unwrap();
    assert_eq!(lease.get_address(), Ok(CLIENT_ADDRESS));
    assert_eq!(lease.get_server_identifier(), Ok(SERVER_ADDRESS));
    assert_eq!(lease.get_broadcast(), Ok(BROADCAST));
    assert_eq!(lease.get_netmask(), Ok(NETMASK));
    assert_eq!(lease.get_prefix(), Ok((PREFIX, 24)));
    if client.bootp.get() {
        assert_eq!(lease.get_lifetime(), Ok(USEC_INFINITY));
    } else {
        assert_eq!(lease.get_lifetime(), Ok(LIFETIME));
        assert_eq!(lease.get_t1(), Ok(LIFETIME / 2));
        assert_eq!(lease.get_t2(), Ok(LIFETIME * 7 / 8));
        let started = lease.get_timestamp(libc::CLOCK_BOOTTIME).unwrap();
        assert_eq!(
            lease.get_t1_timestamp(libc::CLOCK_BOOTTIME),
            Ok(started + LIFETIME / 2)
        );
    }
}

fn run(m: &mut State, client: &Client, n_server: usize, n_client: usize) {
    client.start(m).unwrap();
    m.run_loop();
    assert_eq!((m.n_server, m.n_client), (n_server, n_client));
}

#[test]
fn basic() {
    let server = |m: &mut State, client: &Client, count| match count {
        1 | 4 => {
            let request = m.receive(client, true, true);
            verify_request(&request, DHCP_DISCOVER);
            m.reply(client, true, &request, DHCP_OFFER);
        }
        2 | 5 => {
            let request = m.receive(client, true, true);
            verify_requesting(&request);
            m.reply(client, true, &request, DHCP_ACK);
        }
        3 => {
            // The client has started again and has another transaction ID.
            let request = m.receive(client, true, false);
            verify_basic_options(&request, DHCP_DECLINE);
            verify_server_address(&request);
            verify_client_address(&request, false);
        }
        6 | 7 => {
            // Renewing.
            let request = m.receive(client, false, true);
            verify_request(&request, DHCP_REQUEST);
            verify_client_address(&request, true);
            m.reply(client, false, &request, DHCP_ACK);
        }
        8 => {
            // Rebinding.
            let request = m.receive(client, true, true);
            verify_request(&request, DHCP_REQUEST);
            verify_client_address(&request, true);
            m.reply(client, true, &request, DHCP_ACK);
        }
        9 => {
            // The client has been stopped and has no transaction ID.
            let request = m.receive(client, false, false);
            verify_basic_options(&request, DHCP_RELEASE);
            verify_server_address(&request);
            verify_client_address(&request, true);
            m.exit = true;
        }
        _ => unreachable!(),
    };
    let callback = |m: &mut State, client: &Client, count, event| {
        use DhcpClientEvent::*;
        let expected = [
            Selecting, IpAcquire, Expired, Selecting, IpAcquire, Renew, Renew, Renew, Stop,
        ];
        assert_eq!(event, expected[count - 1]);
        verify_reply(
            client,
            if event == Selecting {
                DhcpState::Selecting
            } else {
                DhcpState::Bound
            },
        );
        match count {
            2 => client.send_decline(m).unwrap(),
            // It would start again after a while only.
            3 => m.defer(client, |m, client| m.fire(&client.timeout_resend)),
            5 => client.send_renew(m).unwrap(),
            6 => m.fire(&client.timeout_t1),
            7 => m.fire(&client.timeout_t2),
            8 => client.stop(m),
            _ => {}
        }
    };
    let (mut m, client) = setup(server, callback);
    client.set_send_release(true);
    run(&mut m, &client, 9, 9);
}

#[test]
fn anonymize() {
    let server = |m: &mut State, client: &Client, count| {
        let request = m.receive(client, true, true);
        if count == 1 {
            verify_anonymized_request(&request, DHCP_DISCOVER);
            m.reply(client, true, &request, DHCP_OFFER);
        } else {
            verify_anonymized_request(&request, DHCP_REQUEST);
            verify_server_address(&request);
            m.reply(client, true, &request, DHCP_ACK);
        }
    };
    let callback = |m: &mut State, client: &Client, count, event| {
        if count == 1 {
            assert_eq!(event, DhcpClientEvent::Selecting);
            verify_reply(client, DhcpState::Selecting);
        } else {
            assert_eq!(event, DhcpClientEvent::IpAcquire);
            verify_reply(client, DhcpState::Bound);
            m.exit = true;
        }
    };
    let (mut m, client) = setup(server, callback);
    client.set_anonymize(true).unwrap();
    run(&mut m, &client, 2, 2);
}

/// A callback that expects nothing but a lease.
fn acquired(m: &mut State, client: &Client, _count: usize, event: DhcpClientEvent) {
    assert_eq!(event, DhcpClientEvent::IpAcquire);
    verify_reply(client, DhcpState::Bound);
    m.exit = true;
}

#[test]
fn rapid_commit() {
    let server = |m: &mut State, client: &Client, _| {
        let request = m.receive(client, true, true);
        verify_request(&request, DHCP_DISCOVER);
        assert!(request.has_option(SD_DHCP_OPTION_RAPID_COMMIT));
        let mut reply = create_reply(client, &request, DHCP_ACK);
        reply
            .append_option_flag(SD_DHCP_OPTION_RAPID_COMMIT)
            .unwrap();
        m.send(true, &reply);
    };
    let (mut m, client) = setup(server, acquired);
    client.set_rapid_commit(true);
    run(&mut m, &client, 1, 1);
}

#[test]
fn init_reboot() {
    let server = |m: &mut State, client: &Client, _| {
        let request = m.receive(client, true, true);
        verify_request(&request, DHCP_REQUEST);
        verify_client_address(&request, false);
        m.reply(client, true, &request, DHCP_ACK);
    };
    let (mut m, client) = setup(server, acquired);
    client.set_request_address(Some(CLIENT_ADDRESS)).unwrap();
    run(&mut m, &client, 1, 1);
}

#[test]
fn bootp() {
    let server = |m: &mut State, client: &Client, _| {
        let request = m.receive(client, true, true);
        verify_header(&request);
        assert!(request.options.is_empty());
        m.reply(client, true, &request, DHCP_ACK);
    };
    let (mut m, client) = setup(server, acquired);
    client.set_bootp(true).unwrap();
    run(&mut m, &client, 1, 1);
}

/// The server prefers that hosts have no IPv4.
fn ipv6_only_server(m: &mut State, client: &Client, _count: usize) {
    let request = m.receive(client, true, true);
    let mut reply = if request.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE) == Ok(DHCP_REQUEST) {
        if request.has_option(SD_DHCP_OPTION_SERVER_IDENTIFIER) {
            verify_requesting(&request);
        } else {
            verify_request(&request, DHCP_REQUEST);
            verify_client_address(&request, false);
        }
        create_reply(client, &request, DHCP_ACK)
    } else {
        verify_request(&request, DHCP_DISCOVER);
        if request.has_option(SD_DHCP_OPTION_RAPID_COMMIT) {
            let mut reply = create_reply(client, &request, DHCP_ACK);
            reply
                .append_option_flag(SD_DHCP_OPTION_RAPID_COMMIT)
                .unwrap();
            reply
        } else {
            create_reply(client, &request, DHCP_OFFER)
        }
    };
    reply
        .append_option_sec(SD_DHCP_OPTION_IPV6_ONLY_PREFERRED, 10 * USEC_PER_SEC)
        .unwrap();
    m.send(true, &reply);
}

fn setup_ipv6_only(
    callback: impl Fn(&mut State, &Client, usize, DhcpClientEvent) + 'static,
) -> (State, Client) {
    let (m, client) = setup(ipv6_only_server, callback);
    client
        .set_request_option(SD_DHCP_OPTION_IPV6_ONLY_PREFERRED)
        .unwrap();
    (m, client)
}

/// Calls the function for the offer, after which the client has to stop.
fn stops_after_offer(
    f: impl Fn(&mut State, &Client) + 'static,
) -> impl Fn(&mut State, &Client, usize, DhcpClientEvent) + 'static {
    move |m, client, count, event| {
        if count == 1 {
            assert_eq!(event, DhcpClientEvent::Selecting);
            verify_reply(client, DhcpState::Selecting);
            f(m, client);
        } else {
            assert_eq!(event, DhcpClientEvent::Stop);
            verify_reply(client, DhcpState::Requesting);
            m.exit = true;
        }
    }
}

#[test]
fn ipv6_only_before_discover() {
    let (mut m, client) = setup_ipv6_only(stops_after_offer(|_, _| {}));
    client.set_ipv6_connectivity(&mut m, true);
    run(&mut m, &client, 1, 2);
}

#[test]
fn ipv6_only_after_offer() {
    let (mut m, client) = setup_ipv6_only(stops_after_offer(|m, client| {
        client.set_ipv6_connectivity(m, true)
    }));
    run(&mut m, &client, 1, 2);
}

#[test]
fn ipv6_only_before_request() {
    let connect = |m: &mut State, client: &Client| {
        assert_eq!(client.get_state(), DhcpState::Requesting);
        assert_eq!(client.request_attempt.get(), 0);
        client.set_ipv6_connectivity(m, true);
        assert_eq!(client.get_state(), DhcpState::Stopped);
    };
    let (mut m, client) =
        setup_ipv6_only(stops_after_offer(move |m, client| m.defer(client, connect)));
    run(&mut m, &client, 1, 2);
}

#[test]
fn ipv6_only_before_ack() {
    let after_each_event = |m: &mut State, client: &Client| {
        if client.is_waiting_for_ipv6_connectivity() {
            m.fire(&client.timeout_resend);
        } else if client.get_state() == DhcpState::Requesting {
            assert_eq!(client.request_attempt.get(), 1);
            // The request is sent already, so the client goes on.
            client.set_ipv6_connectivity(m, true);
            assert_eq!(client.get_state(), DhcpState::Requesting);
        } else if client.get_state() == DhcpState::Bound {
            client.stop(m);
        }
    };
    let callback = |m: &mut State, client: &Client, count, event| match count {
        1 => {
            assert_eq!(event, DhcpClientEvent::Selecting);
            verify_reply(client, DhcpState::Selecting);
        }
        2 => {
            assert_eq!(event, DhcpClientEvent::IpAcquire);
            verify_reply(client, DhcpState::Bound);
        }
        _ => {
            assert_eq!(event, DhcpClientEvent::Stop);
            verify_reply(client, DhcpState::Bound);
            m.exit = true;
        }
    };
    let (mut m, client) = setup_ipv6_only(callback);
    let c = client.clone();
    let handler: sd_event::Handler<State> = Rc::new(move |m, _, _| {
        after_each_event(m, &c);
        Ok(())
    });
    m.event.add_post(handler).unwrap();
    run(&mut m, &client, 2, 3);
}

#[test]
fn ipv6_only_after_ack() {
    let callback = |m: &mut State, client: &Client, count, event| {
        if count == 1 {
            assert_eq!(event, DhcpClientEvent::Selecting);
            verify_reply(client, DhcpState::Selecting);
            m.defer(client, |m, client| {
                assert_eq!(client.get_state(), DhcpState::Requesting);
                m.fire(&client.timeout_resend);
            });
        } else {
            assert_eq!(event, DhcpClientEvent::IpAcquire);
            verify_reply(client, DhcpState::Bound);
            client.set_ipv6_connectivity(m, true);
            assert_eq!(client.get_state(), DhcpState::Bound);
            m.exit = true;
        }
    };
    let (mut m, client) = setup_ipv6_only(callback);
    run(&mut m, &client, 2, 2);
}

#[test]
fn ipv6_only_init_reboot() {
    let (mut m, client) = setup_ipv6_only(acquired);
    client.set_request_address(Some(CLIENT_ADDRESS)).unwrap();
    client.set_ipv6_connectivity(&mut m, true);
    run(&mut m, &client, 1, 1);
}

#[test]
fn ipv6_only_rapid_commit() {
    let (mut m, client) = setup_ipv6_only(acquired);
    client.set_rapid_commit(true);
    client.set_ipv6_connectivity(&mut m, true);
    run(&mut m, &client, 1, 1);
}

/// Ignores the DHCPDISCOVER unless it is in `answered`, and lets the client send the next one at once.
fn lazy_server(answered: &'static [usize]) -> impl Fn(&mut State, &Client, usize) {
    move |m, client, count| {
        let request = m.receive(client, true, true);
        if request.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE) == Ok(DHCP_REQUEST) {
            verify_requesting(&request);
            m.reply(client, true, &request, DHCP_ACK);
            return;
        }
        verify_request(&request, DHCP_DISCOVER);
        if answered.contains(&count) {
            m.reply(client, true, &request, DHCP_OFFER);
        } else {
            m.fire(&client.timeout_resend);
        }
    }
}

#[test]
fn discover_attempt_without_reply() {
    let callback = |m: &mut State, client: &Client, count, event| {
        assert_eq!(client.get_state(), DhcpState::Selecting);
        if count <= 3 {
            assert_eq!(event, DhcpClientEvent::TransientFailure);
            assert_eq!(client.discover_attempt.get(), count as u64 + 2);
        } else {
            assert_eq!(event, DhcpClientEvent::Error(Errno::ETIMEDOUT));
            assert_eq!(client.discover_attempt.get(), 5);
            m.exit = true;
        }
    };
    let (mut m, client) = setup(lazy_server(&[]), callback);
    client.set_max_attempts(5).unwrap();
    run(&mut m, &client, 5, 4);
}

#[test]
fn discover_attempt_is_reset_when_bound() {
    let callback = |m: &mut State, client: &Client, count, event| {
        use DhcpClientEvent::*;
        let (expected, attempt) = match count {
            1..=3 => (TransientFailure, count + 2),
            4 | 10 => (Selecting, 5),
            5 | 11 => (IpAcquire, 0),
            6 => (Expired, 0),
            7..=9 => (TransientFailure, count - 4),
            _ => (Stop, 0),
        };
        assert_eq!(event, expected);
        assert_eq!(client.discover_attempt.get(), attempt as u64);
        match event {
            TransientFailure => assert_eq!(client.get_state(), DhcpState::Selecting),
            Selecting => verify_reply(client, DhcpState::Selecting),
            _ => verify_reply(client, DhcpState::Bound),
        }
        match count {
            5 => m.fire(&client.timeout_expire),
            11 => client.stop(m),
            12 => m.exit = true,
            _ => {}
        }
    };
    let (mut m, client) = setup(lazy_server(&[5, 11]), callback);
    client.set_max_attempts(5).unwrap();
    run(&mut m, &client, 12, 12);
}

#[test]
fn nak_restarts() {
    let server = |m: &mut State, client: &Client, count| {
        let request = m.receive(client, true, true);
        match count {
            // On reboot the client starts again without a delay.
            1 => {
                verify_client_address(&request, false);
                m.reply(client, true, &request, DHCP_NAK);
            }
            2 => {
                assert_eq!(
                    request.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE),
                    Ok(DHCP_DISCOVER)
                );
                m.reply(client, true, &request, DHCP_OFFER);
            }
            _ => {
                // From another server: ignored.
                let mut nak = create_reply(client, &request, DHCP_NAK);
                nak.remove_option(SD_DHCP_OPTION_SERVER_IDENTIFIER);
                m.send(true, &nak);
                nak.append_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER, BROADCAST)
                    .unwrap();
                m.send(true, &nak);
                m.reply(client, true, &request, DHCP_ACK);
            }
        }
    };
    let callback =
        |m: &mut State, _: &Client, _, event| m.exit = event == DhcpClientEvent::IpAcquire;
    let (mut m, client) = setup(server, callback);
    client.set_request_address(Some(CLIENT_ADDRESS)).unwrap();
    run(&mut m, &client, 3, 2);
}

#[test]
fn setters() {
    let (mut m, client) = setup(|_, _, _| {}, |_, _, _, _| {});
    let (einval, ebusy) = (Err(Errno::EINVAL), Err(Errno::EBUSY));
    assert_eq!(client.set_request_option(SD_DHCP_OPTION_OVERLOAD), einval);
    assert_eq!(client.set_request_option(SD_DHCP_OPTION_END), einval);
    assert_eq!(client.set_ifindex(0), einval);
    assert_eq!(client.set_hostname(Some("~host")), einval);
    assert_eq!(client.set_mud_url("foo"), einval);
    assert_eq!(client.set_user_class(&[""]), einval);
    assert_eq!(client.set_user_class(&["x".repeat(256)]), einval);
    assert_eq!(client.set_mtu(67), Err(Errno::ERANGE));
    assert_eq!(client.set_fallback_lease_lifetime(0), einval);
    assert_eq!(client.attach_event(0), ebusy);

    assert_eq!(client.set_mac(&[1; 5], None, libc::ARPHRD_ETHER), einval);
    assert_eq!(
        client.set_mac(&[1; 6], None, libc::ARPHRD_INFINIBAND),
        einval
    );
    assert_eq!(client.set_mac(&[1; 6], None, libc::ARPHRD_TUNNEL), einval);
    client
        .set_mac(&[1; 20], None, libc::ARPHRD_INFINIBAND)
        .unwrap();
    assert_eq!(client.bcast_addr.borrow().bytes().len(), 20);
    assert_eq!(
        client.set_mac(&[1; 6], Some(&[1; 5]), libc::ARPHRD_ETHER),
        einval
    );
    assert_eq!(client.set_mac(&[1; 5], None, libc::ARPHRD_NONE), einval);
    client
        .set_mac(&[], Some(&[1; 6]), libc::ARPHRD_NONE)
        .unwrap();
    assert_eq!(client.hw_addr.borrow().bytes(), [0; 6]);
    assert_eq!(client.bcast_addr.borrow().bytes(), [0xff; 6]);
    assert_eq!(client.arp_type.get(), libc::ARPHRD_ETHER);

    client
        .set_iaid_duid_raw(Some(0x01020304), 3, b"hoge")
        .unwrap();
    assert_eq!(
        client.get_client_id().unwrap().get_raw(),
        Ok(&b"\xff\x01\x02\x03\x04\0\x03hoge"[..])
    );
    client.set_mac(b"ABC123", None, libc::ARPHRD_ETHER).unwrap();
    client.set_iaid_duid_ll(None).unwrap();
    let expected = b"\xff\x8d\xde\x4b\xa8\0\x03\0\x01ABC123";
    let mut iaid = 0x8dde4ba8u32.to_le_bytes().to_vec();
    iaid.extend(&expected[5..]);
    assert_eq!(client.get_client_id().unwrap().get().unwrap().1, iaid);

    client.start(&mut m).unwrap();
    assert_eq!(client.set_ifindex(1), ebusy);
    assert_eq!(client.set_hostname(None), ebusy);
    assert_eq!(client.detach_event(), ebusy);
    client.free(&mut m);
    assert!(!client.is_running());
    client.detach_event().unwrap();
    assert_eq!(client.start(&mut m), einval);
}

/// Real root in a virtual machine. Anywhere else a test must not open sockets of the kernel that can make it load modules, which
/// also happens from within the namespaces of a user.
fn may_change_kernel() -> bool {
    nix::unistd::geteuid().is_root()
        && running_in_userns() == Ok(false)
        && detect_vm().is_ok_and(|v| v != Virtualization::None)
}

/// With the sockets that the client opens itself, on the loopback interface, which has to be up.
#[test]
fn real_sockets() {
    if !may_change_kernel() {
        eprintln!("not root in a virtual machine, skipping");
        return;
    }
    const SERVER: Ipv4Addr = Ipv4Addr::LOCALHOST;
    const CLIENT: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
    const LOOPBACK_IFINDEX: i32 = 1;
    let flags = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;

    // The packet socket sees everything, the other one is for replies to a client that has an address.
    let server_fd = socket(libc::AF_PACKET, flags, 0).unwrap();
    bind(
        server_fd.as_fd(),
        &sockaddr_ll(ETH_P_IP, LOOPBACK_IFINDEX, 0, &[]),
    )
    .unwrap();
    let udp = socket(libc::AF_INET, flags, 0).unwrap();
    bind(
        udp.as_fd(),
        &Sockaddr::from_in_addr(SERVER.into(), SERVER_PORT),
    )
    .unwrap();

    let server = move |m: &mut State, client: &Client, _| {
        let mut buf = vec![0; next_datagram_size_fd(m.server_fd.as_fd()).unwrap()];
        nix::unistd::read(&m.server_fd, &mut buf).unwrap();
        // Our own packets come back as well. Those of UDP sockets have no checksum here.
        let Ok(payload) = udp_packet_verify(&buf, SERVER_PORT, false) else {
            return;
        };
        let request =
            DhcpMessage::parse(payload, BOOTREQUEST, None, libc::ARPHRD_ETHER, None).unwrap();
        let message_type = match request.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE).unwrap() {
            DHCP_DISCOVER => DHCP_OFFER,
            DHCP_REQUEST => DHCP_ACK,
            t => {
                assert_eq!((t, request.header.ciaddr), (DHCP_RELEASE, CLIENT));
                m.exit = true;
                return;
            }
        };
        let mut reply = create_reply(client, &request, message_type);
        reply.header.yiaddr = CLIENT;
        reply.remove_option(SD_DHCP_OPTION_SERVER_IDENTIFIER);
        reply
            .append_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER, SERVER)
            .unwrap();
        if client.get_state() == DhcpState::Renewing {
            reply
                .send_udp(udp.as_fd(), SERVER, CLIENT, CLIENT_PORT)
                .unwrap();
            return;
        }
        let broadcast = HwAddrData::new(&[0xff; 6]).unwrap();
        let destination = Ipv4Addr::BROADCAST;
        let fd = m.server_fd.as_fd();
        reply
            .send_raw(
                fd,
                LOOPBACK_IFINDEX,
                SERVER,
                SERVER_PORT,
                &broadcast,
                destination,
                CLIENT_PORT,
                -1,
            )
            .unwrap();
    };
    let callback = |m: &mut State, client: &Client, count, event| {
        use DhcpClientEvent::*;
        assert_eq!(event, [Selecting, IpAcquire, Renew, Renew, Stop][count - 1]);
        let lease = client.get_lease().unwrap();
        assert_eq!(lease.get_address(), Ok(CLIENT));
        let age = m
            .event
            .now(libc::CLOCK_BOOTTIME)
            .abs_diff(lease.get_timestamp(libc::CLOCK_BOOTTIME).unwrap());
        assert!(age < USEC_PER_SEC);
        match count {
            2 => client.send_renew(m).unwrap(),
            3 => m.fire(&client.timeout_t2),
            4 => client.stop(m),
            _ => {}
        }
    };
    let (mut m, client) = setup_with(server_fd, server, callback);
    client.set_ifindex(LOOPBACK_IFINDEX).unwrap();
    client.set_send_release(true);
    client.start(&mut m).unwrap();
    m.run_loop();
    assert_eq!(m.n_client, 5);
}

/// A client without a loop that waits for offers.
fn selecting() -> Client {
    let client = DhcpClient::new();
    client.set_ifindex(42).unwrap();
    client.set_mac(HW_ADDR, None, libc::ARPHRD_ETHER).unwrap();
    client.xid.set(2);
    client.state.set(DhcpState::Selecting);
    client
}

fn offer() -> DhcpMessage {
    let mut m = DhcpMessage::new();
    m.init_header(
        BOOTREPLY,
        2,
        libc::ARPHRD_ETHER,
        Some(&HwAddrData::new(HW_ADDR).unwrap()),
    )
    .unwrap();
    m.header.yiaddr = CLIENT_ADDRESS;
    m.append_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE, DHCP_OFFER)
        .unwrap();
    m.append_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER, SERVER_ADDRESS)
        .unwrap();
    m
}

#[test]
fn lease() {
    let client = selecting();
    let parse = |m: &DhcpMessage| match dhcp_client_parse_message(&client, &m.build().unwrap()) {
        Ok(DhcpReply::Offer(lease)) => Ok(lease),
        Ok(r) => panic!("{r:?}"),
        Err(e) => Err(e),
    };

    let mut m = offer();
    assert_eq!(parse(&m).err(), Some(Errno::ENODATA), "no lifetime");
    m.append_option_be32(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME, 0)
        .unwrap();
    assert_eq!(parse(&m).err(), Some(Errno::EBADMSG));
    client
        .set_fallback_lease_lifetime(USEC_PER_SEC)
        .unwrap_err();
    client.fallback_lease_lifetime.set(100 * USEC_PER_SEC);
    assert_eq!(parse(&m).unwrap().get_lifetime(), Ok(100 * USEC_PER_SEC));

    m.remove_option(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME);
    m.append_option_be32(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME, 8)
        .unwrap();
    let mut lease = parse(&m).unwrap();
    assert_eq!(lease.get_lifetime(), Ok(30 * USEC_PER_SEC));
    assert_eq!(lease.get_t1(), Ok(15 * USEC_PER_SEC));
    assert_eq!(lease.get_t2(), Ok(26_250_000));
    // 198.0.0.0 and above is of class C.
    assert_eq!(lease.get_prefix(), Ok((PREFIX, 24)));
    let enodata = Some(Errno::ENODATA);
    assert_eq!(lease.get_timestamp(libc::CLOCK_BOOTTIME).err(), enodata);
    assert_eq!(lease.get_broadcast().err(), enodata);
    assert_eq!(lease.get_router().err(), enodata);
    assert_eq!(lease.get_dns().err(), enodata);
    assert_eq!(lease.get_mtu().err(), enodata);
    assert_eq!(lease.get_6rd().err(), enodata);
    assert_eq!(lease.get_hostname().err(), enodata);
    assert_eq!(lease.get_search_domains().err(), enodata);
    lease.set_timestamp(TripleTimestamp {
        realtime: 1,
        monotonic: 2,
        boottime: 3,
    });
    assert_eq!(
        lease.get_lifetime_timestamp(libc::CLOCK_MONOTONIC),
        Ok(30 * USEC_PER_SEC + 2)
    );
    assert_eq!(
        lease.get_lifetime_timestamp(libc::CLOCK_PROCESS_CPUTIME_ID),
        Err(Errno::EOPNOTSUPP)
    );

    m.remove_option(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME);
    m.append_option_be32(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME, u32::MAX)
        .unwrap();
    let route = DhcpRoute {
        dst_addr: Ipv4Addr::new(10, 0, 0, 0),
        gw_addr: SERVER_ADDRESS,
        dst_prefixlen: 8,
    };
    let sixrd = Dhcp6rd {
        ipv4masklen: 8,
        prefixlen: 32,
        prefix: "2001:db8::".parse().unwrap(),
        br_addresses: vec![SERVER_ADDRESS],
    };
    m.append_option_addresses(SD_DHCP_OPTION_ROUTER, &[SERVER_ADDRESS])
        .unwrap();
    m.append_option_addresses(
        SD_DHCP_OPTION_DOMAIN_NAME_SERVER,
        &[SERVER_ADDRESS, BROADCAST],
    )
    .unwrap();
    m.append_option_addresses(SD_DHCP_OPTION_SIP_SERVER, &[SERVER_ADDRESS])
        .unwrap();
    m.append_option_routes(SD_DHCP_OPTION_STATIC_ROUTE, &[route])
        .unwrap();
    m.append_option_routes(
        SD_DHCP_OPTION_PRIVATE_CLASSLESS_STATIC_ROUTE,
        &[route, route],
    )
    .unwrap();
    m.append_option_6rd(&sixrd).unwrap();
    m.append_option_string(SD_DHCP_OPTION_DOMAIN_NAME, "example.com")
        .unwrap();
    m.append_option_string(SD_DHCP_OPTION_HOST_NAME, "localhost")
        .unwrap();
    m.append_option_string(
        SD_DHCP_OPTION_DHCP_CAPTIVE_PORTAL,
        "https://example.com/ <a>",
    )
    .unwrap();
    m.append_option_string(SD_DHCP_OPTION_TZDB_TIMEZONE, "Not/There")
        .unwrap();
    m.append_option_u16(SD_DHCP_OPTION_MTU_INTERFACE, 575)
        .unwrap();
    m.append_option(SD_DHCP_OPTION_DOMAIN_SEARCH, b"\x03foo\0\x03bar\0")
        .unwrap();
    m.append_option_be32(SD_DHCP_OPTION_IPV6_ONLY_PREFERRED, 300)
        .unwrap();
    let lease = parse(&m).unwrap();
    assert_eq!(lease.get_lifetime(), Ok(USEC_INFINITY));
    assert_eq!(lease.get_t1().err(), enodata);
    assert_eq!(lease.get_router().unwrap(), [SERVER_ADDRESS]);
    assert_eq!(lease.get_dns().unwrap(), [SERVER_ADDRESS, BROADCAST]);
    assert_eq!(lease.get_ntp().err(), enodata);
    assert_eq!(lease.get_sip().unwrap(), [SERVER_ADDRESS]);
    assert_eq!(lease.get_servers(DhcpLeaseServerType::Lpr).err(), enodata);
    assert_eq!(lease.get_static_routes().unwrap(), [route]);
    assert_eq!(lease.get_classless_routes().unwrap(), [route, route]);
    assert!(lease.has_6rd());
    assert_eq!(lease.get_6rd().unwrap(), &sixrd);
    assert_eq!(lease.get_domainname().unwrap(), "example.com");
    assert_eq!(lease.get_search_domains().unwrap(), ["foo", "bar"]);
    // These are not valid.
    assert_eq!(lease.get_hostname().err(), enodata);
    assert_eq!(lease.get_captive_portal().err(), enodata);
    assert_eq!(lease.get_timezone().err(), enodata);
    assert_eq!(lease.get_mtu().err(), enodata);
    assert_eq!(lease.ipv6_only_preferred_usec, 0, "was not requested");

    client
        .req_opts
        .borrow_mut()
        .insert(SD_DHCP_OPTION_IPV6_ONLY_PREFERRED);
    assert_eq!(
        parse(&m).unwrap().ipv6_only_preferred_usec,
        300 * USEC_PER_SEC
    );
    m.header.yiaddr = Ipv4Addr::UNSPECIFIED;
    assert_eq!(parse(&m).err(), Some(Errno::EBADMSG));
}

/// As upstream's fuzz-dhcp-client.c.
#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_dhcp_client() {
    sd_basic::log::fuzz_setup_logging();
    let mut n_leases = 0;
    Target::new("fuzz-dhcp-client").run(|data| {
        let client = selecting();
        let lease = match dhcp_client_parse_message(&client, data) {
            Ok(DhcpReply::Offer(lease) | DhcpReply::Ack(lease)) => lease,
            _ => return,
        };
        n_leases += 1;
        // What is in the header behind the address of the client is not in JSON.
        let from_json = DhcpMessage::parse_json(&lease.message.build_json()).unwrap();
        assert_eq!(from_json.options.build(), lease.message.options.build());
        let _ = crate::dhcp_message_dump::dump_to_string(&lease.message, &[]);
        let built = match lease.message.build() {
            Ok(built) => built,
            Err(e) => {
                assert_eq!(e, Errno::E2BIG);
                return;
            }
        };
        let again = match dhcp_client_parse_message(&client, &built).unwrap() {
            DhcpReply::Offer(lease) | DhcpReply::Ack(lease) => lease,
            DhcpReply::Nak => unreachable!(),
        };
        assert_eq!(again.message.build().unwrap(), built);
    });
    assert!(n_leases > 0);
}
