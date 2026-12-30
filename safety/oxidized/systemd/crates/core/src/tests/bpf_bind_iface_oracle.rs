//! Sockets in two cgroups, one with upstream's program and one with ours, belong to the same interface.

use bpf_oracle::Object;
use std::net::UdpSocket;
use std::os::fd::{AsRawFd, BorrowedFd};

use super::*;
use crate::bpf_test_util::TestCgroup;

fn interface_of(socket: BorrowedFd<'_>) -> i32 {
    let mut ifindex = 0;
    let mut size = 4;
    // SAFETY: a number of this size.
    let r = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_BINDTOIFINDEX,
            (&raw mut ifindex).cast(),
            &raw mut size,
        )
    };
    assert_eq!(r, 0);
    ifindex
}

#[test]
#[ignore = "needs root, a kernel of its own, $PRISTINE and $LIBBPF"]
fn binds_as_upstream() {
    let cgroups = TestCgroup::pair("bind-iface");
    // The program does not ask whether there is such an interface.
    for ifindex in [0, 1, 2, 1000, i32::MAX] {
        let ours = load_program(ifindex).unwrap();
        let theirs = Object::open("libsystemd-core-262.so", &["sd_bind_interface"]);
        theirs.set_initial_value(".rodata", &ifindex.to_ne_bytes());
        let theirs = theirs.load();
        let _links = [ours.as_fd(), theirs.program_fd("sd_bind_interface")]
            .into_iter()
            .zip(&cgroups)
            .map(|(p, c)| {
                bpf_program_attach_cgroup(p, c.open().as_fd(), BPF_CGROUP_INET_SOCK_CREATE).unwrap()
            })
            .collect::<Vec<_>>();
        let interfaces = cgroups.each_ref().map(|c| {
            c.join();
            // SAFETY: only numbers.
            let fd =
                unsafe { libc::socket(libc::AF_INET6, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
            // SAFETY: a new descriptor.
            let socket = unsafe { <UdpSocket as std::os::fd::FromRawFd>::from_raw_fd(fd) };
            interface_of(socket.as_fd())
        });
        assert_eq!(interfaces, [ifindex; 2]);
    }
}
