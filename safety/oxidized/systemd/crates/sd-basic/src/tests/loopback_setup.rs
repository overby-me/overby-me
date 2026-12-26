use super::*;
use helpers::in_mount_namespace;
use nix::sched::{CloneFlags, unshare};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

#[path = "fs_helpers.rs"]
mod helpers;

#[test]
fn loopback_addresses_can_be_used() {
    in_mount_namespace(|| {
        // A network of its own, in which nothing is up yet.
        unshare(CloneFlags::CLONE_NEWNET).unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let connect = || {
            TcpStream::connect(l.local_addr().unwrap())
                .map(drop)
                .map_err(|e| e.raw_os_error())
        };
        assert_eq!(connect(), Err(Some(libc::ENETUNREACH)));
        loopback_setup().unwrap();
        assert_eq!(connect(), Ok(()));
        if std::path::Path::new("/proc/net/if_inet6").exists() {
            // The kernel makes the address usable a moment after the interface is up.
            let deadline = Instant::now() + Duration::from_secs(5);
            while let Err(e) = TcpListener::bind("[::1]:0") {
                assert!(
                    e.raw_os_error() == Some(libc::EADDRNOTAVAIL) && Instant::now() < deadline,
                    "{e}"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        // Again, when there is nothing left to do.
        loopback_setup().unwrap();
    });
}
