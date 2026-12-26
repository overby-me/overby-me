use super::*;
use OpenFileFlags as F;

#[test]
fn valid_values_parse() {
    for (v, fdname, flags) in [
        (
            "/proc/1/ns/mnt:host-mount-namespace:read-only",
            "host-mount-namespace",
            F::READ_ONLY,
        ),
        ("/proc/1/ns/mnt", "mnt", F::empty()),
        (
            "/proc/1/ns/mnt:host-mount-namespace",
            "host-mount-namespace",
            F::empty(),
        ),
        ("/proc/1/ns/mnt::read-only", "mnt", F::READ_ONLY),
        (
            "/proc/1/ns/mnt:host-mount-namespace:append",
            "host-mount-namespace",
            F::APPEND,
        ),
        (
            "/proc/1/ns/mnt:host-mount-namespace:truncate",
            "host-mount-namespace",
            F::TRUNCATE,
        ),
        (
            "/proc/1/ns/mnt:host-mount-namespace:graceful",
            "host-mount-namespace",
            F::GRACEFUL,
        ),
        (
            "/proc/1/ns/mnt:host:read-only,graceful",
            "host",
            F::READ_ONLY | F::GRACEFUL,
        ),
    ] {
        let expected = OpenFile {
            path: "/proc/1/ns/mnt".into(),
            fdname: fdname.into(),
            flags,
        };
        assert_eq!(open_file_parse(v), Ok(expected.clone()), "{v}");
        assert_eq!(open_file_to_string(&expected).unwrap(), v);
    }
}

#[test]
fn invalid_values_are_refused() {
    for v in [
        "",
        "../file.dat:file:read-only",
        "/proc/1/ns/mnt:host-mount-namespace:rw",
        "/proc/1/ns/mnt:host-mount-namespace:read-only,append",
        "/proc/1/ns/mnt:host-mount-namespace:read-only,truncate",
        "/proc/1/ns/mnt:host-mount-namespace:append,truncate",
        "/proc/1/ns/mnt:host-mount-namespace:read-only,read-only",
        "/proc/1/ns/mnt:host-mount-namespace:read-only:other",
    ] {
        assert_eq!(open_file_parse(v), Err(Errno::EINVAL), "{v}");
    }
}

#[test]
fn colons_in_the_path_are_escaped() {
    let of = OpenFile {
        path: "/path:with:colon".into(),
        fdname: "path:with:colon".into(),
        flags: F::empty(),
    };
    let s = open_file_to_string(&of).unwrap();
    assert_eq!(s, "/path\\x3awith\\x3acolon");
}
