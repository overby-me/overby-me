use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr};
use std::os::fd::AsFd;

use sd_basic::Errno;
use sd_basic::ether_addr_util::HwAddrData;
use sd_basic::random_util::random_u32;
use sd_basic::socket_util::{recvmsg_safe, socketpair};
use sd_basic::time::{USEC_INFINITY, USEC_PER_DAY, USEC_PER_SEC, Usec};

use crate::dhcp_message::{Dhcp6rd, DhcpMessage};
use crate::dhcp_message_dump::dump_to_string;
use crate::dhcp_protocol::*;
use crate::dhcp_route::DhcpRoute;
use crate::ip_util::udp_packet_verify;
use crate::sd_dhcp_client_id::DhcpClientId;
use crate::sd_dns_resolver::{DnsAlpnFlags, DnsResolver};
use crate::tlv_util::{Tlv, TlvFlags};

const ARPHRD_ETHER: u16 = libc::ARPHRD_ETHER;

const ADDR: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 42);
const NTP: [Ipv4Addr; 4] = [
    Ipv4Addr::new(192, 0, 2, 1),
    Ipv4Addr::new(192, 0, 2, 2),
    Ipv4Addr::new(192, 0, 2, 3),
    Ipv4Addr::new(192, 0, 2, 4),
];
const SIP: [Ipv4Addr; 4] = [
    Ipv4Addr::new(192, 0, 2, 17),
    Ipv4Addr::new(192, 0, 2, 18),
    Ipv4Addr::new(192, 0, 2, 19),
    Ipv4Addr::new(192, 0, 2, 20),
];
const ROUTES: [DhcpRoute; 3] = [
    DhcpRoute {
        dst_addr: Ipv4Addr::new(10, 0, 0, 0),
        gw_addr: Ipv4Addr::new(192, 0, 2, 33),
        dst_prefixlen: 8,
    },
    DhcpRoute {
        dst_addr: Ipv4Addr::new(172, 16, 0, 0),
        gw_addr: Ipv4Addr::new(192, 0, 2, 34),
        dst_prefixlen: 16,
    },
    DhcpRoute {
        dst_addr: Ipv4Addr::new(192, 168, 0, 0),
        gw_addr: Ipv4Addr::new(192, 0, 2, 35),
        dst_prefixlen: 24,
    },
];
const ROUTE_OPTIONS: [u8; 3] = [
    SD_DHCP_OPTION_STATIC_ROUTE,
    SD_DHCP_OPTION_CLASSLESS_STATIC_ROUTE,
    SD_DHCP_OPTION_PRIVATE_CLASSLESS_STATIC_ROUTE,
];
const LEASE_TIME: Usec = USEC_PER_DAY;
const HOSTNAME: &str = "test-node.example.com";
const VENDOR_CLASS: &str = "hogehoge";
const ROOT_PATH: [&str; 2] = ["/path/to/root", "/hogehoge/foofoo"];
const USER_CLASS: [&str; 6] = ["hoge", "foo", "bar", "aaa", "bbb", "ccc"];

fn hw_addr() -> HwAddrData {
    HwAddrData::new(b"ABC123").unwrap()
}

fn sixrd() -> Dhcp6rd {
    Dhcp6rd {
        ipv4masklen: 24,
        prefixlen: 64,
        prefix: "2001:db8::".parse().unwrap(),
        br_addresses: vec![
            Ipv4Addr::new(192, 0, 2, 49),
            Ipv4Addr::new(192, 0, 2, 50),
            Ipv4Addr::new(192, 0, 2, 51),
        ],
    }
}

fn client_id() -> DhcpClientId {
    let mut id = DhcpClientId::default();
    id.set_raw(&[1, 3, 3, 3, 3, 3, 3]).unwrap();
    id
}

fn prl() -> BTreeSet<u8> {
    (SD_DHCP_OPTION_PRIVATE_BASE..=SD_DHCP_OPTION_PRIVATE_LAST).collect()
}

fn vendor() -> Tlv {
    let mut vendor = Tlv::new(TlvFlags::DHCP4_SUBOPTION);
    for i in 0..3 {
        vendor.append(i + 1, &[42 + i as u8; 255]).unwrap();
    }
    vendor
}

