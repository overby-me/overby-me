use super::*;
use crate::socket_util::{socket_address_matches_fd, socket_address_parse_unix, socket_get_family};
use alone::alone;
use std::os::unix::fs::PermissionsExt;

#[path = "alone.rs"]
mod alone;

#[test]
fn listening_in_the_file_system() {
    // Because of the umask, and since a child that another test forks would keep the socket open.
    if !alone(module_path!(), "listening_in_the_file_system") {
        return;
    }
    let dir = crate::tmpfile_util::mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/a/b/sock");
    let mut a = socket_address_parse_unix(&path).unwrap();
    a.socket_type = libc::SOCK_STREAM;
    let options = SocketListenOptions {
        socket_mode: 0o640,
        directory_mode: 0o711,
        ..Default::default()
    };
    let first = socket_address_listen(&a, &options).unwrap();
    assert!(socket_address_matches_fd(&a, first.as_fd()));
    let mode = |p: &str| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o640);
    assert_eq!(mode(&format!("{dir}/a")), 0o711);
    // The next one takes over.
    let second = socket_address_listen(&a, &options).unwrap();
    let client = || socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0).unwrap();
    crate::socket_util::connect(client().as_fd(), &a.sockaddr).unwrap();
    drop(second);
    assert_eq!(
        crate::socket_util::connect(client().as_fd(), &a.sockaddr),
        Err(Errno::ECONNREFUSED)
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn listening_on_abstract_names_and_ports() {
    let mut a = socket_address_parse_unix(&format!("@test-listen-{}", std::process::id())).unwrap();
    a.socket_type = libc::SOCK_SEQPACKET;
    let _fd = socket_address_listen(&a, &SocketListenOptions::default()).unwrap();
    assert_eq!(
        socket_address_listen(&a, &SocketListenOptions::default()).err(),
        Some(Errno::EADDRINUSE)
    );

    if !socket_ipv6_is_supported() {
        return;
    }
    let mut a = crate::socket_netlink::socket_address_parse("[::1]:47113").unwrap();
    a.socket_type = libc::SOCK_DGRAM;
    let options = SocketListenOptions {
        only: SocketAddressBindIpv6Only::Ipv6Only,
        reuse_port: true,
        free_bind: true,
        ..Default::default()
    };
    let fd = match socket_address_listen(&a, &options) {
        Err(Errno::EADDRINUSE) => return,
        r => r.unwrap(),
    };
    assert_eq!(socket_get_family(fd.as_fd()), Ok(libc::AF_INET6));
    let only =
        crate::socket_util::getsockopt_int(fd.as_fd(), libc::IPPROTO_IPV6, libc::IPV6_V6ONLY);
    assert_eq!(only, Ok(1));
}
