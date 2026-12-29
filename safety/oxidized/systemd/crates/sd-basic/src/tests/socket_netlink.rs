use super::*;
use crate::in_addr_util::in_addr_ifindex_to_string;
use crate::socket_util::{connect, getsockname, socket_address_get_path, socket_autobind};

/// `None` if it prints like the input.
fn one(s: &str, expected: Result<(i32, Option<&str>)>) {
    match (socket_address_parse(s), expected) {
        (Ok(a), Ok((family, printed))) => {
            assert_eq!(a.socket_type, 0);
            assert_eq!(socket_address_family(&a), family, "{s}");
            assert_eq!(socket_address_print(&a).unwrap(), printed.unwrap_or(s));
        }
        (r, expected) => assert_eq!(r.err(), expected.err(), "{s}"),
    }
}

#[test]
fn addresses_parse() {
    use libc::{AF_INET, AF_INET6, AF_UNIX, AF_VSOCK};
    for s in [
        "junk",
        "192.168.1.1",
        ".168.1.1",
        "989.168.1.1",
        "192.168.1.1:0",
        "0",
        "[::1]",
        "[::1]8888",
        "::1",
        "[::1]:0",
        "[a:b:1]:8888",
        "[::1]%lo:1234",
        "[::1]%lo:0",
        "[::1]%lo",
        "[::1]%lo%lo:1234",
        "[::1]% lo:1234",
        "[::1]:0%lo",
        "[::1]:1234%lo%lo",
        "/",
        "vsock:2:1234x",
        "vsock:2x:1234",
        "vsock:2",
        &format!("@{}", "a".repeat(107)),
    ] {
        one(s, Err(Errno::EINVAL));
    }
    for s in ["192.168.1.1:65536", "65536", "[::1]:65536"] {
        one(s, Err(Errno::ERANGE));
    }
    one("[::1]:1234%xxxxasdf", Err(Errno::ENODEV));

    let (family, any) = if socket_ipv6_is_supported() {
        (AF_INET6, "[::]")
    } else {
        (AF_INET, "0.0.0.0")
    };
    one("65535", Ok((family, Some(&format!("{any}:65535")))));
    one("8888", Ok((family, Some(&format!("{any}:8888")))));
    one(
        "[2001:0db8:0000:85a3:0000:0000:ac1f:8001]:8888",
        Ok((AF_INET6, Some("[2001:db8:0:85a3::ac1f:8001]:8888"))),
    );
    one("[::1]:8888", Ok((AF_INET6, None)));
    one("[::1]:1234%lo", Ok((AF_INET6, None)));
    one("192.168.1.254:8888", Ok((AF_INET, None)));
    one("/foo/bar", Ok((AF_UNIX, None)));
    one("@abstract", Ok((AF_UNIX, None)));
    one(&format!("@{}", "a".repeat(106)), Ok((AF_UNIX, None)));
    one("vsock:2:1234", Ok((AF_VSOCK, None)));
    one("vsock::1234", Ok((AF_VSOCK, None)));
}

#[test]
fn netlink_addresses_parse() {
    for (s, protocol, group) in [
        ("route", libc::NETLINK_ROUTE, 0),
        ("route 10", libc::NETLINK_ROUTE, 10),
        (" kobject-uevent ", libc::NETLINK_KOBJECT_UEVENT, 0),
        (" \t kobject-uevent \t 10", libc::NETLINK_KOBJECT_UEVENT, 10),
        ("kobject-uevent\t10", libc::NETLINK_KOBJECT_UEVENT, 10),
    ] {
        let a = socket_address_parse_netlink(s).unwrap();
        assert_eq!(
            a.sockaddr,
            Sockaddr::Netlink {
                pid: 0,
                groups: group
            },
            "{s}"
        );
        assert_eq!((a.protocol, a.socket_type), (protocol, libc::SOCK_RAW));
        assert_eq!(
            socket_address_print(&a).unwrap(),
            format!("{} {group}", s.trim().split(['\t', ' ']).next().unwrap())
        );
    }
    for s in [
        "junk",
        "",
        "kobject-uevent\t10 ",
        "kobject-uevent -1",
        "\u{ff}",
    ] {
        assert!(socket_address_parse_netlink(s).is_err(), "{s}");
    }
}