fn verify(m: &mut DhcpMessage, xid: u32) {
    assert_eq!(m.header.xid, xid);
    assert!(!m.has_broadcast_flag());
    m.set_broadcast_flag(true);
    assert!(m.has_broadcast_flag());
    m.set_broadcast_flag(false);
    assert!(!m.has_broadcast_flag());
    assert_eq!(m.get_hw_addr().unwrap(), hw_addr());

    assert_eq!(
        m.get_option_string(SD_DHCP_OPTION_ROOT_PATH).unwrap(),
        ROOT_PATH.concat()
    );

    assert!(m.has_option(SD_DHCP_OPTION_RAPID_COMMIT));
    m.get_option_flag(SD_DHCP_OPTION_RAPID_COMMIT).unwrap();
    assert_eq!(
        m.get_option_u8(SD_DHCP_OPTION_RAPID_COMMIT),
        Err(Errno::ENODATA)
    );

    assert_eq!(
        m.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE),
        Ok(DHCP_DISCOVER)
    );
    assert_eq!(
        m.get_option_u16(SD_DHCP_OPTION_MAXIMUM_MESSAGE_SIZE),
        Ok(512)
    );

    assert_eq!(
        m.get_option_sec(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME, false),
        Ok(LEASE_TIME)
    );
    assert_eq!(
        m.get_option_sec(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME, true),
        Ok(LEASE_TIME)
    );
    let max = Usec::from(u32::MAX) * USEC_PER_SEC;
    assert_eq!(
        m.get_option_sec(SD_DHCP_OPTION_RENEWAL_TIME, false),
        Ok(max)
    );
    assert_eq!(
        m.get_option_sec(SD_DHCP_OPTION_RENEWAL_TIME, true),
        Ok(USEC_INFINITY)
    );

    assert_eq!(
        m.get_option_be32(SD_DHCP_OPTION_REQUESTED_IP_ADDRESS),
        Ok(ADDR.into())
    );
    assert_eq!(
        m.get_option_address(SD_DHCP_OPTION_REQUESTED_IP_ADDRESS),
        Ok(ADDR)
    );

    assert_eq!(
        m.get_option_be32(SD_DHCP_OPTION_NTP_SERVER),
        Ok(NTP[0].into())
    );
    assert_eq!(m.get_option_address(SD_DHCP_OPTION_NTP_SERVER), Ok(NTP[0]));
    assert_eq!(
        m.get_option_addresses(SD_DHCP_OPTION_NTP_SERVER).unwrap(),
        NTP
    );
    assert_eq!(
        m.get_option_be32(SD_DHCP_OPTION_SIP_SERVER),
        Err(Errno::ENODATA)
    );
    assert_eq!(
        m.get_option_address(SD_DHCP_OPTION_SIP_SERVER),
        Err(Errno::ENODATA)
    );
    assert_eq!(
        m.get_option_addresses(SD_DHCP_OPTION_SIP_SERVER).unwrap(),
        SIP
    );

    assert_eq!(
        m.get_option_string(SD_DHCP_OPTION_VENDOR_CLASS_IDENTIFIER)
            .unwrap(),
        VENDOR_CLASS
    );
    for code in ROUTE_OPTIONS {
        assert_eq!(m.get_option_routes(code).unwrap(), ROUTES);
    }
    assert_eq!(m.get_option_6rd().unwrap(), sixrd());
    assert_eq!(m.get_option_client_id().unwrap(), client_id());
    assert_eq!(m.get_option_parameter_request_list().unwrap(), prl());
    assert_eq!(m.get_option_hostname().unwrap(), HOSTNAME);

    let tlv = m
        .get_option_sub_tlv(
            SD_DHCP_OPTION_VENDOR_SPECIFIC_INFORMATION,
            TlvFlags::DHCP4_SUBOPTION,
        )
        .unwrap();
    assert_eq!(tlv.build().unwrap(), vendor().build().unwrap());

    let user_class = m
        .get_option_length_prefixed_data(SD_DHCP_OPTION_USER_CLASS, 1)
        .unwrap();
    assert_eq!(user_class, USER_CLASS.map(str::as_bytes));
}

