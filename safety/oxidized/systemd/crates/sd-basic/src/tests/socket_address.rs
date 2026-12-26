use super::*;

fn unix(path: &[u8]) -> SocketAddress {
    SocketAddress {
        sockaddr: Sockaddr::Unix(path.to_vec()),
        socket_type: libc::SOCK_STREAM,
        protocol: 0,
    }
}

/// Addresses that we would not parse are printable.
#[test]
fn unix_addresses_print() {
    let long = "there's 108 characters in this string";
    let long = format!("{long:_<107}");
    for (path, expected) in [
        (&b"\0\0\0\0"[..], "@\\000\\000\\000"),
        (b"@abs\0", "@abs"),
        (b"\n\0", "\\n"),
        (b"\0", "<unnamed>"),
        (b"", "<unnamed>"),
        (
            format!("\0{long}").as_bytes(),
            &format!("@{}", long.replace('\'', "\\'")),
        ),
        ("/".repeat(108).as_bytes(), &"/".repeat(108)),
        (b"\0\x07\x08\n\xff\0", "@\\a\\b\\n\\377\\000"),
    ] {
        assert_eq!(socket_address_print(&unix(path)).unwrap(), expected);
    }
    assert_eq!(
        socket_address_print(&unix(&[b'x'; 109])).unwrap().len(),
        109
    );
    assert_eq!(
        socket_address_print(&unix(&[b'x'; 110])),
        Err(Errno::EINVAL)
    );
}

