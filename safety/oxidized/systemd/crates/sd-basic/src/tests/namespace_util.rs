use super::*;
use crate::capability_util::drop_capability;
use crate::process_util::{namespace_fork, namespace_fork_full, pidref_safe_fork};
use crate::socket_address::getpeercred;
use crate::socket_util::{receive_one_fd, send_one_fd};
use helpers::in_mount_namespace;
use nix::fcntl::open;
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};

#[path = "fs_helpers.rs"]
mod helpers;

fn open_path(p: &str) -> OwnedFd {
    open(p, OFlag::O_RDONLY | OFlag::O_CLOEXEC, Mode::empty()).unwrap()
}

/// `None` where we may not create user namespaces, which skips the rest of the test.
fn unless_forbidden<T>(r: Result<T>) -> Option<T> {
    match r {
        Err(
            e @ (Errno::EPERM | Errno::EACCES | Errno::EOPNOTSUPP | Errno::ENOSYS | Errno::ENOSPC),
        ) => {
            eprintln!("skipped, no user namespace to be had: {e}");
            None
        }
        r => Some(r.unwrap()),
    }
}

/// Runs the closure in a child and checks that it succeeds. For processes with a single test only.
fn in_fork(f: impl FnOnce()) {
    let flags = ForkFlags::LOG | ForkFlags::WAIT | ForkFlags::DEATHSIG_SIGKILL;
    if let ForkResult::Child(_) = pidref_safe_fork("test-ns", flags).unwrap() {
        exit_after(f);
    }
}

fn exit_after(f: impl FnOnce()) -> ! {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(r.is_err().into()) }
}

#[test]
fn fd_is_namespace_test() {
    let null = open_path("/dev/null");
    assert_eq!(fd_is_namespace(null.as_fd(), None), Ok(false));
    assert_eq!(
        fd_is_namespace(null.as_fd(), Some(NamespaceType::User)),
        Ok(false)
    );
    for info in &NAMESPACE_INFO {
        let fd = match namespace_open_by_type(info.kind) {
            Err(Errno::ENOPKG) => {
                eprintln!("{} skipped, not supported", info.proc_name);
                continue;
            }
            r => r.unwrap(),
        };
        assert_eq!(fd_is_namespace(fd.as_fd(), None), Ok(true));
        for other in &NAMESPACE_INFO {
            assert_eq!(
                fd_is_namespace(fd.as_fd(), Some(other.kind)),
                Ok(info.kind == other.kind)
            );
        }
    }
}

#[test]
fn is_our_namespace_test() {
    let userns = open_path("/proc/self/ns/user");
    let mntns = open_path("/proc/self/ns/mnt");
    let null = open_path("/dev/null");
    let check = |fd: &OwnedFd, kind| is_our_namespace(fd.as_fd(), kind);
    assert_eq!(check(&userns, NamespaceType::User), Ok(true));
    assert_eq!(check(&mntns, NamespaceType::Mount), Ok(true));
    assert_eq!(check(&null, NamespaceType::User), Err(Errno::EUCLEAN));
    assert_eq!(check(&userns, NamespaceType::Mount), Err(Errno::EUCLEAN));
    assert_eq!(check(&mntns, NamespaceType::User), Err(Errno::EUCLEAN));
}

#[test]
fn foreign_user_namespace() {
    in_mount_namespace(|| {
        let Some(foreign) = unless_forbidden(userns_acquire_empty()) else {
            return;
        };
        let foreign = foreign.as_fd();
        assert_eq!(
            fd_is_namespace(foreign, Some(NamespaceType::User)),
            Ok(true)
        );
        assert_eq!(
            fd_is_namespace(foreign, Some(NamespaceType::Mount)),
            Ok(false)
        );
        assert_eq!(is_our_namespace(foreign, NamespaceType::User), Ok(false));
        assert_eq!(
            is_our_namespace(foreign, NamespaceType::Mount),
            Err(Errno::EUCLEAN)
        );
    });
}

