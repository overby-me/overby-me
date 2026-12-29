use std::os::fd::AsFd;

use super::*;

fn file(name: &str, content: &[u8]) -> String {
    let path = std::env::temp_dir().join(format!("test-device-{}-{name}", std::process::id()));
    std::fs::write(&path, content).unwrap();
    path.into_os_string().into_string().unwrap()
}

#[test]
fn files() {
    let path = file("files", &[7; 1000]);
    let d = Device::new(&path).unwrap();
    assert_eq!(d.size(), Ok(1000));
    assert_eq!((d.block_size(), d.physical_block_size()), (512, 512));
    assert!(!d.is_block() && d.topology().is_none());
    assert_eq!(d.number(), Err(Errno::ENOTBLK));

    d.write_at(b"abc", 998).unwrap();
    let mut b = [0; 4];
    d.read_at(&mut b, 997).unwrap();
    assert_eq!(&b, b"\x07abc");
    assert_eq!(d.read_at(&mut b, 998), Err(Errno::EIO));
    assert_eq!(d.read_at(&mut b, u64::MAX - 1), Err(Errno::EOVERFLOW));
    d.zero(990, 10).unwrap();
    d.read_at(&mut b, 988).unwrap();
    assert_eq!(b, [7, 7, 0, 0]);

    assert!(d.is_same(&Device::new(&path).unwrap()));
    let other = file("other", b"");
    assert!(!d.is_same(&Device::new(&other).unwrap()));
    assert_eq!(
        size_of_fd(std::fs::File::open(&other).unwrap().as_fd()),
        Ok(0)
    );
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(other).unwrap();
}

#[test]
fn what_is_no_device() {
    for path in ["/nonexistent", "/", "/dev/null"] {
        assert_eq!(Device::new(path).map(drop), Err(Errno::ENOTBLK), "{path}");
    }
}

#[test]
fn structures_of_the_kernel() {
    assert_eq!(size_of::<LoopInfo>(), 232);
    assert_eq!(size_of::<LoopConfig>(), 304);
}