/// What `send` writes into a socket.
fn receive(send: impl FnOnce(std::os::fd::BorrowedFd<'_>)) -> Vec<u8> {
    let flags = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    let (a, b) = socketpair(libc::AF_UNIX, flags, 0).unwrap();
    send(a.as_fd());
    let mut buf = vec![0; 65536];
    let n = recvmsg_safe(b.as_fd(), &mut buf, 0, libc::MSG_DONTWAIT)
        .unwrap()
        .size;
    buf.truncate(n);
    buf
}

#[test]
fn message() {
    let mut m = DhcpMessage::new();
    let xid = random_u32();
    m.init_header(BOOTREQUEST, xid, ARPHRD_ETHER, Some(&hw_addr()))
        .unwrap();

    let eexist = Err(Errno::EEXIST);
    assert_eq!(m.append_option(SD_DHCP_OPTION_PAD, &[]), Err(Errno::EINVAL));
    assert_eq!(m.append_option(SD_DHCP_OPTION_END, &[]), Err(Errno::EINVAL));

    for s in ROOT_PATH {
        m.append_option(SD_DHCP_OPTION_ROOT_PATH, s.as_bytes())
            .unwrap();
    }

    assert_eq!(
        m.get_option_flag(SD_DHCP_OPTION_RAPID_COMMIT),
        Err(Errno::ENODATA)
    );
    m.append_option_flag(SD_DHCP_OPTION_RAPID_COMMIT).unwrap();
    assert_eq!(m.append_option_flag(SD_DHCP_OPTION_RAPID_COMMIT), eexist);

    assert_eq!(
        m.get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE),
        Err(Errno::ENODATA)
    );
    m.append_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE, DHCP_DISCOVER)
        .unwrap();
    assert_eq!(
        m.append_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE, DHCP_REQUEST),
        eexist
    );

    m.append_option_u16(SD_DHCP_OPTION_MAXIMUM_MESSAGE_SIZE, 512)
        .unwrap();
    assert_eq!(
        m.append_option_u16(SD_DHCP_OPTION_MAXIMUM_MESSAGE_SIZE, 1024),
        eexist
    );
    assert_eq!(
        m.append_option_u8(SD_DHCP_OPTION_MAXIMUM_MESSAGE_SIZE, 32),
        eexist
    );

    m.append_option_sec(SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME, LEASE_TIME)
        .unwrap();
    m.append_option_sec(SD_DHCP_OPTION_RENEWAL_TIME, USEC_INFINITY)
        .unwrap();

    m.append_option_be32(SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, ADDR.into())
        .unwrap();
    assert_eq!(
        m.append_option_be32(SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, ADDR.into()),
        eexist
    );
    assert_eq!(
        m.append_option_address(SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, ADDR),
        eexist
    );
    m.remove_option(SD_DHCP_OPTION_REQUESTED_IP_ADDRESS);
    m.append_option_address(SD_DHCP_OPTION_REQUESTED_IP_ADDRESS, ADDR)
        .unwrap();

    m.append_option_address(SD_DHCP_OPTION_NTP_SERVER, NTP[0])
        .unwrap();
    m.append_option_addresses(SD_DHCP_OPTION_NTP_SERVER, &NTP[1..])
        .unwrap();
    m.append_option_addresses(SD_DHCP_OPTION_SIP_SERVER, &SIP)
        .unwrap();
    assert_eq!(
        m.append_option_addresses(SD_DHCP_OPTION_SIP_SERVER, &SIP),
        eexist
    );
    m.append_option_addresses(SD_DHCP_OPTION_SIP_SERVER, &[])
        .unwrap();

    let code = SD_DHCP_OPTION_VENDOR_CLASS_IDENTIFIER;
    assert_eq!(m.get_option_string(code), Err(Errno::ENODATA));
    m.append_option(code, b"").unwrap();
    assert_eq!(m.get_option_string(code), Err(Errno::ENODATA));
    m.append_option(code, b"\0").unwrap();
    assert_eq!(m.get_option_string(code), Err(Errno::ENODATA));
    m.append_option(code, b"hoge\0hoge").unwrap();
    assert_eq!(m.get_option_string(code), Err(Errno::EBADMSG));
    assert_eq!(m.append_option_string(code, VENDOR_CLASS), eexist);
    m.remove_option(code);
    m.append_option_string(code, VENDOR_CLASS).unwrap();

    for code in ROUTE_OPTIONS {
        m.append_option_routes(code, &ROUTES).unwrap();
    }

    let first = Dhcp6rd {
        br_addresses: sixrd().br_addresses[..1].to_vec(),
        ..sixrd()
    };
    for bad in [
        Dhcp6rd {
            ipv4masklen: 33,
            ..first.clone()
        },
        Dhcp6rd {
            prefixlen: 127,
            ..first.clone()
        },
        Dhcp6rd {
            ipv4masklen: 32,
            prefixlen: 0,
            ..first.clone()
        },
        Dhcp6rd {
            ipv4masklen: 32,
            prefixlen: 129,
            ..first.clone()
        },
        Dhcp6rd {
            br_addresses: vec![],
            ..first.clone()
        },
    ] {
        assert_eq!(m.append_option_6rd(&bad), Err(Errno::EINVAL));
    }
    m.append_option_6rd(&first).unwrap();
    assert_eq!(m.append_option_6rd(&first), eexist);
    m.append_option_addresses(SD_DHCP_OPTION_6RD, &sixrd().br_addresses[1..])
        .unwrap();

    m.append_option_client_id(&client_id()).unwrap();
    m.append_option_parameter_request_list(&prl()).unwrap();
    m.append_option_parameter_request_list(&prl()).unwrap();

    m.append_option_hostname(0, false, "hogehoge").unwrap();
    assert_eq!(m.append_option_hostname(0, false, HOSTNAME), eexist);
    m.remove_option(SD_DHCP_OPTION_FQDN);
    assert_eq!(m.append_option_hostname(0, false, HOSTNAME), eexist);
    m.remove_option(SD_DHCP_OPTION_HOST_NAME);
    m.append_option_hostname(0, false, "hogehoge.example.com")
        .unwrap();
    assert_eq!(m.append_option_hostname(0, false, HOSTNAME), eexist);
    m.remove_option(SD_DHCP_OPTION_HOST_NAME);
    assert_eq!(m.append_option_hostname(0, false, HOSTNAME), eexist);
    m.remove_option(SD_DHCP_OPTION_FQDN);
    m.append_option_hostname(0, false, HOSTNAME).unwrap();

    m.append_option_sub_tlv(SD_DHCP_OPTION_VENDOR_SPECIFIC_INFORMATION, &vendor())
        .unwrap();
    assert_eq!(
        m.append_option_sub_tlv(SD_DHCP_OPTION_VENDOR_SPECIFIC_INFORMATION, &vendor()),
        eexist
    );

    m.append_option_length_prefixed_data(SD_DHCP_OPTION_USER_CLASS, 1, &USER_CLASS[..3])
        .unwrap();
    m.append_option_length_prefixed_data(SD_DHCP_OPTION_USER_CLASS, 1, &USER_CLASS[3..])
        .unwrap();
    verify(&mut m, xid);

    let built = m.build().unwrap();
    assert_eq!(built.len(), m.payload_size());
    let mut m2 = DhcpMessage::parse(
        &built,
        BOOTREQUEST,
        Some(xid),
        ARPHRD_ETHER,
        Some(&hw_addr()),
    )
    .unwrap();
    assert_eq!(m2.header, m.header);
    verify(&mut m2, xid);
    assert_eq!(m2.build().unwrap(), built);

    let bad = Err(Errno::EBADMSG);
    let other = HwAddrData::new(b"ABC124").unwrap();
    let parse = |buf: &[u8], op, xid, arp_type, hw_addr| {
        DhcpMessage::parse(buf, op, xid, arp_type, hw_addr).map(drop)
    };
    assert_eq!(parse(&built, 0, None, u16::MAX, None), Ok(()));
    assert_eq!(parse(&built, BOOTREPLY, None, u16::MAX, None), bad);
    assert_eq!(
        parse(&built, 0, Some(xid.wrapping_add(1)), u16::MAX, None),
        bad
    );
    assert_eq!(parse(&built, 0, None, libc::ARPHRD_INFINIBAND, None), bad);
    assert_eq!(parse(&built, 0, None, u16::MAX, Some(&other)), bad);
    assert_eq!(parse(&built[..239], 0, None, u16::MAX, None), bad);

    let m3 = DhcpMessage::parse_json(&m.build_json()).unwrap();
    assert_eq!(m3.build().unwrap(), built);

    let received = receive(|fd| m.send_udp(fd, NTP[0], NTP[1], DHCP_PORT_CLIENT).unwrap());
    assert_eq!(received, built);

    let broadcast = HwAddrData::new(&[0xff; 6]).unwrap();
    let packet = receive(|fd| {
        m.send_raw(
            fd,
            42,
            NTP[0],
            DHCP_PORT_SERVER,
            &broadcast,
            NTP[1],
            DHCP_PORT_CLIENT,
            0xc0,
        )
        .unwrap()
    });
    assert_eq!(packet.len(), m.packet_size());
    assert_eq!(
        udp_packet_verify(&packet, DHCP_PORT_CLIENT, true).unwrap(),
        built
    );

    let dump = dump_to_string(&m, &[]).unwrap();
    assert_eq!(dump, dump_of_everything());
}