#[test]
fn equality() {
    let p = |s| socket_address_parse(s).unwrap();
    for (a, b, equal) in [
        ("192.168.1.1:8888", "192.168.1.1:888", false),
        ("192.168.1.1:8888", "192.16.1.1:8888", false),
        ("192.168.1.1:8888", "8888", false),
        ("192.168.1.1:8888", "/foo/bar/", false),
        ("192.168.1.1:8888", "192.168.1.1:8888", true),
        ("/foo/bar", "/foo/bar", true),
        ("/foo/bar", "/foo//bar", true),
        ("[::1]:8888", "[::1]:8888", true),
        ("@abstract", "@abstract", true),
        ("@abstract", "/abstract", false),
        ("vsock:2:1234", "vsock:2:1234", true),
        ("vsock:2:1234", "vsock:2:1235", false),
        ("vsock:2:1234", "vsock:3:1234", false),
    ] {
        assert_eq!(socket_address_equal(&p(a), &p(b)), equal, "{a} {b}");
    }
    let n = |s| socket_address_parse_netlink(s).unwrap();
    assert!(socket_address_equal(&n("firewall"), &n("firewall")));

    let mut a = p("192.168.1.1:8888");
    assert!(socket_address_is(&a, "192.168.1.1:8888", 0));
    assert!(!socket_address_is(&a, "route", libc::SOCK_STREAM));
    assert!(!socket_address_is(
        &a,
        "192.168.1.1:8888",
        libc::SOCK_STREAM
    ));
    a.socket_type = libc::SOCK_STREAM;
    assert!(socket_address_is(&a, "192.168.1.1:8888", libc::SOCK_STREAM));

    assert!(socket_address_is_netlink(&n("route 10"), "route 10"));
    assert!(!socket_address_is_netlink(
        &n("route 10"),
        "192.168.1.1:8888"
    ));
    assert!(!socket_address_is_netlink(&n("route 10"), "route 1"));
}

#[test]
fn only_sockets_in_the_file_system_have_a_path() {
    for s in [
        "192.168.1.1:8888",
        "@abstract",
        "[::1]:8888",
        "vsock:2:1234",
    ] {
        assert_eq!(
            socket_address_get_path(&socket_address_parse(s).unwrap()),
            None
        );
    }
    assert_eq!(
        socket_address_get_path(&socket_address_parse("/foo/bar").unwrap()),
        Some("/foo/bar")
    );
}

#[test]
fn interfaces_go_with_link_local_addresses() {
    for (a, ifindex, expected) in [
        ("192.168.0.1", 7, "192.168.0.1"),
        (
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            10,
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        ),
        ("::1", 11, "::1"),
        ("fe80::", 1, "fe80::%1"),
        ("fe80::", 0, "fe80::"),
        ("fe80::15", -7, "fe80::15"),
        ("fe80::16", 1, "fe80::16%1"),
    ] {
        let a: IpAddr = a.parse().unwrap();
        assert_eq!(in_addr_ifindex_to_string(a, ifindex), expected);
        let (b, i) = in_addr_ifindex_from_string_auto(expected).unwrap();
        assert_eq!(a, b);
        assert!(i == ifindex || i == 0);
    }
    let from = |s| in_addr_ifindex_from_string_auto(s).map(|(_, i)| i);
    assert_eq!(from("fe80::17"), Ok(0));
    assert_eq!(from("fe80::18%1"), Ok(1));
    assert_eq!(from("fe80::18%lo"), Ok(1));
    assert_eq!(from("fe80::19%thisinterfacecantexist"), Err(Errno::ENODEV));
}

