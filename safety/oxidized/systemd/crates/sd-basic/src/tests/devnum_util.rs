use super::*;
use crate::path_util::path_equal;
use nix::sys::stat::{major, makedev, minor, stat};

#[test]
fn parse_devnum_test() {
    for s in ["", "junk", "0", "5", "5:", ":5", "-1:-1"] {
        assert_eq!(parse_devnum(s), Err(Errno::EINVAL), "{s}");
    }
    for s in ["4096:0", "0:1048576", "4294967295:4294967295"] {
        assert_eq!(parse_devnum(s), Err(Errno::ERANGE), "{s}");
    }
    let dev = parse_devnum("8:11").unwrap();
    assert_eq!((major(dev), minor(dev)), (8, 11));
    assert_eq!(parse_devnum("0:0"), Ok(makedev(0, 0)));
}

#[test]
fn device_major_minor_valid() {
    for x in [0, 1, 1 << 10, (1 << 12) - 1] {
        assert!(device_major_valid(x) && device_minor_valid(x));
    }
    assert!(!device_major_valid(1 << 12));
    assert!(device_minor_valid((1 << 20) - 1));
    for x in [1 << 20, 1 << 25, u32::MAX] {
        assert!(!device_major_valid(x) && !device_minor_valid(x));
    }
}

#[test]
fn device_path_make_canonical_test() {
    for path in [
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/random",
        "/dev/urandom",
        "/dev/tty",
    ] {
        let Ok(st) = stat(path) else { continue };
        // There may be no /dev/char/ in a container.
        match device_path_make_canonical(st.st_mode, st.st_rdev) {
            Err(Errno::ENOENT) => eprintln!("{path} skipped, it cannot be resolved"),
            r => assert!(path_equal(path, &r.unwrap())),
        }
        let raw = device_path_make_major_minor(st.st_mode, st.st_rdev).unwrap();
        assert_eq!(
            device_path_parse_major_minor(&raw),
            Ok((libc::S_IFCHR, st.st_rdev))
        );
    }
}

#[test]
fn devnum_format_str() {
    for (major, minor, s) in [
        (0, 0, "0:0"),
        (1, 2, "1:2"),
        (99, 100, "99:100"),
        (4095, 1048575, "4095:1048575"),
    ] {
        assert_eq!(format_devnum(makedev(major, minor)), s);
        assert_eq!(parse_devnum(s), Ok(makedev(major, minor)));
    }
}
