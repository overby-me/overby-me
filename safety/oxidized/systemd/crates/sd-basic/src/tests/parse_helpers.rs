use super::*;

#[test]
fn socket_bind_items_have_up_to_three_parts() {
    for (s, address_family, ip_protocol, nr_ports, port_min) in [
        ("any", libc::AF_UNSPEC, 0, 0, 0),
        ("0-65535", libc::AF_UNSPEC, 0, 0, 0),
        ("ipv4", libc::AF_INET, 0, 0, 0),
        ("ipv6", libc::AF_INET6, 0, 0, 0),
        ("ipv4:any", libc::AF_INET, 0, 0, 0),
        ("ipv6:any", libc::AF_INET6, 0, 0, 0),
        ("tcp", libc::AF_UNSPEC, libc::IPPROTO_TCP, 0, 0),
        ("udp", libc::AF_UNSPEC, libc::IPPROTO_UDP, 0, 0),
        ("tcp:any", libc::AF_UNSPEC, libc::IPPROTO_TCP, 0, 0),
        ("udp:any", libc::AF_UNSPEC, libc::IPPROTO_UDP, 0, 0),
        ("0", libc::AF_UNSPEC, 0, 1, 0),
        ("6666", libc::AF_UNSPEC, 0, 1, 6666),
        ("6666-6667", libc::AF_UNSPEC, 0, 2, 6666),
        ("65535", libc::AF_UNSPEC, 0, 1, 65535),
        ("1-65535", libc::AF_UNSPEC, 0, 65535, 1),
        ("ipv4:tcp", libc::AF_INET, libc::IPPROTO_TCP, 0, 0),
        ("ipv4:udp", libc::AF_INET, libc::IPPROTO_UDP, 0, 0),
        ("ipv6:tcp", libc::AF_INET6, libc::IPPROTO_TCP, 0, 0),
        ("ipv6:udp", libc::AF_INET6, libc::IPPROTO_UDP, 0, 0),
        ("ipv4:6666", libc::AF_INET, 0, 1, 6666),
        ("ipv6:6666", libc::AF_INET6, 0, 1, 6666),
        ("tcp:6666", libc::AF_UNSPEC, libc::IPPROTO_TCP, 1, 6666),
        ("udp:6666", libc::AF_UNSPEC, libc::IPPROTO_UDP, 1, 6666),
        ("ipv4:tcp:6666", libc::AF_INET, libc::IPPROTO_TCP, 1, 6666),
        ("ipv6:tcp:6666", libc::AF_INET6, libc::IPPROTO_TCP, 1, 6666),
        (
            "ipv6:udp:6666-6667",
            libc::AF_INET6,
            libc::IPPROTO_UDP,
            2,
            6666,
        ),
        ("ipv6:tcp:any", libc::AF_INET6, libc::IPPROTO_TCP, 0, 0),
        ("ipv6:tcp:0", libc::AF_INET6, libc::IPPROTO_TCP, 1, 0),
    ] {
        let expected = SocketBindItem {
            address_family,
            ip_protocol,
            nr_ports,
            port_min,
        };
        assert_eq!(parse_socket_bind_item(s), Ok(expected), "{s:?}");
    }
    for s in [
        "",
        ":",
        "::",
        "any:",
        "meh",
        "zupa:meh",
        "zupa:meh:eh",
        "ip",
        "dccp",
        "ipv6meh",
        "ipv6::",
        "ipv6:ipv6",
        "ipv6:icmp",
        "65536",
        "ipv6:tcp:6666-6665",
        "ipv6:tcp:6666-100000",
        "ipv6::6666",
        "ipv6:tcp:any:",
        "ipv6:tcp:any:ipv6",
        "ipv6:tcp:6666:zupa",
        "ipv6:tcp:6666:any",
        "ipv6:tcp:6666 zupa",
        "ipv6:tcp:6666: zupa",
        "ipv6:tcp:6666\n zupa",
    ] {
        assert_eq!(parse_socket_bind_item(s), Err(Errno::EINVAL), "{s:?}");
    }
}