#[test]
fn equality_goes_by_address() {
    let inet = |a: [u8; 4], port| Sockaddr::from_in_addr(IpAddr::from(a), port);
    let inet6 = Sockaddr::from_in_addr(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
    let vsock = Sockaddr::Vsock {
        cid: libc::VMADDR_CID_ANY,
        port: 0,
    };
    assert!(sockaddr_equal(&inet([0; 4], 0), &inet([0; 4], 1)));
    assert!(sockaddr_equal(&inet6, &inet6));
    assert!(sockaddr_equal(&vsock, &vsock));
    assert!(!sockaddr_equal(&inet([0; 4], 0), &inet([1, 2, 3, 4], 0)));
    assert!(!sockaddr_equal(&inet([0; 4], 0), &vsock));
}

#[test]
fn raw_addresses_round_trip() {
    let v6 = SocketAddrV6::new("fe80::1".parse().unwrap(), 80, 7, 1);
    for sa in [
        Sockaddr::from_in_addr("1.2.3.4".parse().unwrap(), 4711),
        Sockaddr::Inet6(v6),
        sockaddr_un_set_path("/foo/bar/waldo").unwrap(),
        sockaddr_un_set_path("@foobar").unwrap(),
        Sockaddr::Unix(Vec::new()),
        Sockaddr::Netlink { pid: 5, groups: 6 },
        Sockaddr::Vsock { cid: 3, port: 1024 },
        Sockaddr::Other {
            family: libc::AF_ALG,
            data: vec![1, 2, 3],
        },
    ] {
        let raw = sa.to_raw();
        assert_eq!(raw.to_sockaddr(), sa);
    }
    assert_eq!(
        sockaddr_un_set_path("/foo/bar/waldo")
            .unwrap()
            .to_raw()
            .len(),
        2 + 14 + 1
    );
    assert_eq!(
        sockaddr_un_set_path("@foobar").unwrap().to_raw().len(),
        2 + 1 + 6
    );
}

#[test]
fn unix_paths_are_limited() {
    assert_eq!(
        sockaddr_un_set_path(&format!("/{}", "x".repeat(107))),
        Err(Errno::ENAMETOOLONG)
    );
    assert_eq!(
        sockaddr_un_set_path(&format!("@{}", "x".repeat(107))),
        Err(Errno::EINVAL)
    );
    assert!(sockaddr_un_set_path(&format!("/{}", "x".repeat(106))).is_ok());
    for s in ["", "/", "@", "foo"] {
        assert_eq!(sockaddr_un_set_path(s), Err(Errno::EINVAL));
    }
    assert_eq!(socket_address_parse_unix("foo"), Err(Errno::EPROTO));
}

/// The vectors of test-socket-netlink.c.
#[test]
fn vsock_addresses_parse() {
    let parse = |s, socket_type, cid, port| {
        let expected = SocketAddress {
            sockaddr: Sockaddr::Vsock { cid, port },
            socket_type,
            protocol: 0,
        };
        assert_eq!(socket_address_parse_vsock(s), Ok(expected), "{s}");
    };
    parse("vsock:2:1234", 0, 2, 1234);
    parse("vsock-dgram:2:1234", libc::SOCK_DGRAM, 2, 1234);
    parse("vsock-seqpacket:2:1234", libc::SOCK_SEQPACKET, 2, 1234);
    parse("vsock-stream:2:1234", libc::SOCK_STREAM, 2, 1234);
    parse("vsock::1234", 0, libc::VMADDR_CID_ANY, 1234);
    parse("vsock:any:1234", 0, libc::VMADDR_CID_ANY, 1234);
    parse("vsock:-1:1234", 0, libc::VMADDR_CID_ANY, 1234);
    parse("vsock:hypervisor:1234", 0, 0, 1234);
    parse("vsock:local:0", 0, 1, 0);
    for s in [
        "vsock:2:1234x",
        "vsock:2x:1234",
        "vsock:2",
        "vsock:2:4294967295",
    ] {
        assert_eq!(socket_address_parse_vsock(s), Err(Errno::EINVAL), "{s}");
    }
    assert_eq!(
        socket_address_parse_vsock("vsock-foo:2:1234"),
        Err(Errno::EPROTO)
    );
}

#[test]
fn strict_verification_checks_the_terminating_nul() {
    assert_eq!(socket_address_verify(&unix(b"/foo\0"), true), Ok(()));
    assert_eq!(
        socket_address_verify(&unix(b"/foo"), true),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        socket_address_verify(&unix(b"/foo\0\0"), true),
        Err(Errno::EINVAL)
    );
    assert_eq!(socket_address_verify(&unix(b"/foo"), false), Ok(()));
    assert_eq!(socket_address_verify(&unix(b"\0foo"), true), Ok(()));
    let mut a = unix(b"/foo\0");
    a.socket_type = libc::SOCK_RAW;
    assert_eq!(socket_address_verify(&a, true), Err(Errno::EINVAL));
    a.sockaddr = Sockaddr::Other {
        family: libc::AF_ALG,
        data: Vec::new(),
    };
    assert_eq!(socket_address_verify(&a, true), Err(Errno::EAFNOSUPPORT));
}

#[test]
fn pretty_printing() {
    let p = |a: &str, port, translate, include| {
        sockaddr_pretty(
            &Sockaddr::from_in_addr(a.parse().unwrap(), port),
            translate,
            include,
        )
        .unwrap()
    };
    assert_eq!(p("1.2.3.4", 80, true, true), "1.2.3.4:80");
    assert_eq!(p("::ffff:1.2.3.4", 80, true, true), "1.2.3.4:80");
    assert_eq!(p("::ffff:1.2.3.4", 80, false, true), "[::ffff:1.2.3.4]:80");
    assert_eq!(p("::1", 80, false, false), "::1");
    let scoped = Sockaddr::Inet6(SocketAddrV6::new("fe80::1".parse().unwrap(), 80, 0, 1));
    assert_eq!(
        sockaddr_pretty(&scoped, false, true).unwrap(),
        "[fe80::1]:80%lo"
    );
    assert_eq!(
        sockaddr_pretty(&scoped, false, false).unwrap(),
        "fe80::1%lo"
    );
    assert_eq!(
        sockaddr_pretty(
            &Sockaddr::Vsock {
                cid: u32::MAX,
                port: 7
            },
            false,
            true
        )
        .unwrap(),
        "vsock::7"
    );
    assert_eq!(
        sockaddr_pretty(&Sockaddr::Vsock { cid: 3, port: 7 }, false, true).unwrap(),
        "vsock:3:7"
    );
}

#[test]
fn tables() {
    assert_eq!(
        socket_address_type_to_string(libc::SOCK_SEQPACKET),
        Some("SequentialPacket")
    );
    assert_eq!(
        socket_address_type_from_string("Datagram"),
        Some(libc::SOCK_DGRAM)
    );
    assert_eq!(netlink_family_from_string("kobject-uevent"), Ok(15));
    assert_eq!(netlink_family_from_string("77"), Ok(77));
    assert_eq!(netlink_family_from_string("x"), Err(Errno::EINVAL));
    assert_eq!(netlink_family_to_string_alloc(77).unwrap(), "77");
    let or_bool = socket_address_bind_ipv6_only_or_bool_from_string;
    assert_eq!(or_bool("yes"), Some(SocketAddressBindIpv6Only::Ipv6Only));
    assert_eq!(or_bool("no"), Some(SocketAddressBindIpv6Only::Both));
    assert_eq!(or_bool("default"), Some(SocketAddressBindIpv6Only::Default));
    assert_eq!(or_bool("x"), None);
}

#[test]
fn matches_what_it_was_bound_to() {
    let fd = crate::socket_util::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
        .unwrap();
    let fd = std::os::fd::AsFd::as_fd(&fd);
    assert_eq!(getsockname_pretty(fd).unwrap(), "<unnamed>");
    let name = crate::socket_util::socket_autobind(fd).unwrap();
    assert_eq!(getsockname_pretty(fd).unwrap(), name);
    let mut a = socket_address_parse_unix(&name).unwrap();
    assert!(!socket_address_matches_fd(&a, fd));
    a.socket_type = libc::SOCK_STREAM;
    assert!(socket_address_matches_fd(&a, fd));
    assert!(!socket_address_matches_fd(&unix(b"/foo\0"), fd));
}
