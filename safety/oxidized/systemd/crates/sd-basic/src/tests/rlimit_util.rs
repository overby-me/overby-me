use super::*;
use crate::time::{USEC_PER_HOUR, USEC_PER_MINUTE};
use libc::{RLIMIT_CPU, RLIMIT_MSGQUEUE, RLIMIT_NICE, RLIMIT_NOFILE, RLIMIT_RTTIME};

fn one(resource: u32, string: &str, soft: rlim_t, hard: rlim_t, formatted: &str) {
    let rl = rlimit_parse(resource, string).unwrap();
    assert_eq!((rl.rlim_cur, rl.rlim_max), (soft, hard), "{string}");
    assert_eq!(rlimit_format(&rl), formatted);
    let rl2 = rlimit_parse(resource, formatted).unwrap();
    assert_eq!((rl2.rlim_cur, rl2.rlim_max), (soft, hard), "{string}");
}

#[test]
fn limits_parse_and_format() {
    one(RLIMIT_NOFILE, "4:5", 4, 5, "4:5");
    one(RLIMIT_NOFILE, "6", 6, 6, "6");
    one(
        RLIMIT_NOFILE,
        "infinity",
        RLIM_INFINITY,
        RLIM_INFINITY,
        "infinity",
    );
    one(
        RLIMIT_NOFILE,
        "infinity:infinity",
        RLIM_INFINITY,
        RLIM_INFINITY,
        "infinity",
    );
    one(RLIMIT_NOFILE, "8:infinity", 8, RLIM_INFINITY, "8:infinity");
    one(RLIMIT_CPU, "25min:13h", 25 * 60, 13 * 3600, "1500:46800");
    one(RLIMIT_NICE, "20", 20, 20, "20");
    one(RLIMIT_NICE, "40", 40, 40, "40");
    one(RLIMIT_NICE, "0", 0, 0, "0");
    one(RLIMIT_NICE, "-7", 27, 27, "27");
    one(RLIMIT_NICE, "-20", 40, 40, "40");
    one(RLIMIT_NICE, "-0", 20, 20, "20");
    one(RLIMIT_NICE, "+7", 13, 13, "13");
    one(RLIMIT_NICE, "+19", 1, 1, "1");
    one(RLIMIT_NICE, "+0", 20, 20, "20");
    one(
        RLIMIT_RTTIME,
        "25min:13h",
        25 * USEC_PER_MINUTE,
        13 * USEC_PER_HOUR,
        "1500000000:46800000000",
    );
    one(
        RLIMIT_RTTIME,
        "infinity",
        RLIM_INFINITY,
        RLIM_INFINITY,
        "infinity",
    );
    for (resource, string, error) in [
        (RLIMIT_NOFILE, "", Errno::EINVAL),
        (RLIMIT_NOFILE, "5:4", Errno::EILSEQ),
        (RLIMIT_NOFILE, "5:4:3", Errno::EINVAL),
        (RLIMIT_NICE, "41", Errno::ERANGE),
        (RLIMIT_NICE, "-21", Errno::ERANGE),
        (RLIMIT_NICE, "+20", Errno::ERANGE),
    ] {
        assert_eq!(
            rlimit_parse(resource, string).err(),
            Some(error),
            "{string}"
        );
    }
}

#[test]
fn names() {
    assert_eq!(rlimit_from_string("NOFILE"), Some(RLIMIT_NOFILE));
    for s in [
        "LimitNOFILE",
        "RLIMIT_NOFILE",
        "xxxNOFILE",
        "DefaultLimitNOFILE",
    ] {
        assert_eq!(rlimit_from_string(s), None);
    }
    for s in ["NOFILE", "LimitNOFILE", "RLIMIT_NOFILE"] {
        assert_eq!(rlimit_from_string_harder(s), Some(RLIMIT_NOFILE));
    }
    for s in ["xxxNOFILE", "DefaultLimitNOFILE"] {
        assert_eq!(rlimit_from_string_harder(s), None);
    }
    for i in 0..RLIMIT_MAX as u32 {
        let p = rlimit_to_string(i).unwrap();
        assert_eq!(rlimit_from_string(p), Some(i));
        for prefix in ["", "Limit", "RLIMIT_"] {
            assert_eq!(rlimit_from_string_harder(&format!("{prefix}{p}")), Some(i));
        }
    }
    assert_eq!(rlimit_to_string(16), None);
}

/// Uses a limit nothing in the test process depends on.
#[test]
fn setting_stays_below_the_hard_limit() {
    let r = RLIMIT_MSGQUEUE;
    let cur = |rl: rlimit| (rl.rlim_cur, rl.rlim_max);
    let old = getrlimit(r).unwrap();
    if old.rlim_max == RLIM_INFINITY || crate::capability_util::have_effective_cap(24) == Ok(true) {
        return;
    }
    setrlimit(
        r,
        &rlimit {
            rlim_cur: old.rlim_max.min(5),
            rlim_max: old.rlim_max,
        },
    )
    .unwrap();
    setrlimit_closest(r, &old).unwrap();
    assert_eq!(cur(getrlimit(r).unwrap()), cur(old));
    setrlimit_closest(r, &rlimit_make_const(old.rlim_max + 1)).unwrap();
    assert_eq!(cur(getrlimit(r).unwrap()), (old.rlim_max, old.rlim_max));
    assert_eq!(
        setrlimit_closest(
            r,
            &rlimit {
                rlim_cur: 10,
                rlim_max: 5
            }
        ),
        Err(Errno::EINVAL)
    );
    assert_eq!(cur(getrlimit(r).unwrap()), (old.rlim_max, old.rlim_max));
}

/// PID 1 belongs to somebody else, so its limits come from the file.
#[test]
fn limits_of_others_come_from_proc() {
    for resource in 0..RLIMIT_MAX as u32 {
        assert!(pid_getrlimit(1, resource).is_ok(), "{resource}");
        let direct = pid_getrlimit(0, resource).unwrap();
        // SAFETY: plain system call.
        let me = unsafe { libc::getpid() };
        let limits = std::fs::read_to_string(format!("/proc/{me}/limits")).unwrap();
        let line = limits
            .lines()
            .find(|l| l.starts_with(entry(resource).unwrap().2))
            .unwrap();
        let soft = if direct.rlim_cur == RLIM_INFINITY {
            "unlimited".into()
        } else {
            direct.rlim_cur.to_string()
        };
        assert!(line.contains(&soft), "{line}");
    }
}