/// The output of upstream's test, except for the long lines.
fn dump_of_everything() -> String {
    let prl: Vec<String> = prl().iter().map(|c| format!("{c:02x}")).collect();
    let mut s = "\
Header:
              KEY VALUE
   Hardware Type: ETHER
Hardware Address: 41:42:43:31:32:33
  Client Address: 0.0.0.0

Options:
CODE NAME                             DATA
  17 root path                        /path/to/root/hogehoge/foofoo
  33 static route                     10.0.0.0/8 via 192.0.2.33
                                      172.16.0.0/16 via 192.0.2.34
                                      192.168.0.0/24 via 192.0.2.35
  42 NTP server                       192.0.2.1
                                      192.0.2.2
                                      192.0.2.3
                                      192.0.2.4
  43 vendor-specific information      See below.
  50 requested IP address             192.0.2.42
  51 lease time                       1d
  53 message type                     1
  55 parameter request list           PRL
  57 max message size                 512
  58 renewal time                     infinity
  60 vendor class identifier          hogehoge
  61 client identifier                01:03:03:03:03:03:03
  77 user class                       hoge
                                      foo
                                      bar
                                      aaa
                                      bbb
                                      ccc
  80 rapid commit                     yes
  81 FQDN                             flags: 0x4, fqdn: test-node.example.com
 120 SIP server                       192.0.2.17
                                      192.0.2.18
                                      192.0.2.19
                                      192.0.2.20
 121 classless static route           10.0.0.0/8 via 192.0.2.33
                                      172.16.0.0/16 via 192.0.2.34
                                      192.168.0.0/24 via 192.0.2.35
 212 6rd                              ipv4masklen: 24, prefix: 2001:db8::/64, br_addresses: 192.0.2.49, 192.0.2.50, 192.0.2.51
 249 (private) classless static route 10.0.0.0/8 via 192.0.2.33
                                      172.16.0.0/16 via 192.0.2.34
                                      192.168.0.0/24 via 192.0.2.35

Vendor-Specific Information:
CODE DATA
"
    .replace("PRL", &[&prl[..], &prl[..]].concat().join(":"));
    for i in 0..3 {
        s += &format!(
            "   {} {}\n",
            i + 1,
            vec![format!("{:02x}", 42 + i); 255].join(":")
        );
    }
    s
}

