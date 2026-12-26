use super::*;
use std::io::{Read, Seek, Write};

#[test]
fn sealing_and_size() {
    const TEXT: &str = "this is some random test text we are going to write to a memfd";
    let mut f = std::fs::File::from(
        memfd_new_full(Some("test-memfd-get-sealed"), MFD_ALLOW_SEALING).unwrap(),
    );
    f.write_all(TEXT.as_bytes()).unwrap();
    let fd = f.as_fd();
    let size = memfd_get_size(fd).unwrap();
    assert!(size >= TEXT.len() as u64);
    memfd_set_size(fd, size * 2).unwrap();
    assert_eq!(memfd_get_size(fd), Ok(size * 2));
    memfd_set_size(fd, size).unwrap();
    assert_eq!(memfd_get_size(fd), Ok(size));

    assert_eq!(memfd_get_sealed(fd), Ok(false));
    memfd_set_sealed_gracefully(fd).unwrap();
    assert_eq!(memfd_get_sealed(fd), Ok(true));
    memfd_set_sealed_gracefully(fd).unwrap();
    assert_eq!(memfd_get_sealed(fd), Ok(true));
    assert_eq!(memfd_set_sealed(fd), Err(Errno::EPERM));
}

#[test]
fn new_and_seal_reads_back_from_the_start() {
    let mut f = std::fs::File::from(memfd_new_and_seal_string(None, "contents").unwrap());
    let mut s = String::new();
    f.read_to_string(&mut s).unwrap();
    assert_eq!(s, "contents");
    f.rewind().unwrap();
    assert!(f.write(b"x").is_err());
}
