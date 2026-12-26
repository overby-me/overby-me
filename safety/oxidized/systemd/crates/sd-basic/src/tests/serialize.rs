use super::*;
use std::os::fd::AsRawFd;

fn long_string() -> String {
    "x".repeat(LONG_LINE_MAX)
}

fn lines(f: &str) -> Vec<&str> {
    f.lines().collect()
}

#[test]
fn items() {
    let mut f = String::new();
    assert_eq!(serialize_item(&mut f, "a", None), Ok(false));
    assert_eq!(serialize_item(&mut f, "a", "bbb"), Ok(true));
    assert_eq!(serialize_item(&mut f, "a", "bbb"), Ok(true));
    assert_eq!(serialize_bool_elide(&mut f, "c", true), Ok(true));
    assert_eq!(serialize_bool_elide(&mut f, "d", false), Ok(false));
    let long = long_string();
    assert_eq!(
        serialize_item(&mut f, "a", long.as_str()),
        Err(Errno::EINVAL)
    );
    assert_eq!(serialize_item(&mut f, &long, "a"), Err(Errno::EINVAL));
    assert_eq!(
        serialize_item(&mut f, &long, long.as_str()),
        Err(Errno::EINVAL)
    );
    assert_eq!(f, "a=bbb\na=bbb\nc=yes\n");
}

#[test]
fn escaped_items() {
    let mut f = String::new();
    assert_eq!(serialize_item_escaped(&mut f, "a", None), Ok(false));
    assert_eq!(serialize_item_escaped(&mut f, "a", "bbb"), Ok(true));
    assert_eq!(serialize_item_escaped(&mut f, "a", "b b\n"), Ok(true));
    let long = long_string();
    assert_eq!(
        serialize_item_escaped(&mut f, "a", long.as_str()),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        serialize_item_escaped(&mut f, &long, "a"),
        Err(Errno::EINVAL)
    );
    assert_eq!(f, "a=bbb\na=b\\x20b\\x0a\n");
}

#[test]
fn usecs() {
    let mut f = String::new();
    assert_eq!(serialize_usec(&mut f, "usec1", USEC_INFINITY), Ok(false));
    assert_eq!(serialize_usec(&mut f, "usec2", 0), Ok(true));
    assert_eq!(serialize_usec(&mut f, "usec3", USEC_INFINITY - 1), Ok(true));
    let l = lines(&f);
    assert_eq!(l[0], "usec2=0");
    assert_eq!(deserialize_usec(&l[0][6..]), Ok(0));
    assert_eq!(
        deserialize_usec(l[1].strip_prefix("usec3=").unwrap()),
        Ok(USEC_INFINITY - 1)
    );
}

#[test]
fn strvs() {
    let strv = [
        "a",
        "b",
        "foo foo",
        "nasty1 \"",
        "\"nasty2 ",
        "nasty3 '",
        "\"nasty4 \"",
        "nasty5\n",
        "\nnasty5\nfoo=bar",
        "\nnasty5\nfoo=bar",
    ];
    let mut f = String::new();
    assert_eq!(serialize_strv::<&str>(&mut f, "strv2", &[]), Ok(false));
    assert_eq!(serialize_strv(&mut f, "strv3", &strv), Ok(true));
    assert_eq!(
        serialize_strv(&mut f, "strv4", &[long_string().as_str(), "x"]),
        Err(Errno::EINVAL)
    );
    let mut strv2 = Vec::new();
    for line in lines(&f) {
        if let Some(t) = line.strip_prefix("strv3=") {
            deserialize_strv(t, &mut strv2).unwrap();
        } else {
            assert_eq!(line, "strv4=x");
        }
    }
    assert_eq!(strv2, strv);
}

#[test]
fn environment_entries_replace_each_other() {
    let mut env = vec!["A=1".to_string()];
    deserialize_environment("B=2", &mut env).unwrap();
    deserialize_environment("FOO%%=a\\177b\\nc\\td e", &mut env).unwrap();
    assert_eq!(env, ["A=1", "B=2", "FOO%%=a\x7fb\nc\td e"]);
    assert!(deserialize_environment("foo\\", &mut env).is_err());
    assert!(deserialize_environment("bar\\_baz", &mut env).is_err());
}

#[test]
fn environment_round_trips() {
    let env = [
        "A=1",
        "B=2",
        "C=ąęółń",
        "D=D=a\\x0Ab",
        "FOO%%=a\x7fb\nc\td e",
    ];
    let mut f = String::new();
    assert_eq!(serialize_strv(&mut f, "env", &env), Ok(true));
    let mut env2 = Vec::new();
    let mut r = f.as_bytes();
    while let Some(line) = deserialize_read_line(&mut r).unwrap() {
        deserialize_environment(line.strip_prefix("env=").unwrap(), &mut env2).unwrap();
    }
    assert_eq!(env2, env);
}

#[test]
fn binary_items() {
    let mut f = String::new();
    assert_eq!(serialize_item_hexmem(&mut f, "a", &[]), Ok(false));
    assert_eq!(serialize_item_hexmem(&mut f, "a", &[0xff; 3]), Ok(true));
    assert_eq!(serialize_item_base64mem(&mut f, "b", &[]), Ok(false));
    assert_eq!(serialize_item_base64mem(&mut f, "b", &[0xff; 3]), Ok(true));
    assert_eq!(f, "a=ffffff\nb=////\n");
}

