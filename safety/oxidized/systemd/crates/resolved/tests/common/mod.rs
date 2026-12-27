//! A network namespace of our own, for programs that talk to servers of theirs on the loopback interface.

// Not every program needs all of this.
#[allow(dead_code)]
pub mod tls;

use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};

use sd_basic::log::{LOG_DEBUG, log_set_max_level, log_setup};
use sd_basic::{Errno, Result, log_info};

/// First in a child, since there is no way back if something does not work in the namespaces.
fn try_isolate_network() -> Result {
    let flags = libc::CLONE_NEWUSER | libc::CLONE_NEWNET;
    let exe = std::env::current_exe().unwrap();
    let directory = std::ffi::CString::new(exe.parent().unwrap().to_str().unwrap()).unwrap();
    // SAFETY: there is one thread only, and the child just calls functions that are safe after fork().
    let works = unsafe {
        let pid = Errno::result(libc::fork())?;
        if pid == 0 {
            let ok = libc::unshare(flags) >= 0 && libc::access(directory.as_ptr(), libc::F_OK) >= 0;
            libc::_exit(i32::from(!ok));
        }
        let mut status = 0;
        Errno::result(libc::waitpid(pid, &raw mut status, 0))?;
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    };
    if !works {
        log_info!("Can't create user and network ns, running on host");
        return Ok(());
    }

    // SAFETY: as above. The request has the name of an interface.
    unsafe {
        Errno::result(libc::unshare(flags))?;
        let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
        let fd = Errno::result(libc::socket(libc::AF_INET, kind, 0))?;
        let mut req: libc::ifreq = std::mem::zeroed();
        req.ifr_name[..2].copy_from_slice(&[b'l' as _, b'o' as _]);
        let r = Errno::result(libc::ioctl(fd, libc::SIOCGIFFLAGS, &raw mut req)).and_then(|_| {
            assert!(i32::from(req.ifr_ifru.ifru_flags) & libc::IFF_LOOPBACK != 0);
            req.ifr_ifru.ifru_flags |= libc::IFF_UP as i16;
            Errno::result(libc::ioctl(fd, libc::SIOCSIFFLAGS, &raw const req))
        });
        libc::close(fd);
        r.map(drop)
    }
}

/// What the test is about does not work here.
pub fn skip(reason: &str) -> ! {
    eprintln!("skipped: {reason}");
    std::process::exit(0)
}

/// To be called first, while there is one thread only. Returns false if the tests are only to be listed.
pub fn set_up() -> bool {
    if std::env::args().skip(1).any(|a| a == "--list") {
        return false;
    }
    log_setup();
    log_set_max_level(LOG_DEBUG);
    match try_isolate_network() {
        Err(Errno::EPERM | Errno::EACCES) => skip("lacking privileges"),
        r => r.unwrap(),
    }
    true
}

/// Free for TCP right now, and most likely for UDP as well.
pub fn free_address() -> SocketAddrV4 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, listener.local_addr().unwrap().port())
}
