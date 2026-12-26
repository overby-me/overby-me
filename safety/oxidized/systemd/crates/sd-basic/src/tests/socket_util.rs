use super::*;
use std::io::{Read, Write};

#[test]
fn interface_names() {
    use IfnameValidFlags as F;
    for s in ["foo", "eth0", "a99", "99a", "foo.bar", "xxxxxxxxxxxxxxx"] {
        assert!(ifname_valid(s), "{s}");
    }
    for s in [
        "0",
        "99",
        "",
        " ",
        " foo",
        "bar\n",
        ".",
        "..",
        "x:y",
        "xxxxxxxxxxxxxxxx",
        "all",
        "default",
        "99999999999",
    ] {
        assert!(!ifname_valid(s), "{s}");
    }
    assert!(ifname_valid_full("xxxxxxxxxxxxxxxx", F::ALTERNATIVE));
    assert!(!ifname_valid_full("999", F::ALTERNATIVE));
    assert!(ifname_valid_full("999", F::ALTERNATIVE | F::NUMERIC));
    assert!(!ifname_valid_full("0", F::ALTERNATIVE | F::NUMERIC));
    assert!(ifname_valid_full("all", F::SPECIAL));
}

fn pair(socket_type: i32) -> (OwnedFd, OwnedFd) {
    socketpair(libc::AF_UNIX, socket_type | libc::SOCK_CLOEXEC, 0).unwrap()
}

fn file(contents: &str) -> OwnedFd {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "test-socket-util-{}-{:x}",
        std::process::id(),
        random_u64()
    ));
    std::fs::File::create(&path)
        .unwrap()
        .write_all(contents.as_bytes())
        .unwrap();
    let f = std::fs::File::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    f.into()
}

fn read(fd: OwnedFd) -> String {
    let mut s = String::new();
    std::fs::File::from(fd).read_to_string(&mut s).unwrap();
    s
}

const DONTWAIT: i32 = libc::MSG_DONTWAIT;

#[test]
fn one_descriptor_and_data() {
    let (a, b) = pair(libc::SOCK_DGRAM);
    let mut buf = [0; 64];

    send_one_fd(b.as_fd(), file("contents").as_fd(), DONTWAIT).unwrap();
    let (n, fd) = receive_one_fd_iov(a.as_fd(), &mut buf, DONTWAIT).unwrap();
    assert_eq!(n, 0);
    assert_eq!(read(fd.unwrap()), "contents");

    send_one_fd_iov(
        b.as_fd(),
        Some(file("in the file").as_fd()),
        b"on the wire",
        DONTWAIT,
    )
    .unwrap();
    let (n, fd) = receive_one_fd_iov(a.as_fd(), &mut buf, DONTWAIT).unwrap();
    assert_eq!(&buf[..n], b"on the wire");
    assert_eq!(read(fd.unwrap()), "in the file");

    send_one_fd_iov(b.as_fd(), None, b"no fd", DONTWAIT).unwrap();
    let (n, fd) = receive_one_fd_iov(a.as_fd(), &mut buf, DONTWAIT).unwrap();
    assert_eq!(&buf[..n], b"no fd");
    assert!(fd.is_none());

    assert_eq!(
        send_one_fd_iov_sa(b.as_fd(), None, None, None, DONTWAIT),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        receive_one_fd_iov(a.as_fd(), &mut buf, DONTWAIT).err(),
        Some(Errno::EAGAIN)
    );
    send_one_fd_iov(b.as_fd(), None, b"", DONTWAIT).unwrap();
    assert_eq!(
        receive_one_fd_iov(a.as_fd(), &mut buf, DONTWAIT).err(),
        Some(Errno::EIO)
    );

    send_one_fd(b.as_fd(), file("again").as_fd(), DONTWAIT).unwrap();
    assert_eq!(read(receive_one_fd(a.as_fd(), DONTWAIT).unwrap()), "again");
}

