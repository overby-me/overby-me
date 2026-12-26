use super::*;
use crate::pidref::pidref_wait_for_terminate;
use std::os::fd::AsFd;

#[path = "in_child.rs"]
mod in_child;
use in_child::in_child;

/// How often to look every 10 ms. A minute, since the load can be high when all tests are run at once.
const ATTEMPTS: u32 = 6000;

fn wait_fd_closed(fd: RawFd) {
    for _ in 0..ATTEMPTS {
        // SAFETY: plain query.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("still open");
}

#[test]
fn syncing_children_can_be_waited_for() {
    in_child(|| {
        let f = std::fs::File::open("/dev/null").unwrap();
        let pidref = asynchronous_fsync(f.as_fd()).unwrap();
        let status = pidref_wait_for_terminate(&pidref).unwrap();
        assert_eq!((status.code, status.status), (libc::CLD_EXITED, 0));
    });
}

/// In a process of its own, since the numbers of closed descriptors get reused by other tests.
#[test]
fn close_happens_in_the_background() {
    in_child(|| {
        let open = || OwnedFd::from(std::fs::File::open("/dev/null").unwrap());
        let fd = open();
        let raw = fd.as_raw_fd();
        asynchronous_close(fd);
        wait_fd_closed(raw);
        crate::process_util::make_reaper_process(true).unwrap();
        let fds = [open(), open()];
        let raw = fds.each_ref().map(|fd| fd.as_raw_fd());
        asynchronous_close_many(fds);
        raw.into_iter().for_each(wait_fd_closed);
    });
}

#[test]
fn trees_are_removed_in_the_background() {
    in_child(|| {
        let dir = crate::tmpfile_util::mkdtemp_malloc(None).unwrap();
        std::fs::write(format!("{dir}/somefile"), "").unwrap();
        asynchronous_rm_rf(&dir, RemoveFlags::ROOT | RemoveFlags::PHYSICAL).unwrap();
        for _ in 0..ATTEMPTS {
            if !std::fs::exists(&dir).unwrap() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("still there");
    });
}
