//! `src/test/test-sigbus.c`

use sd_basic::tmpfile_util::open_tmpfile_unlinkable;
use std::os::fd::AsRawFd;

use super::*;

#[path = "../../../sd-basic/src/tests/in_child.rs"]
mod in_child;

/// In a process of its own: the pages are known to all threads, and a journal that another test reads aborts when it finds one that is not
/// in any of its files.
#[test]
fn pages_behind_the_end_of_a_file() {
    in_child::in_child(|| {
        sigbus_install();
        assert_eq!(sigbus_pop(), Ok(None));

        let size = page_size();
        let fd = open_tmpfile_unlinkable(None, nix::fcntl::OFlag::O_RDWR).unwrap();
        nix::unistd::ftruncate(&fd, (size * 8) as i64).unwrap();
        // SAFETY: a new mapping, which nobody else knows.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size * 16,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        let write = |at: usize| {
            // SAFETY: inside of the mapping. Where the file has ended the handler maps something else.
            unsafe { p.cast::<u8>().add(at).write_volatile(0xff) };
        };

        write(0);
        write(size);
        assert_eq!(sigbus_pop(), Ok(None));

        write(size * 8);
        write(size * 8 + 1);
        write(size * 10);
        let popped = [sigbus_pop(), sigbus_pop(), sigbus_pop()];
        let at = |page: usize| Ok(Some(p as usize + size * page));
        assert_eq!(popped, [at(8), at(10), Ok(None)]);

        // SAFETY: mapped above.
        unsafe { libc::munmap(p, size * 16) };
        sigbus_reset();
    });
}
