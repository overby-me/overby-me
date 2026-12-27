use sd_basic::socket_util::socketpair;

use super::*;

fn pair() -> (OwnedFd, OwnedFd) {
    socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0).unwrap()
}

/// Whether the other end is closed.
fn is_closed(fd: &OwnedFd) -> bool {
    matches!(
        nix::unistd::write(fd, b"x"),
        Err(Errno::ECONNREFUSED | Errno::ENOTCONN)
    )
}

#[test]
fn closed_when_the_reply_arrives() {
    let mut m = Manager::new_for_test();
    let (ours, server) = pair();
    manager_add_socket_to_graveyard(&mut m, ours).unwrap();
    assert_eq!(m.socket_graveyard.len(), 1);

    // Its time is not over.
    manager_socket_graveyard_process(&mut m);
    assert_eq!(m.socket_graveyard.len(), 1);

    assert!(!is_closed(&server));
    assert!(sd_event::run(&mut m, USEC_PER_SEC).unwrap());
    assert!(is_closed(&server));
    assert!(m.socket_graveyard.is_empty());
}

#[test]
fn the_oldest_makes_room() {
    let mut m = Manager::new_for_test();
    let servers: Vec<OwnedFd> = (0..SOCKET_GRAVEYARD_MAX + 2)
        .map(|_| {
            let (ours, server) = pair();
            manager_add_socket_to_graveyard(&mut m, ours).unwrap();
            server
        })
        .collect();
    assert_eq!(m.socket_graveyard.len(), SOCKET_GRAVEYARD_MAX);
    let closed: Vec<bool> = servers.iter().take(4).map(is_closed).collect();
    assert_eq!(closed, [true, true, false, false]);

    manager_socket_graveyard_clear(&mut m);
    assert!(m.socket_graveyard.is_empty());
    assert!(servers.iter().all(is_closed));
}