#[test]
fn string_sets() {
    let mut f = String::new();
    assert_eq!(serialize_string_set(&mut f, "a", [""; 0]), Ok(false));
    assert_eq!(
        serialize_string_set(&mut f, "a", ["abc def", "ghi jkl"]),
        Ok(true)
    );
    assert_eq!(f, "a=abc def\na=ghi jkl\n");
}

#[test]
fn reading_stops_at_the_marker() {
    let mut r = &b" a=b \n\nc=d\n"[..];
    assert_eq!(
        deserialize_read_line(&mut r).unwrap().as_deref(),
        Some("a=b")
    );
    assert_eq!(deserialize_read_line(&mut r), Ok(None));
    assert_eq!(
        deserialize_read_line(&mut r).unwrap().as_deref(),
        Some("c=d")
    );
    assert_eq!(deserialize_read_line(&mut r), Ok(None));
}

#[test]
fn dual_timestamps() {
    let mut f = String::new();
    let t = DualTimestamp {
        realtime: 17,
        monotonic: 4,
    };
    assert_eq!(
        serialize_dual_timestamp(&mut f, "t", &DualTimestamp::NULL),
        Ok(false)
    );
    assert_eq!(serialize_dual_timestamp(&mut f, "t", &t), Ok(true));
    assert_eq!(f, "t=17 4\n");
    // The vectors of test-time-util.c.
    for (s, realtime, monotonic) in [
        ("1234 5678", 1234, 5678),
        ("+123 567", 123, 567),
        ("18446744073709551617 0", USEC_INFINITY, 0),
    ] {
        assert_eq!(
            deserialize_dual_timestamp(s),
            Ok(DualTimestamp {
                realtime,
                monotonic
            }),
            "{s}"
        );
    }
    for s in [
        "1234x 5678",
        "1234 5678y",
        "-1234 5678",
        "1234 -5678",
        "1234",
        "",
    ] {
        assert_eq!(deserialize_dual_timestamp(s), Err(Errno::EINVAL), "{s}");
    }
}

#[test]
fn ratelimits_keep_the_counter_of_the_same_configuration() {
    let mut rl = RateLimit::new(10, 5);
    rl.begin = 3;
    rl.num = 2;
    let mut f = String::new();
    assert_eq!(serialize_ratelimit(&mut f, "rl", &rl), Ok(true));
    assert_eq!(f, "rl=3 10 2 5\n");
    let mut same = RateLimit::new(10, 5);
    deserialize_ratelimit(&mut same, "rl", "3 10 2 5");
    assert_eq!((same.begin, same.num), (3, 2));
    let mut other = RateLimit::new(10, 6);
    deserialize_ratelimit(&mut other, "rl", "3 10 2 5");
    assert_eq!((other.begin, other.num), (3, 0));
    deserialize_ratelimit(&mut other, "rl", "4 10 2");
    assert_eq!(other.begin, 3);
}

#[test]
fn descriptors_travel_in_the_set() {
    let mut f = String::new();
    let mut fds = FdSet::new();
    let a = std::fs::File::open("/dev/null").unwrap();
    let b = std::fs::File::open("/dev/zero").unwrap();
    assert_eq!(serialize_fd(&mut f, &mut fds, "one", None), Ok(false));
    assert_eq!(serialize_fd(&mut f, &mut fds, "one", a.as_fd()), Ok(true));
    assert_eq!(serialize_fd_many(&mut f, &mut fds, "two", &[]), Ok(false));
    assert_eq!(
        serialize_fd_many(&mut f, &mut fds, "two", &[a.as_fd(), b.as_fd()]),
        Ok(true)
    );
    assert_eq!(fds.len(), 3);

    let l = lines(&f);
    let one = deserialize_fd(&mut fds, l[0].strip_prefix("one=").unwrap()).unwrap();
    assert_ne!(one.as_raw_fd(), a.as_raw_fd());
    let two = l[1].strip_prefix("two=").unwrap();
    assert_eq!(deserialize_fd_many(&mut fds, two, 2).unwrap().len(), 2);
    assert!(fds.is_empty());
    assert_eq!(
        deserialize_fd(&mut fds, two.split(' ').next().unwrap()).err(),
        Some(Errno::ENOENT)
    );
    assert_eq!(deserialize_fd(&mut fds, "-1").err(), Some(Errno::EBADF));
    assert_eq!(
        deserialize_fd_many(&mut fds, "", 1).err(),
        Some(Errno::EINVAL)
    );
}

#[test]
fn pidrefs_travel_with_and_without_pidfd() {
    let mut f = String::new();
    let mut fds = FdSet::new();
    assert_eq!(
        serialize_pidref(&mut f, &mut fds, "p", &PidRef::NULL),
        Ok(false)
    );
    let me = pidref_set_pid(0).unwrap();
    assert_eq!(serialize_pidref(&mut f, &mut fds, "p", &me), Ok(true));
    let l = lines(&f);
    assert_eq!(l.last().unwrap(), &format!("p={}", me.pid));
    for line in &l {
        assert_eq!(
            deserialize_pidref(&mut fds, line.strip_prefix("p=").unwrap()).unwrap(),
            me
        );
    }
    assert!(fds.is_empty());
    assert!(deserialize_pidref(&mut fds, "@").is_err());
    assert!(deserialize_pidref(&mut fds, "x").is_err());
}

#[test]
fn text_ends_up_in_a_sealed_memfd() {
    let fd = serialization_to_fd("test", "a=b\n").unwrap();
    assert_eq!(crate::memfd_util::memfd_get_sealed(fd.as_fd()), Ok(true));
    assert_eq!(
        std::io::read_to_string(std::fs::File::from(fd)).unwrap(),
        "a=b\n"
    );
}
