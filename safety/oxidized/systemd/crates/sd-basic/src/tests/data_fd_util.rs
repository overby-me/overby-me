use super::*;
use crate::memfd_util::memfd_new_and_seal;
use std::io::{Read, Write};

fn contents(fd: OwnedFd) -> Vec<u8> {
    let mut v = Vec::new();
    std::fs::File::from(fd).read_to_end(&mut v).unwrap();
    v
}

#[test]
fn small_files_are_copied_into_memory() {
    let fd = memfd_new_and_seal(Some("data"), b"hallo").unwrap();
    let copy = copy_data_fd(fd.as_fd()).unwrap();
    drop(fd);
    assert!(
        crate::fd_util::fd_get_path(copy.as_fd())
            .unwrap()
            .contains("data-fd")
    );
    assert_eq!(contents(copy), b"hallo");
}

/// The sizes are on both sides of the limits.
#[test]
fn everything_arrives_from_files_and_from_streams() {
    for size in [
        0,
        1,
        64 * 1024 - 1,
        64 * 1024,
        64 * 1024 + 1,
        1024 * 1024,
        1536 * 1024,
    ] {
        let data: Vec<u8> = (0..size as u32 / 4 + 1)
            .flat_map(u32::to_le_bytes)
            .take(size)
            .collect();
        let fd = memfd_new_and_seal(Some("data"), &data).unwrap();
        assert!(
            contents(copy_data_fd(fd.as_fd()).unwrap()) == data,
            "file of {size}"
        );

        let (from, mut to) = std::os::unix::net::UnixStream::pair().unwrap();
        let sender = std::thread::spawn({
            let data = data.clone();
            move || to.write_all(&data).unwrap()
        });
        assert!(
            contents(copy_data_fd(from.as_fd()).unwrap()) == data,
            "stream of {size}"
        );
        sender.join().unwrap();
    }
    let dir = std::fs::File::open("/").unwrap();
    assert_eq!(copy_data_fd(dir.as_fd()).err(), Some(Errno::EISDIR));
}

#[test]
fn clones_can_be_written_to_or_are_sealed() {
    let fd = memfd_new_and_seal(Some("data"), b"hallo").unwrap();
    let flags = OFlag::O_CLOEXEC;
    let rw = memfd_clone_fd(fd.as_fd(), "x", OFlag::O_RDWR | flags).unwrap();
    std::fs::File::from(rw.try_clone().unwrap())
        .write_all(b"H")
        .unwrap();
    rewind(rw.as_fd()).unwrap();
    assert_eq!(contents(rw), b"Hallo");
    rewind(fd.as_fd()).unwrap();
    let ro = memfd_clone_fd(fd.as_fd(), "x", OFlag::O_RDONLY | flags).unwrap();
    assert_eq!(crate::memfd_util::memfd_get_sealed(ro.as_fd()), Ok(true));
    assert_eq!(contents(ro), b"hallo");
}
