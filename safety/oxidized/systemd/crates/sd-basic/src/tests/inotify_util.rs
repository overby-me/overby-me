use super::*;
use crate::log::LOG_DEBUG;
use std::os::fd::AsFd;

#[test]
fn events_of_a_directory() {
    let dir = crate::tmpfile_util::mkdtemp_malloc(None).unwrap();
    let fd = inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC).unwrap();
    let wd = inotify_add_watch(fd.as_fd(), &dir, libc::IN_CREATE | libc::IN_DELETE).unwrap();
    let dfd = std::fs::File::open(&dir).unwrap();
    assert_eq!(
        inotify_add_watch_fd(fd.as_fd(), dfd.as_fd(), libc::IN_CREATE | libc::IN_DELETE),
        Ok(wd)
    );

    std::fs::write(format!("{dir}/a"), "").unwrap();
    std::fs::remove_file(format!("{dir}/a")).unwrap();
    let mut buffer = [0; INOTIFY_EVENT_MAX];
    let n = nix::unistd::read(&fd, &mut buffer).unwrap();
    let seen = |b| {
        inotify_events(b, LOG_DEBUG)
            .map(|e| (e.wd, e.mask, e.name.to_vec()))
            .collect::<Vec<_>>()
    };
    let expected = [
        (wd, libc::IN_CREATE, b"a".to_vec()),
        (wd, libc::IN_DELETE, b"a".to_vec()),
    ];
    assert_eq!(seen(&buffer[..n]), expected);
    // The second event is incomplete.
    assert_eq!(seen(&buffer[..n - 1]), expected[..1]);

    assert_eq!(
        inotify_add_watch(fd.as_fd(), &format!("{dir}/a"), libc::IN_CREATE),
        Err(Errno::ENOENT)
    );
    std::fs::remove_dir(&dir).unwrap();
}
