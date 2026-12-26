use super::*;
use libc::*;

/// The parts of test-namespace.c about the flags.
#[test]
fn single_names() {
    let flag = |s| namespace_flags_from_string(s);
    for (name, value) in [
        ("cgroup", CLONE_NEWCGROUP),
        ("ipc", CLONE_NEWIPC),
        ("net", CLONE_NEWNET),
        ("mnt", CLONE_NEWNS),
        ("pid", CLONE_NEWPID),
        ("user", CLONE_NEWUSER),
        ("uts", CLONE_NEWUTS),
        ("time", CLONE_NEWTIME),
    ] {
        assert_eq!(flag(name), Ok(value as u64));
        assert_eq!(namespace_single_flag_to_string(value as u64), Some(name));
    }
    assert_eq!(flag(""), Ok(0));
    assert_eq!(flag("hoge"), Err(Errno::EINVAL));
    assert_eq!(namespace_single_flag_to_string(3), None);
}

#[test]
fn lists_round_trip() {
    let s = namespace_flags_to_string(NAMESPACE_FLAGS_ALL);
    assert_eq!(s, "cgroup ipc net mnt pid user uts time");
    assert_eq!(namespace_flags_from_string(&s), Ok(NAMESPACE_FLAGS_ALL));
    let some = (CLONE_NEWNS | CLONE_NEWUSER) as u64;
    assert_eq!(namespace_flags_to_strv(some), ["mnt", "user"]);
    assert_eq!(namespace_flags_from_string("user  mnt user"), Ok(some));
    assert_eq!(namespace_flags_to_string(0), "");
}