/// With and without `CAP_SYS_ADMIN`, both of which root of a user namespace can have.
#[test]
fn namespace_enter_without_mapping() {
    in_mount_namespace(|| {
        let flags = ForkFlags::NEW_USERNS
            | ForkFlags::NEW_MOUNTNS
            | ForkFlags::LOG
            | ForkFlags::FREEZE
            | ForkFlags::DEATHSIG_SIGKILL;
        let Some(r) = unless_forbidden(pidref_safe_fork("test-ns-enter-1", flags)) else {
            return;
        };
        let ForkResult::Parent(pidref) = r else {
            unreachable!()
        };
        let holder = KillOnDrop {
            pidref,
            signal: libc::SIGKILL,
        };
        let which =
            NamespaceSelection::MNTNS | NamespaceSelection::USERNS | NamespaceSelection::ROOT;
        let ns = pidref_namespace_open(&holder.pidref, which).unwrap();
        // It is still being set up, so whether root will be mapped cannot be told.
        assert_eq!(
            userns_has_root_mapping(ns.userns.as_ref().unwrap().as_fd()),
            Err(Errno::ENODATA)
        );
        // Nothing is mapped, so nobody can become root in it.
        in_fork(|| assert_eq!(namespace_enter(ns.borrow()), Err(Errno::EINVAL)));
        in_fork(|| {
            drop_capability(CAP_SYS_ADMIN).unwrap();
            assert_eq!(namespace_enter(ns.borrow()), Err(Errno::EINVAL));
        });
    });
}

/// Works without `CAP_SYS_ADMIN`, since there is no need for setns().
#[test]
fn namespace_enter_nothing() {
    in_mount_namespace(|| {
        in_fork(|| {
            drop_capability(CAP_SYS_ADMIN).unwrap();
            namespace_enter(NamespaceFds::default()).unwrap();
            let [user, mnt, pid, net] =
                ["user", "mnt", "pid", "net"].map(|n| open_path(&format!("/proc/self/ns/{n}")));
            let mut ns = NamespaceFds {
                userns: Some(user.as_fd()),
                ..Default::default()
            };
            namespace_enter(ns).unwrap();
            ns.mntns = Some(mnt.as_fd());
            ns.pidns = Some(pid.as_fd());
            ns.netns = Some(net.as_fd());
            namespace_enter(ns).unwrap();
        });
    });
}

#[test]
fn namespace_enter_mapped() {
    in_mount_namespace(|| {
        let keep = NamespaceEnterFlags::KEEP_UID_GID_IF_ROOT_UNMAPPED;
        for (id, flags, expected) in [
            (0, NamespaceEnterFlags::empty(), Ok(())),
            // Fails instead of silently keeping our identity.
            (1, NamespaceEnterFlags::empty(), Err(Errno::EINVAL)),
            (0, keep, Ok(())),
            (1, keep, Ok(())),
        ] {
            let map = format!("{id} 0 1");
            let Some(userns) = unless_forbidden(userns_acquire(&map, &map, true)) else {
                return;
            };
            let ns = NamespaceFds {
                userns: Some(userns.as_fd()),
                ..Default::default()
            };
            let fork_flags = ForkFlags::LOG | ForkFlags::WAIT | ForkFlags::DEATHSIG_SIGKILL;
            match namespace_fork_full(
                "test-ns-mapped",
                "test-ns-mapped-inner",
                &mut [],
                fork_flags,
                ns,
                flags,
            ) {
                Ok(ForkResult::Child(_)) => exit_after(|| {
                    assert_eq!(expected, Ok(()));
                    let uids = nix::unistd::getresuid().unwrap();
                    let gids = nix::unistd::getresgid().unwrap();
                    assert_eq!(
                        [uids.real, uids.effective, uids.saved].map(|u| u.as_raw()),
                        [id; 3]
                    );
                    assert_eq!(
                        [gids.real, gids.effective, gids.saved].map(|g| g.as_raw()),
                        [id; 3]
                    );
                }),
                r => assert_eq!(r.map(drop), expected, "{id} {flags:?}"),
            }
        }
    });
}

