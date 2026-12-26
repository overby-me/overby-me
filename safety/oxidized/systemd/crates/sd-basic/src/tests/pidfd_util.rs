use super::*;

#[path = "alone.rs"]
mod alone;
use alone::{alone, forked};

#[test]
fn a_pidfd_knows_its_process() {
    let own = getpid_cached();
    let fd = pidfd_open(own, 0).unwrap();
    assert_eq!(pidfd_get_pid(fd.as_fd()), Ok(own));
    assert_eq!(pidfd_get_pid_fdinfo(fd.as_fd()), Ok(own));
    assert_eq!(pidfd_verify_pid(fd.as_fd(), own), Ok(()));
    assert_eq!(pidfd_verify_pid(fd.as_fd(), own + 1), Err(Errno::ESRCH));
    let kernel_6_13 = |r: Result<u32>, expected: u32| match r {
        Err(Errno::EOPNOTSUPP) => {}
        r => assert_eq!(r, Ok(expected)),
    };
    kernel_6_13(pidfd_get_uid(fd.as_fd()), nix::unistd::getuid().as_raw());
    kernel_6_13(
        pidfd_get_ppid(fd.as_fd()).map(|p| p as u32),
        nix::unistd::getppid().as_raw() as u32,
    );

    let null = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(pidfd_get_pid_fdinfo(null.as_fd()), Err(Errno::ENOTTY));
}

#[test]
fn a_reaped_process_has_no_pid() {
    if !alone(module_path!(), "a_reaped_process_has_no_pid") {
        return;
    }
    // SAFETY: the child exits right away.
    let pid = Errno::result(unsafe { libc::fork() }).unwrap();
    if pid == 0 {
        unsafe { libc::_exit(0) }
    }
    let fd = pidfd_open(pid, 0).unwrap();
    assert_eq!(pidfd_get_pid(fd.as_fd()), Ok(pid));
    crate::pidref::waitid_status(libc::P_PID, pid as libc::id_t, 0).unwrap();
    assert_eq!(pidfd_get_pid(fd.as_fd()), Err(Errno::ESRCH));
    assert_eq!(pidfd_get_pid_fdinfo(fd.as_fd()), Err(Errno::ESRCH));
    assert_eq!(pidfd_open(pid, 0).err(), Some(Errno::ESRCH));
}

#[test]
fn inode_numbers_are_unique_even_for_pid_1() {
    if !alone(module_path!(), "inode_numbers_are_unique_even_for_pid_1") {
        return;
    }
    let own = match pidfd_get_inode_id_self_cached() {
        Err(Errno::EOPNOTSUPP) => return,
        r => r.unwrap(),
    };
    assert_eq!(pidfd_get_inode_id_self_cached(), Ok(own));
    assert_eq!(
        pidfd_get_inode_id(pidfd_open(getpid_cached(), 0).unwrap().as_fd()),
        Ok(own)
    );

    forked(move || {
        // The cache goes by the PID, which is another one here.
        assert_ne!(pidfd_get_inode_id_self_cached().unwrap(), own);
        use nix::sched::{CloneFlags, unshare};
        if unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWPID).is_err() {
            return;
        }
        forked(|| {
            assert_eq!(getpid_cached(), 1);
            let first = pidfd_get_inode_id_self_cached().unwrap();
            // PID 1 again, in a nested namespace.
            let nested =
                crate::process_util::raw_clone(libc::SIGCHLD | libc::CLONE_NEWPID).unwrap();
            if nested == 0 {
                let differs = getpid_cached() == 1
                    && pidfd_get_inode_id_self_cached().is_ok_and(|id| id != first);
                // SAFETY: a child must not run the exit handlers of its parent.
                unsafe { libc::_exit(if differs { 0 } else { 1 }) }
            }
            let status = crate::pidref::waitid_status(libc::P_PID, nested as libc::id_t, 0)
                .unwrap()
                .unwrap();
            assert_eq!((status.code, status.status), (libc::CLD_EXITED, 0));
        });
    });
}

#[test]
fn supported_information_is_what_the_kernel_returns() {
    let basic = PIDFD_INFO_PID | PIDFD_INFO_CREDS | PIDFD_INFO_CGROUPID;
    match pidfd_info_mask_is_supported(basic) {
        // Older than 6.13.
        Err(Errno::EOPNOTSUPP) => return,
        r => assert_eq!(r, Ok(true)),
    }
    assert_eq!(pidfd_info_mask_is_supported(1 << 63), Ok(false));
    let fd = pidfd_open(getpid_cached(), 0).unwrap();
    let info = pidfd_get_info(fd.as_fd(), basic).unwrap();
    assert_eq!(info.mask & basic, basic);
    assert_eq!(info.tgid as i32, getpid_cached());
}

#[test]
fn namespaces_are_opened_through_the_pidfd() {
    let fd = pidfd_open(getpid_cached(), 0).unwrap();
    match pidfd_get_namespace(fd.as_fd(), PidfdNamespace::Uts) {
        // Older than 6.11.
        Err(Errno::EOPNOTSUPP) => {}
        r => {
            let own = std::fs::File::open("/proc/self/ns/uts").unwrap();
            assert_eq!(
                crate::stat_util::fd_inode_same(r.unwrap().as_fd(), own.as_fd()),
                Ok(true)
            );
        }
    }
}
