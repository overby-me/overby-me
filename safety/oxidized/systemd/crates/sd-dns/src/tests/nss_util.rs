use super::*;

fn addresses() -> Vec<(IpAddr, u32)> {
    [("10.1.2.3", 0), ("fe80::1", 7), ("10.1.2.4", 0)]
        .map(|(a, i)| (a.parse().unwrap(), i))
        .to_vec()
}

fn ips() -> Vec<IpAddr> {
    addresses()
        .iter()
        .map(|(a, _)| *a)
        .filter(IpAddr::is_ipv4)
        .collect()
}

#[test]
fn addrtuples() {
    assert_eq!(size_of::<GaihAddrtuple>(), 40);
    let size = align(4) + 3 * 40;
    let mut memory = vec![0u64; size / 8];
    let p = memory.as_mut_ptr().cast::<c_char>();
    for backwards in [false, true] {
        // SAFETY: the buffer is as large as we say.
        unsafe {
            let short = fill_addrtuples("foo", &addresses(), backwards, p, size - 1);
            assert_eq!(short, Err(Failure::BufferTooSmall));
            let mut t = fill_addrtuples("foo", &addresses(), backwards, p, size).unwrap();
            for (address, scopeid) in addresses() {
                assert_eq!(CStr::from_ptr((*t).name).to_str(), Ok("foo"));
                assert_eq!(((*t).family, (*t).scopeid), (family_of(&address), scopeid));
                let mut expected = octets(&address);
                expected.resize(16, 0);
                let bytes: Vec<u8> = (*t).addr.iter().flat_map(|w| w.to_ne_bytes()).collect();
                assert_eq!(bytes, expected);
                t = (*t).next;
            }
            assert!(t.is_null());
        }
    }
}

#[test]
fn hostent() {
    let size = align(4) + align(3) + 2 * 8 + 2 * align(4) + 3 * 8;
    let mut memory = vec![0u64; size / 8 + 2];
    // SAFETY: the buffer is as large as we say.
    unsafe {
        let p = memory.as_mut_ptr().cast::<c_char>();
        let fill = |p, size| fill_hostent("foo", &["ba"], libc::AF_INET, &ips(), p, size);
        assert!(fill(p, size).is_ok());
        assert_eq!(fill(p, size - 1).err(), Some(Failure::BufferTooSmall));
        // Not aligned, for which glibc makes no promise.
        assert_eq!(fill(p.add(1), size).err(), Some(Failure::BufferTooSmall));
        let h = fill(p.add(1), size + 8).unwrap();
        assert_eq!((h.h_addrtype, h.h_length), (libc::AF_INET, 4));
        assert_eq!(CStr::from_ptr(*h.h_aliases).to_str(), Ok("ba"));
        assert!((*h.h_aliases.add(1)).is_null());
        assert_eq!(*(*h.h_addr_list.add(1)).cast::<[u8; 4]>(), [10, 1, 2, 4]);
        assert!((*h.h_addr_list.add(2)).is_null());
    }
}

#[test]
fn state_of_the_thread() {
    let blocked = |signal| {
        // SAFETY: the mask of this thread.
        unsafe {
            let mut mask = std::mem::zeroed();
            libc::sigprocmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask);
            libc::sigismember(&mask, signal) > 0
        }
    };
    let (mut errno, mut h_errno) = (1, 1);
    // SAFETY: all pointers are valid.
    unsafe {
        *libc::__errno_location() = 77;
        *__h_errno_location() = 78;
        let r = nss_entrypoint(&mut errno, &mut h_errno, || {
            assert!(blocked(libc::SIGCHLD) && !blocked(libc::SIGTERM));
            *libc::__errno_location() = 5;
            Ok(())
        });
        assert_eq!((r, errno, h_errno), (NssStatus::Success, 1, 0));
        assert_eq!((*libc::__errno_location(), *__h_errno_location()), (77, 0));
        assert!(!blocked(libc::SIGCHLD));

        // Usually errnop is the variable of the thread.
        let errnop = libc::__errno_location();
        let r = nss_entrypoint(errnop, &mut h_errno, || Err(Failure::BufferTooSmall));
        assert_eq!((r, *errnop), (NssStatus::TryAgain, libc::ERANGE));
        let r = nss_entrypoint(errnop, &mut h_errno, || Err(Failure::NotFound));
        assert_eq!((r, *errnop), (NssStatus::NotFound, libc::ERANGE));
    }
}

#[test]
fn panics_stay_here() {
    let (mut errno, mut h_errno) = (0, 0);
    // SAFETY: all pointers are valid.
    let r = unsafe { nss_entrypoint(&mut errno, &mut h_errno, || panic!("oops")) };
    assert_eq!((r, errno), (NssStatus::Unavail, libc::EIO));
}
