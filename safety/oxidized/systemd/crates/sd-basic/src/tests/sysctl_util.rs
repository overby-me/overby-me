use super::*;
use crate::errno::errno_is_fs_write_refused;
use crate::id128::{sd_id128_from_string, sd_id128_get_boot};
use libc::AF_INET;

#[test]
fn sysctl_normalize_test() {
    for (s, expected) in [
        ("a.b.c", "a/b/c"),
        ("a/b/c", "a/b/c"),
        ("a/b.c/d", "a/b.c/d"),
        ("a.b/c.d", "a/b.c/d"),
        (
            "net.ipv4.conf.enp3s0/200.forwarding",
            "net/ipv4/conf/enp3s0.200/forwarding",
        ),
        (
            "net/ipv4/conf/enp3s0.200/forwarding",
            "net/ipv4/conf/enp3s0.200/forwarding",
        ),
        ("a...b...c", "a/b/c"),
        ("a///b///c", "a/b/c"),
        (".a...b...c", "a/b/c"),
        ("/a///b///c", "a/b/c"),
    ] {
        assert_eq!(sysctl_normalize(s), expected, "{s}");
    }
}

/// Writes only what is there already. Without privileges that is refused.
#[test]
fn sysctl_read_test() {
    let written = |r: Result| {
        assert!(
            r.is_ok() || r.is_err_and(errno_is_fs_write_refused),
            "{r:?}"
        )
    };
    let boot_id = sysctl_read("kernel/random/boot_id").unwrap();
    assert_eq!(sd_id128_from_string(&boot_id), sd_id128_get_boot());

    for (ifname, property) in [(Some("lo"), "forwarding"), (None, "ip_forward")] {
        let s = sysctl_read_ip_property(AF_INET, ifname, property).unwrap();
        assert!(s == "0" || s == "1");
        written(sysctl_write_ip_property(
            AF_INET, ifname, property, &s, None,
        ));
    }
    let hostname = sysctl_read("kernel/hostname").unwrap();
    assert_eq!(
        nix::sys::utsname::uname()
            .unwrap()
            .nodename()
            .to_str()
            .unwrap(),
        hostname
    );
    written(sysctl_write("kernel/hostname", &hostname));
}

#[test]
fn sysctl_read_int_test() {
    let i = sysctl_read_int("kernel/pid_max").unwrap();
    assert!(i > 0);
    assert_eq!(sysctl_read_unsigned("kernel/pid_max"), Ok(i as u32));
    assert_eq!(sysctl_read_uint64("kernel/pid_max"), Ok(i as u64));
    for (property, expected) in [
        ("kernel/random/boot_id", Errno::EINVAL),
        ("kernel/this-does-not-exist", Errno::ENOENT),
    ] {
        assert_eq!(sysctl_read_int(property), Err(expected));
        assert_eq!(sysctl_read_unsigned(property), Err(expected));
        assert_eq!(sysctl_read_uint64(property), Err(expected));
    }
}