#[test]
fn sixrd_zero_prefixlen() {
    let mut m = DhcpMessage::new();
    // The delegated prefix would be ::/0.
    let option = [
        32, 0, 0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 192, 0, 2, 1,
    ];
    m.append_option(SD_DHCP_OPTION_6RD, &option).unwrap();
    assert_eq!(m.get_option_6rd(), Err(Errno::EBADMSG));
}

fn check_domains(data: &[u8], expected: &[&str], dump: &str) {
    let mut m = DhcpMessage::new();
    let sip = [&[0], data].concat();
    for (code, data) in [
        (SD_DHCP_OPTION_DOMAIN_SEARCH, data),
        (SD_DHCP_OPTION_SIP_SERVER, &sip),
    ] {
        m.append_option(code, data).unwrap();
        assert_eq!(m.get_option_domains(code).unwrap(), expected);
        m.remove_option(code);

        let (a, b) = data.split_at(data.len() / 2);
        m.append_option(code, a).unwrap();
        m.append_option(code, b).unwrap();
        assert_eq!(m.get_option_domains(code).unwrap(), expected);
    }
    assert_eq!(dump_to_string(&m, &["119", "120"]).unwrap(), dump);
}

fn check_domains_fail(data: &[u8]) {
    let mut m = DhcpMessage::new();
    m.append_option(SD_DHCP_OPTION_DOMAIN_SEARCH, data).unwrap();
    assert_eq!(
        m.get_option_domains(SD_DHCP_OPTION_DOMAIN_SEARCH),
        Err(Errno::EBADMSG)
    );
    m.append_option(SD_DHCP_OPTION_SIP_SERVER, &[&[0], data].concat())
        .unwrap();
    assert_eq!(
        m.get_option_domains(SD_DHCP_OPTION_SIP_SERVER),
        Err(Errno::EBADMSG)
    );
}