#[test]
fn full_addresses() {
    for (s, port, ifindex, name, printed) in [
        ("192.168.0.1", 0, 0, None, None),
        ("192.168.0.1#test.com", 0, 0, Some("test.com"), None),
        ("192.168.0.1:53", 53, 0, None, None),
        (
            "192.168.0.1:53#example.com",
            53,
            0,
            Some("example.com"),
            None,
        ),
        ("fe80::18", 0, 0, None, None),
        ("fe80::18#hoge.com", 0, 0, Some("hoge.com"), None),
        ("fe80::18%1", 0, 1, None, None),
        ("fe80::18%lo", 0, 1, None, Some("fe80::18%1")),
        ("[fe80::18]:53", 53, 0, None, None),
        ("[fe80::18]:53%1", 53, 1, None, None),
        ("[fe80::18]:53%lo", 53, 1, None, Some("[fe80::18]:53%1")),
        ("fe80::18%1#hoge.com", 0, 1, Some("hoge.com"), None),
        ("[fe80::18]:53#hoge.com", 53, 0, Some("hoge.com"), None),
        ("[fe80::18]:53%1#hoge.com", 53, 1, Some("hoge.com"), None),
        (
            "[fe80::18]:53%lo#hoge.com",
            53,
            1,
            Some("hoge.com"),
            Some("[fe80::18]:53%1#hoge.com"),
        ),
    ] {
        let a = in_addr_port_ifindex_name_from_string_auto(s).unwrap();
        assert_eq!(
            (a.port, a.ifindex, a.server_name.as_deref()),
            (port, ifindex, name),
            "{s}"
        );
        assert_eq!(a.to_string(), printed.unwrap_or(s));
        assert_eq!(parse_full(s, false, true, true).is_ok(), port == 0, "{s}");
        assert_eq!(
            parse_full(s, true, false, true).is_ok(),
            ifindex == 0,
            "{s}"
        );
        assert_eq!(
            parse_full(s, true, true, false).is_ok(),
            name.is_none(),
            "{s}"
        );
    }
    for s in [
        "1.2.3.4#",
        "fe80::1%",
        "[fe80::1]",
        "[fe80::1x:53",
        "1.2.3.4:x",
    ] {
        assert_eq!(
            in_addr_port_ifindex_name_from_string_auto(s),
            Err(Errno::EINVAL),
            "{s}"
        );
    }
    let address = "1.2.3.4".parse().unwrap();
    let parse = in_addr_port_from_string_auto;
    assert_eq!(parse("1.2.3.4:53"), Ok((address, 53)));
    assert_eq!(parse("1.2.3.4:53#x"), Err(Errno::EINVAL));
    assert_eq!(parse("1.2.3.4:53%lo"), Err(Errno::EINVAL));
}

#[test]
fn network_namespaces_have_an_id_or_not() {
    assert!(matches!(netns_get_nsid(None), Ok(_) | Err(Errno::ENODATA)));
}

#[test]
fn pending_connections_are_counted() {
    let new = |flags| {
        socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | flags,
            0,
        )
        .unwrap()
    };
    let server = new(0);
    socket_autobind(server.as_fd()).unwrap();
    // SAFETY: plain system call.
    Errno::result(unsafe { libc::listen(server.as_raw_fd(), 123) }).unwrap();
    match af_unix_get_qlen(server.as_fd()) {
        // CONFIG_UNIX_DIAG is off.
        Err(Errno::ENOENT) => return,
        r => assert_eq!(r, Ok(0)),
    }
    let sa = getsockname(server.as_fd()).unwrap();
    let clients = [new(libc::SOCK_NONBLOCK), new(libc::SOCK_NONBLOCK)];
    for (i, client) in clients.iter().enumerate() {
        connect(client.as_fd(), &sa).unwrap();
        assert_eq!(af_unix_get_qlen(server.as_fd()), Ok(i as u32 + 1));
    }
    let f = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(af_unix_get_qlen(f.as_fd()), Err(Errno::ENOTSOCK));
}