#[test]
fn paths_are_simplified_or_refused() {
    use PathSimplifyWarnFlags as F;
    for (path, expected, flags) in [
        ("", None, F::empty()),
        ("/", Some("/"), F::empty()),
        ("/foo/../bar", None, F::empty()),
        ("/foo/./bar", Some("/foo/bar"), F::empty()),
        ("/proc/self///fd", Some("/proc/self/fd"), F::empty()),
        ("/proc/self///fd", None, F::CHECK_NON_API_VFS),
        ("/dev//null", None, F::CHECK_NON_API_VFS),
        ("/dev//null", Some("/dev/null"), F::CHECK_NON_API_VFS_DEV_OK),
        ("aaaa", Some("aaaa"), F::empty()),
        ("aaaa", None, F::CHECK_ABSOLUTE),
        ("aaaa", Some("aaaa"), F::CHECK_RELATIVE),
        ("/aaaa", Some("/aaaa"), F::empty()),
        ("/aaaa/", Some("/aaaa/"), F::KEEP_TRAILING_SLASH),
        ("/aaaa", Some("/aaaa"), F::CHECK_ABSOLUTE),
        ("/aaaa", None, F::CHECK_RELATIVE),
        ("/noncharacter\u{ffff}", None, F::empty()),
    ] {
        for flags in [flags, flags | F::CHECK_FATAL] {
            let r = path_simplify_and_warn(path, flags, SyntaxLocation::default(), "Foobar");
            assert_eq!(r.as_deref(), expected.ok_or(&Errno::EINVAL), "{path:?}");
        }
    }
}

#[test]
fn address_family_lists_are_merged() {
    let mut families = IndexSet::new();
    let mut allow = false;
    for (rvalue, expected_allow, expected) in [
        (
            "AF_INET AF_INET6 AF_UNIX",
            true,
            &[libc::AF_INET, libc::AF_INET6, libc::AF_UNIX][..],
        ),
        ("~AF_INET", true, &[libc::AF_UNIX, libc::AF_INET6]),
        ("", false, &[]),
        ("~AF_INET AF_UNIX", false, &[libc::AF_INET, libc::AF_UNIX]),
        ("AF_INET", false, &[libc::AF_UNIX]),
        ("none", true, &[]),
    ] {
        parse_address_families(rvalue, &mut families, &mut allow).unwrap();
        assert_eq!(allow, expected_allow, "{rvalue:?}");
        assert_eq!(
            families,
            expected.iter().copied().collect::<IndexSet<_>>(),
            "{rvalue:?}"
        );
    }
    assert_eq!(
        parse_address_families("AF_FOO", &mut families, &mut allow),
        Err(Errno::EINVAL)
    );
}

#[test]
fn a_dash_removes_the_path() {
    let c = ParseContext {
        unit: None,
        filename: "f",
        line: 1,
        section: None,
        section_line: 0,
        lvalue: "Foo",
        ltype: 0,
        rvalue: "/a//b",
    };
    let mut data = None;
    config_parse_path_or_ignore(&c, &mut data).unwrap();
    assert_eq!(data.as_deref(), Some("/a/b"));
    config_parse_path_or_ignore(
        &ParseContext {
            rvalue: "relative",
            ..c
        },
        &mut data,
    )
    .unwrap();
    assert_eq!(data.as_deref(), Some("/a/b"));
    config_parse_path_or_ignore(&ParseContext { rvalue: "-", ..c }, &mut data).unwrap();
    assert_eq!(data.as_deref(), Some("-"));
    config_parse_path_or_ignore(&ParseContext { rvalue: "", ..c }, &mut data).unwrap();
    assert_eq!(data, None);
    let r = config_parse_path_or_ignore(
        &ParseContext {
            rvalue: "relative",
            ltype: 1,
            ..c
        },
        &mut data,
    );
    assert_eq!(r, Err(Errno::ENOEXEC));
}