#[test]
fn domains() {
    check_domains(
        b"\x07example\x03com\0\x04hoge\x03foo\0",
        &["example.com", "hoge.foo"],
        "\
Options:
CODE NAME          DATA
 119 domain search example.com
                   hoge.foo
 120 SIP server    example.com
                   hoge.foo
",
    );
    check_domains(
        b"\x04hoge\x07example\x03com\0\x03foo\xc0\x05\x03bar\xc0\x12\x03baz\xc0\0",
        &[
            "hoge.example.com",
            "foo.example.com",
            "bar.foo.example.com",
            "baz.hoge.example.com",
        ],
        "\
Options:
CODE NAME          DATA
 119 domain search hoge.example.com
                   foo.example.com
                   bar.foo.example.com
                   baz.hoge.example.com
 120 SIP server    hoge.example.com
                   foo.example.com
                   bar.foo.example.com
                   baz.hoge.example.com
",
    );

    // An invalid pointer, one forward, and endless loops.
    check_domains_fail(b"\x07example\x03com\0\x03foo\xc0\xff");
    check_domains_fail(b"\x04hoge\xc0\x0b\x03foo\x07example\x03com\0");
    check_domains_fail(b"\xc0\0");
    check_domains_fail(b"\xc0\x02\xc0\0");
    check_domains_fail(b"\x07example\xc0\0");
    // Not terminated, and a truncated label.
    check_domains_fail(b"\x07example\x03com");
    check_domains_fail(b"\x07example\x03co");
    // Nothing, and the root.
    check_domains_fail(b"");
    check_domains_fail(b"\0");
}

#[test]
fn dnr() {
    let mut m = DhcpMessage::new();
    let data = [
        // Priority, name, addresses, and the parameters ALPN, port and path.
        &b"\0\x4e\0\x01\x16\x08resolver\x07example\x03com\0\x08\xc0\0\x02\x01\xc0\0\x02\x02"[..],
        b"\0\x01\0\x0e\x02h2\x02h3\x03dot\x03doq\0\x03\0\x02\0\x2a\0\x07\0\x10/dns-query{?dns}",
        b"\0\x2c\0\x02\x16\x08hogehoge\x07example\x03com\0\x04\xc0\0\x02\x03\0\x01\0\x04\x03dot\0\x03\0\x02\0\x21",
        // Without an address, and with an unknown ALPN: ignored.
        b"\0\x14\0\x03\x11\x03foo\x07example\x03com\0",
        b"\0\x25\0\x04\x14\x06barbaz\x07example\x03com\0\x04\xc0\0\x02\x04\0\x01\0\x05\x04hoge",
    ];
    m.append_option(SD_DHCP_OPTION_V4_DNR, &data.concat())
        .unwrap();

    let resolvers = m.get_option_dnr().unwrap();
    let first = DnsResolver {
        priority: 1,
        auth_name: Some("resolver.example.com".into()),
        family: libc::AF_INET,
        addrs: vec![IpAddr::V4(NTP[0]), IpAddr::V4(NTP[1])],
        transports: DnsAlpnFlags::HTTP_2_TLS
            | DnsAlpnFlags::HTTP_3
            | DnsAlpnFlags::DOT
            | DnsAlpnFlags::DOQ,
        port: 42,
        dohpath: Some("/dns-query{?dns}".into()),
    };
    let second = DnsResolver {
        priority: 2,
        auth_name: Some("hogehoge.example.com".into()),
        family: libc::AF_INET,
        addrs: vec![IpAddr::V4(NTP[2])],
        transports: DnsAlpnFlags::DOT,
        port: 33,
        dohpath: None,
    };
    assert_eq!(resolvers, [first, second]);

    let dump = "\
Options:
CODE NAME                 DATA
 162 encrypted DNS server 192.0.2.1:42#resolver.example.com
                          192.0.2.2:42#resolver.example.com
                          192.0.2.3:33#hogehoge.example.com
";
    assert_eq!(dump_to_string(&m, &["162"]).unwrap(), dump);

    // No path for HTTP.
    let invalid =
        b"\0\x23\0\x05\x14\x06barbaz\x07example\x03com\0\x04\xc0\0\x02\x05\0\x01\0\x03\x02h2";
    m.append_option(SD_DHCP_OPTION_V4_DNR, invalid).unwrap();
    assert_eq!(m.get_option_dnr(), Err(Errno::EBADMSG));

    // No ALPN.
    m.remove_option(SD_DHCP_OPTION_V4_DNR);
    let invalid = b"\0\x1c\0\x06\x14\x06barbaz\x07example\x03com\0\x04\xc0\0\x02\x06";
    m.append_option(SD_DHCP_OPTION_V4_DNR, invalid).unwrap();
    assert_eq!(m.get_option_dnr(), Err(Errno::EBADMSG));

    // A truncated name.
    m.remove_option(SD_DHCP_OPTION_V4_DNR);
    let invalid =
        b"\0\x22\0\x07\x12\x06barbaz\x07example\x03co\x04\xc0\0\x02\x07\0\x01\0\x04\x03dot";
    m.append_option(SD_DHCP_OPTION_V4_DNR, invalid).unwrap();
    assert_eq!(m.get_option_dnr(), Err(Errno::EMSGSIZE));
}

