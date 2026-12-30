use super::*;
use std::fs::File;

// Some tests take over or close all descriptors of the process.
#[path = "in_child.rs"]
mod in_child;
use in_child::in_child;

fn dev_null() -> OwnedFd {
    File::open("/dev/null").unwrap().into()
}

fn flags(fd: RawFd) -> i32 {
    // SAFETY: plain query.
    unsafe { libc::fcntl(fd, libc::F_GETFD) }
}

#[test]
fn fill_filters_by_cloexec() {
    in_child(|| {
        let fd = dev_null().into_raw_fd();
        let set = FdSet::new_fill(None).unwrap();
        assert!(set.contains(fd));
        drop(set);
        assert_eq!(flags(fd), -1);

        let fd = dev_null().into_raw_fd();
        let set = FdSet::new_fill(Some(false)).unwrap();
        assert!(!set.contains(fd));
        drop(set);
        assert!(flags(fd) >= 0);

        let set = FdSet::new_fill(Some(true)).unwrap();
        assert!(set.contains(fd));
        drop(set);
        assert_eq!(flags(fd), -1);

        let fd = dev_null();
        fd_cloexec(fd.as_fd(), false).unwrap();
        let fd = fd.into_raw_fd();
        let set = FdSet::new_fill(Some(true)).unwrap();
        assert!(!set.contains(fd));
        drop(set);
        assert!(flags(fd) >= 0);

        let set = FdSet::new_fill(Some(false)).unwrap();
        assert!(set.contains(fd));
        assert!(flags(fd) & libc::FD_CLOEXEC != 0);
        drop(set);
        assert_eq!(flags(fd), -1);
    });
}

#[test]
fn put_dup_adds_a_copy() {
    let fd = dev_null();
    let mut set = FdSet::new();
    let copy = set.put_dup(fd.as_fd()).unwrap();
    assert_ne!(copy, fd.as_raw_fd());
    assert!(set.contains(copy));
    assert!(!set.contains(fd.as_raw_fd()));
}

#[test]
fn cloexec_applies_to_members() {
    let mut set = FdSet::new();
    let fd = set.put(dev_null());
    set.cloexec(false).unwrap();
    assert_eq!(flags(fd) & libc::FD_CLOEXEC, 0);
    set.cloexec(true).unwrap();
    assert_ne!(flags(fd) & libc::FD_CLOEXEC, 0);
}

#[test]
fn close_others_keeps_members() {
    in_child(|| {
        let fd = dev_null();
        let mut set = FdSet::new();
        let copy = set.put_dup(fd.as_fd()).unwrap();
        let fd = fd.into_raw_fd();
        // SAFETY: nobody else has any in this process.
        unsafe { set.close_others() }.unwrap();
        assert_eq!(flags(fd), -1);
        assert!(flags(copy) >= 0);
    });
}

#[test]
fn removed_members_stay_open() {
    let mut set = FdSet::new();
    let fd = set.put(dev_null());
    let owned = set.remove(fd).unwrap();
    assert!(!set.contains(fd));
    assert_eq!(set.remove(fd).err(), Some(Errno::ENOENT));
    drop(set);
    assert!(flags(owned.as_raw_fd()) >= 0);
}

#[test]
fn steal_first_empties_the_set() {
    let mut set: FdSet = (0..4).map(|_| dev_null()).collect();
    assert_eq!(set.len(), 4);
    let first = set.iter().next().unwrap();
    assert_eq!(set.steal_first().unwrap().as_raw_fd(), first);
    assert_eq!(set.to_array().len(), 3);
    while set.steal_first().is_some() {}
    assert!(set.is_empty());
}

#[test]
fn try_clone_duplicates_every_member() {
    let set: FdSet = (0..3).map(|_| dev_null()).collect();
    let copy = set.try_clone().unwrap();
    assert_eq!(copy.len(), 3);
    assert!(copy.iter().all(|fd| !set.contains(fd)));
}