#[test]
fn received_messages_must_fit() {
    let (a, b) = pair(libc::SOCK_DGRAM);
    let mut buf = [0; 4];
    let f = file("x");
    let send = || {
        sendmsg_fds(
            b.as_fd(),
            &[b"ab", b"cde"],
            &[f.as_fd(), f.as_fd(), f.as_fd()],
            None,
            DONTWAIT,
        )
    };
    assert_eq!(send(), Ok(5));
    assert_eq!(next_datagram_size_fd(a.as_fd()), Ok(5));
    let space = cmsg_space(3 * size_of::<RawFd>());
    assert_eq!(
        recvmsg_safe(a.as_fd(), &mut buf, space, DONTWAIT).err(),
        Some(Errno::EXFULL)
    );
    send().unwrap();
    let mut buf = [0; 8];
    assert_eq!(
        recvmsg_safe(a.as_fd(), &mut buf, cmsg_space(4), DONTWAIT).err(),
        Some(Errno::ECHRNG)
    );
    send().unwrap();
    let m = recvmsg_safe(
        a.as_fd(),
        &mut buf,
        space,
        DONTWAIT | libc::MSG_CMSG_CLOEXEC,
    )
    .unwrap();
    assert_eq!((m.size, m.fds.len()), (5, 3));
    assert_eq!(&buf[..5], b"abcde");
}

#[test]
fn credentials_arrive_as_control_messages() {
    let (a, b) = pair(libc::SOCK_DGRAM);
    setsockopt_int(a.as_fd(), libc::SOL_SOCKET, libc::SO_PASSCRED, 1).unwrap();
    send_one_fd_iov(b.as_fd(), None, b"x", 0).unwrap();
    let m = recvmsg_safe(
        a.as_fd(),
        &mut [0; 8],
        cmsg_space(size_of::<libc::ucred>()),
        DONTWAIT,
    )
    .unwrap();
    assert_eq!(m.ucred().unwrap().pid, std::process::id() as i32);
    assert!(m.timeval().is_none());
}

#[test]
fn peers_are_ourselves() {
    let (a, _b) = pair(libc::SOCK_STREAM);
    let ucred = getpeercred(a.as_fd()).unwrap();
    assert_eq!(ucred.pid, std::process::id() as i32);
    assert_eq!(ucred.uid, nix::unistd::getuid().as_raw());
    assert_eq!(ucred.gid, nix::unistd::getgid().as_raw());
    let mut ours: Vec<u32> = nix::unistd::getgroups()
        .unwrap()
        .into_iter()
        .map(|g| g.as_raw())
        .collect();
    let mut theirs = getpeergroups(a.as_fd()).unwrap();
    ours.sort_unstable();
    theirs.sort_unstable();
    assert_eq!(ours, theirs);
    let me = crate::pidref::pidref_set_self().unwrap();
    assert!(getpeerpidref(a.as_fd()).unwrap() == me);
    assert!(getpeerpidref(a.as_fd()).unwrap() != pidref_set_pid(1).unwrap());
    assert!(
        getpeername_pretty(a.as_fd(), true)
            .unwrap()
            .starts_with("PID ")
    );
    assert!(socket_get_cookie(a.as_fd()).unwrap() > 0);
    assert_eq!(socket_get_family(a.as_fd()), Ok(libc::AF_UNIX));
}