/// Needs the privilege to map others than ourselves, which in a user namespace with a single ID
/// there is not. So this only does something as root.
#[test]
fn namespace_enter_peercred() {
    in_mount_namespace(|| {
        let (uid, gid) = (1, 2);
        let r = userns_acquire(&format!("0 {uid} 1"), &format!("0 {gid} 1"), true);
        let Some(userns) = unless_forbidden(r) else {
            return;
        };
        let (receiver, sender) = socketpair(
            AddressFamily::Unix,
            SockType::Datagram,
            None,
            SockFlag::SOCK_CLOEXEC,
        )
        .unwrap();
        let ns = NamespaceFds {
            userns: Some(userns.as_fd()),
            ..Default::default()
        };
        let flags = ForkFlags::LOG | ForkFlags::WAIT | ForkFlags::DEATHSIG_SIGKILL;
        if let ForkResult::Child(_) =
            namespace_fork("test-ns-peercred", "test-ns-inner", flags, ns).unwrap()
        {
            exit_after(|| {
                let flags = SockFlag::SOCK_CLOEXEC;
                let pair = socketpair(AddressFamily::Unix, SockType::Stream, None, flags).unwrap();
                send_one_fd(sender.as_fd(), pair.0.as_fd(), 0).unwrap();
            });
        }
        let ucred = getpeercred(receive_one_fd(receiver.as_fd(), 0).unwrap().as_fd()).unwrap();
        assert_eq!((ucred.uid, ucred.gid), (uid, gid));
    });
}

#[test]
fn namespace_fork_death_signals() {
    in_mount_namespace(|| {
        let own = open_path("/proc/self/ns/mnt");
        let ns = NamespaceFds {
            mntns: Some(own.as_fd()),
            ..Default::default()
        };
        for signal in [
            ForkFlags::DEATHSIG_SIGTERM,
            ForkFlags::DEATHSIG_SIGINT,
            ForkFlags::DEATHSIG_SIGKILL,
        ] {
            let flags = ForkFlags::LOG | ForkFlags::WAIT | signal;
            if let ForkResult::Child(_) =
                namespace_fork("test-ns-signal", "test-ns-inner", flags, ns).unwrap()
            {
                exit_after(|| ());
            }
        }
    });
}

#[test]
fn namespace_fork_closing_all_fds() {
    in_mount_namespace(|| {
        let own = open_path("/proc/self/ns/mnt");
        let ns = NamespaceFds {
            mntns: Some(own.as_fd()),
            ..Default::default()
        };
        let flags = ForkFlags::LOG
            | ForkFlags::WAIT
            | ForkFlags::DEATHSIG_SIGKILL
            | ForkFlags::CLOSE_ALL_FDS;
        if let ForkResult::Child(_) =
            namespace_fork("test-ns-close", "test-ns-inner", flags, ns).unwrap()
        {
            exit_after(|| ());
        }
    });
}

#[test]
fn clone_flags_and_ranges() {
    for info in &NAMESPACE_INFO {
        assert_eq!(
            clone_flag_to_namespace_type(info.clone_flag as u64),
            Some(info.kind)
        );
        assert_eq!(info.kind.info().kind, info.kind);
    }
    assert_eq!(clone_flag_to_namespace_type(0), None);
    assert_eq!(
        clone_flag_to_namespace_type((libc::CLONE_NEWNS | libc::CLONE_NEWNET) as u64),
        None
    );
    // Root of a user namespace may be nobody's UID, and a range must not end beyond the last UID.
    assert!(userns_shift_range_valid(0, 0x10000));
    assert!(!userns_shift_range_valid(0, 0));
    assert!(!userns_shift_range_valid(u32::MAX - 1, 0x10000));
}
