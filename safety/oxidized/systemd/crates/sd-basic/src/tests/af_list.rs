use super::*;

#[test]
fn names_round_trip() {
    for i in 1..af_max() {
        assert_eq!(af_from_name(af_to_name(i).unwrap()), Ok(i));
    }
    for i in [af_max(), 0, -1] {
        assert_eq!(af_to_name(i), None);
    }
    for (name, id) in [
        ("AF_LOCAL", libc::AF_UNIX),
        ("AF_ROUTE", libc::AF_NETLINK),
        ("AF_INET6", libc::AF_INET6),
        ("AF_VSOCK", libc::AF_VSOCK),
        ("AF_XDP", libc::AF_XDP),
    ] {
        assert_eq!(af_from_name(name), Ok(id));
    }
    assert_eq!(af_from_name("huddlduddl"), Err(Errno::EINVAL));
    assert_eq!(af_from_name(""), Err(Errno::EINVAL));
    assert_eq!(af_to_name_short(0), "*");
    assert_eq!(af_to_name_short(libc::AF_INET), "INET");
    assert_eq!(af_to_name_short(4711), "unknown");
}