#[test]
fn pending_connections_are_flushed() {
    let new = |t| {
        socket(
            libc::AF_UNIX,
            t | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
        .unwrap()
    };
    for (kind, can_listen) in [
        (libc::SOCK_STREAM, true),
        (libc::SOCK_DGRAM, false),
        (libc::SOCK_SEQPACKET, true),
    ] {
        let listener = new(kind);
        let l = listener.as_fd();
        assert_eq!(flush_accept(l), Err(Errno::ENOTTY));
        bind(l, &Sockaddr::Unix(Vec::new())).unwrap();
        assert_eq!(flush_accept(l), Err(Errno::ENOTTY));
        // SAFETY: plain system call.
        assert_eq!(
            unsafe { libc::listen(l.as_raw_fd(), SOMAXCONN_DELUXE) } == 0,
            can_listen
        );
        assert_eq!(flush_accept(l).is_ok(), can_listen);
        let client = new(kind);
        connect(client.as_fd(), &getsockname(l).unwrap()).unwrap();
        assert_eq!(flush_accept(l).is_ok(), can_listen);
        if can_listen {
            assert_eq!(fd_wait_for_event(l, libc::POLLIN, 0), Ok(0));
        }
    }
}

#[test]
fn long_paths_are_reachable() {
    let dir = std::env::temp_dir().join(format!("{:a<110}{:x}", "", random_u64()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("sock").to_str().unwrap().to_string();
    assert_eq!(sockaddr_un_set_path(&path), Err(Errno::ENAMETOOLONG));

    let link = std::env::temp_dir().join(format!("s{:x}", random_u64()));
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    let short = sockaddr_un_set_path(link.join("sock").to_str().unwrap()).unwrap();
    let new = || socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0).unwrap();
    let server = new();
    bind(server.as_fd(), &short).unwrap();
    // SAFETY: plain system call.
    Errno::result(unsafe { libc::listen(server.as_raw_fd(), 4) }).unwrap();
    std::fs::remove_file(&link).unwrap();

    assert_eq!(connect(new().as_fd(), &short), Err(Errno::ENOENT));
    connect_unix_path(new().as_fd(), crate::fd_util::AT_FDCWD, &path).unwrap();
    connect_unix_path(new().as_fd(), crate::fd_util::XAT_FDROOT, &path).unwrap();
    let dir_fd = std::fs::File::open(&dir).unwrap();
    connect_unix_path(new().as_fd(), dir_fd.as_fd(), "sock").unwrap();
    assert_eq!(
        connect_unix_path(new().as_fd(), dir_fd.as_fd(), "nope"),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        connect_unix_path(new().as_fd(), dir_fd.as_fd(), ""),
        Err(Errno::EINVAL)
    );

    let a = SocketAddress {
        sockaddr: Sockaddr::Unix(path.clone().into_bytes()),
        socket_type: 0,
        protocol: 0,
    };
    assert_eq!(socket_address_unlink(&a), Ok(true));
    assert_eq!(socket_address_unlink(&a), Err(Errno::ENOENT));
    std::fs::remove_dir(&dir).unwrap();
}

#[test]
fn priorities_follow_the_precedence_bits() {
    let expected = [0, 2, 4, 4, 6, 6, 7, 7];
    for tos in 0..=255u8 {
        assert_eq!(tos_to_priority(tos), expected[usize::from(tos >> 5)]);
    }
}

#[test]
fn buffers_grow() {
    let (a, _b) = pair(libc::SOCK_STREAM);
    let get = || getsockopt_int(a.as_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF).unwrap();
    assert_eq!(fd_set_sndbuf(a.as_fd(), 8192, false), Ok(true));
    assert_eq!(get(), 16384);
    assert_eq!(fd_inc_sndbuf(a.as_fd(), 4096), Ok(false));
    assert_eq!(fd_inc_sndbuf(a.as_fd(), 16384), Ok(true));
    assert_eq!(get(), 32768);
    assert_eq!(
        fd_set_rcvbuf(a.as_fd(), usize::MAX, false),
        Err(Errno::ERANGE)
    );
}

#[test]
fn tos_names() {
    assert_eq!(ip_tos_from_string("low-delay"), Ok(16));
    assert_eq!(ip_tos_from_string("255"), Ok(255));
    assert_eq!(ip_tos_from_string("256"), Err(Errno::EINVAL));
    assert_eq!(ip_tos_to_string_alloc(2).unwrap(), "low-cost");
    assert_eq!(ip_tos_to_string_alloc(3).unwrap(), "3");
}

#[test]
fn queries_that_depend_on_the_machine() {
    let _ = socket_ipv6_is_supported();
    assert_eq!(
        socket_xattr_supported().unwrap(),
        socket_xattr_supported().unwrap()
    );
    let nl = socket(
        libc::AF_NETLINK,
        libc::SOCK_RAW | libc::SOCK_CLOEXEC,
        libc::NETLINK_ROUTE,
    )
    .unwrap();
    assert!(netlink_socket_get_multicast_groups(nl.as_fd()).is_ok());
    assert!(socket_ioctl_fd().is_ok());
}