#[test]
fn dump_vendor() {
    let mut m = DhcpMessage::new();
    m.append_option(
        43,
        b"\x01\x06modem1\x02\x06status\x03\x06\x01\x02\x03\x04\x05\x06",
    )
    .unwrap();
    m.append_option(60, b"networkd").unwrap();
    m.append_option(77, b"\x06laptop\x04corp").unwrap();
    m.append_option(
        124,
        b"\0\0\0\x09\x0d\x05cisco\x06foobar\0\0\x11\x8b\x15\x09docsis3.0\x0aeRouter1.0",
    )
    .unwrap();
    m.append_option(
        125,
        b"\0\0\0\x09\x0c\x01\x04Cisc\x02\x04IOSX\0\0\x11\x8b\x10\x01\x06modem1\x02\x06status",
    )
    .unwrap();
    let expected = "\
Options:
CODE NAME                                           DATA
  43 vendor-specific information                    See below.
  60 vendor class identifier                        networkd
  77 user class                                     laptop
                                                    corp
 124 vendor-identifying vendor class                See below.
 125 vendor-identifying vendor-specific information See below.

Vendor-Specific Information:
CODE DATA
   1 6d:6f:64:65:6d:31
   2 73:74:61:74:75:73
   3 01:02:03:04:05:06

Vendor-Identifying Vendor Class:
ENTERPRISE-NUMBER DATA
                9 cisco
                  foobar
             4491 docsis3.0
                  eRouter1.0

Vendor-Identifying Vendor-Specific Information:
ENTERPRISE-NUMBER CODE DATA
                9    1 43:69:73:63
                9    2 49:4f:53:58
             4491    1 6d:6f:64:65:6d:31
             4491    2 73:74:61:74:75:73
";
    assert_eq!(
        dump_to_string(&m, &["43", "60", "77", "124", "125"]).unwrap(),
        expected
    );

    let options = "Options:\nCODE NAME                    DATA\n";
    let hex = "  60 vendor class identifier 6e:65:74:77:6f:72:6b:64\n";
    assert_eq!(
        dump_to_string(&m, &["60:hex"]).unwrap(),
        format!("{options}{hex}")
    );
    for (args, errno) in [
        (["61"], Errno::ENODATA),
        (["60:uint8"], Errno::ENODATA),
        (["0"], Errno::EINVAL),
        (["255"], Errno::EINVAL),
        (["256"], Errno::ERANGE),
        (["60:foo"], Errno::EINVAL),
    ] {
        assert_eq!(dump_to_string(&m, &args), Err(errno), "{args:?}");
    }
}
