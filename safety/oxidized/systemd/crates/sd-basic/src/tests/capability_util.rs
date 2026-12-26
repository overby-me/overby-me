use super::*;
use crate::errno::errno_is_privilege;

#[path = "alone.rs"]
mod alone;
use alone::{alone, forked};

fn cap(c: u32) -> u64 {
    1 << c
}

#[test]
fn names_and_numbers_convert_both_ways() {
    let n = capability_list_length();
    for i in [n, 63, 64, u32::MAX] {
        assert_eq!(capability_to_name(i), None);
    }
    assert_eq!(capability_to_string(62).as_deref(), Some("0x3e"));
    assert_eq!(capability_to_string(63), None);
    for i in 0..n {
        let name = capability_to_name(i).unwrap();
        assert_eq!(capability_from_name(&name), Ok(i));
        assert_eq!(capability_to_string(i), Some(name));
    }
    for name in ["CAP_AUDIT_READ", "cap_audit_read", "cAp_aUdIt_rEAd"] {
        assert_eq!(capability_from_name(name), Ok(CAP_AUDIT_READ));
    }
    for (s, i) in [("0", 0), ("15", 15), ("62", 62)] {
        assert_eq!(capability_from_name(s), Ok(i));
    }
    for s in ["asdfbsd", "63", "64", "-1"] {
        assert_eq!(capability_from_name(s), Err(Errno::EINVAL));
    }
}

#[test]
fn sets_are_parsed_and_formatted() {
    for (s, set) in [("", 0), ("0", 1), ("1", 2), ("0 1 2 3", 15)] {
        assert_eq!(capability_set_from_string(s), Ok((set, true)));
    }

    let many = "cap_chown cap_dac_override cap_dac_read_search cap_fowner cap_setgid cap_setuid cap_sys_ptrace \
                cap_sys_admin cap_audit_control cap_mac_override cap_syslog";
    let caps = [
        CAP_CHOWN,
        CAP_DAC_OVERRIDE,
        CAP_DAC_READ_SEARCH,
        CAP_FOWNER,
        CAP_SETGID,
        CAP_SETUID,
        CAP_SYS_PTRACE,
        CAP_SYS_ADMIN,
        CAP_AUDIT_CONTROL,
        CAP_MAC_OVERRIDE,
        CAP_SYSLOG,
    ];
    let all: u64 = caps.iter().map(|c| cap(*c)).sum();
    // A capability the kernel does not know is left out.
    let unknown = if cap_last_cap() < CAP_LIMIT {
        all_capabilities() + 1
    } else {
        0
    };
    for invalid in [0, unknown] {
        for (set, s) in [
            (0, ""),
            (cap(CAP_DAC_OVERRIDE), "cap_dac_override"),
            (all, many),
        ] {
            assert_eq!(capability_set_to_string(set | invalid), s);
            assert_eq!(
                capability_set_to_strv(set | invalid),
                s.split_ascii_whitespace().collect::<Vec<_>>()
            );
            assert_eq!(capability_set_from_string(s), Ok((set, true)));
            let garbage = format!(
                "'cap_chown cap_dac_override' \"cap_setgid cap_setuid\"{s} hogehoge foobar 18446744073709551616 3.14 -3 {s}"
            );
            assert_eq!(capability_set_from_string(&garbage), Ok((set, false)));
        }
    }
}

#[test]
fn the_negative_form_is_used_if_shorter() {
    for i in 0..=cap_last_cap() {
        for set in [
            cap(i),
            all_capabilities() & !cap(i),
            all_capabilities() >> i,
        ] {
            let (a, b) = (
                capability_set_to_string(set),
                capability_set_to_string_negative(set),
            );
            assert!(b.len() <= a.len());
            let mut parsed = CAP_MASK_UNSET;
            assert_eq!(
                parse_capability_set(&b, CAP_MASK_UNSET, &mut parsed),
                Ok(true)
            );
            assert_eq!(parsed, set, "{b}");
        }
    }
    assert_eq!(
        capability_set_to_string_negative(all_capabilities() & !cap(CAP_CHOWN)),
        "~cap_chown"
    );
}

#[test]
fn capability_lists_replace_the_initial_value_and_extend_others() {
    let (chown, setuid, setgid) = (cap(CAP_CHOWN), cap(CAP_SETUID), cap(CAP_SETGID));
    let (unset, all) = (CAP_MASK_UNSET, all_capabilities());
    let one = |current: u64, s: &str, initial: u64, expected: u64, complete: bool| {
        let mut c = current;
        assert_eq!(
            parse_capability_set(s, initial, &mut c),
            Ok(complete),
            "{s:?}"
        );
        assert_eq!(c, expected, "{s:?} {current:x}");
    };
    one(0x1234, "", unset, unset, true);
    one(unset, "cap_chown", unset, chown, true);
    one(setuid, "cap_chown", unset, chown | setuid, true);
    one(unset, "cap_chown cap_setuid", unset, chown | setuid, true);
    one(
        setgid,
        "cap_chown cap_setuid",
        unset,
        chown | setuid | setgid,
        true,
    );
    one(unset, "~cap_chown", unset, all & !chown, true);
    one(all, "~cap_chown", unset, all & !chown, true);
    one(
        all,
        "~cap_chown cap_setuid",
        unset,
        all & !chown & !setuid,
        true,
    );
    one(
        all & !chown,
        "~cap_setuid",
        unset,
        all & !chown & !setuid,
        true,
    );
    one(0x1234, "~", unset, all, true);
    one(unset, "0", unset, 1, true);
    one(unset, "5", unset, cap(5), true);
    one(unset, "0 cap_chown 5", unset, 1 | chown | cap(5), true);
    one(unset, "invalid_cap", unset, 0, false);
    one(
        unset,
        "cap_chown invalid_cap cap_setuid",
        unset,
        chown | setuid,
        false,
    );
    one(unset, "CAP_CHOWN", unset, chown, true);
    one(unset, "CaP_ChOwN", unset, chown, true);
    one(all, "~invalid_cap", unset, all, false);
    one(all, "~cap_chown invalid_cap", unset, all & !chown, false);
    one(0, "  cap_chown   cap_setuid  ", unset, chown | setuid, true);
    one(setgid, "cap_chown", setgid, chown, true);
    one(setgid, "cap_chown", unset, chown | setgid, true);
}

#[test]
fn the_last_capability_is_the_kernels() {
    let known = |i: u32| prctl_safe(libc::PR_CAPBSET_READ, i.into(), 0, 0, 0).is_ok();
    let last = cap_last_cap();
    assert!(known(last) && !known(last + 1));
    assert!(last <= CAP_LIMIT);
    if let Ok(s) = read_one_line_file("/proc/sys/kernel/cap_last_cap") {
        assert_eq!(s, last.to_string());
    }
    assert!(cap_test_all(all_capabilities()));
    assert!(!cap_test_all(all_capabilities() >> 1));
}

#[test]
fn capabilities_of_a_process_are_what_it_sees_itself() {
    let q = pidref_get_capability(&crate::pidref::pidref_set_self().unwrap()).unwrap();
    assert!(q.is_fully_set());
    let own = capability_get().unwrap();
    assert_eq!(
        (q.effective, q.permitted, q.inheritable),
        (own.effective, own.permitted, own.inheritable)
    );
    assert_eq!(capability_get_ambient(), Ok(q.ambient));
    assert_eq!(
        have_effective_cap(CAP_KILL),
        Ok(q.effective & cap(CAP_KILL) != 0)
    );

    // What we do not have in the bounding set is removed.
    let mut wanted = CapabilityQuintet {
        effective: q.bounding,
        bounding: q.bounding,
        inheritable: 0,
        permitted: 0,
        ambient: 0,
    };
    assert!(!capability_quintet_mangle(&mut wanted));
    assert_eq!(wanted.effective, q.bounding);
}

/// The user and group `nobody`, `None` if we may not change to it.
fn nobody() -> Option<(u32, u32)> {
    let mapped = |file| {
        std::fs::read_to_string(file).is_ok_and(|s| s.split_ascii_whitespace().last() != Some("1"))
    };
    let user = nix::unistd::User::from_name("nobody").ok()??;
    (nix::unistd::geteuid().is_root() && mapped("/proc/self/uid_map"))
        .then_some((user.uid.as_raw(), user.gid.as_raw()))
}

/// To be on the safe side with coverage tools, which write files.
const KEEP: u64 = 1 << CAP_DAC_OVERRIDE;

#[test]
fn privileges_are_dropped_for_good() {
    let Some((uid, gid)) = nobody() else { return };
    if !alone(module_path!(), "privileges_are_dropped_for_good") {
        return;
    }
    let is_nobody =
        || nix::unistd::getuid().as_raw() == uid && nix::unistd::getgid().as_raw() == gid;
    forked(|| {
        drop_privileges(uid, gid, KEEP).unwrap();
        assert!(is_nobody());
        assert!(drop_privileges(uid, gid, KEEP).is_err());
        assert!(drop_privileges(0, 0, KEEP).is_err());
    });
    forked(|| {
        assert_eq!(have_effective_cap(CAP_KILL), Ok(true));
        assert_eq!(have_effective_cap(CAP_CHOWN), Ok(true));
        drop_privileges(uid, gid, KEEP | cap(CAP_KILL)).unwrap();
        assert!(is_nobody());
        assert_eq!(have_effective_cap(CAP_KILL), Ok(true));
        assert_eq!(have_effective_cap(CAP_CHOWN), Ok(false));
    });

    // SAFETY: plain system calls.
    let raw_socket = || unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_RAW, libc::IPPROTO_UDP);
        fd >= 0 && libc::close(fd) == 0
    };
    // Not possible in a container without a network of its own.
    if !raw_socket() {
        return;
    }
    for (keep, works) in [(KEEP | cap(CAP_NET_RAW), true), (KEEP, false)] {
        forked(|| {
            drop_privileges(uid, gid, keep).unwrap();
            assert!(is_nobody());
            assert_eq!(raw_socket(), works);
        });
    }
}

#[test]
fn ambient_capabilities_follow_the_inheritable_ones() {
    if !nix::unistd::getuid().is_root()
        || !alone(
            module_path!(),
            "ambient_capabilities_follow_the_inheritable_ones",
        )
    {
        return;
    }
    let ambient = |c: u32| capability_get_ambient().unwrap() & cap(c) != 0;
    forked(|| {
        assert!(!ambient(CAP_CHOWN));
        capability_ambient_set_apply(cap(CAP_CHOWN), true).unwrap();
        assert_eq!(have_inheritable_cap(CAP_CHOWN), Ok(true));
        assert!(ambient(CAP_CHOWN));
        capability_ambient_set_apply(0, true).unwrap();
        assert_eq!(have_inheritable_cap(CAP_CHOWN), Ok(false));
        assert!(!ambient(CAP_CHOWN));
    });

    let (mknod, immutable) = (CAP_MKNOD, CAP_LINUX_IMMUTABLE);
    let bounded = |c: u32| prctl_safe(libc::PR_CAPBSET_READ, c.into(), 0, 0, 0) == Ok(1);
    if !bounded(mknod) || !bounded(immutable) {
        return;
    }
    forked(|| {
        let raised = capability_ambient_set_apply(cap(mknod) | cap(immutable), true);
        assert!(
            raised.is_ok_and(|()| ambient(mknod) && ambient(immutable) && !ambient(CAP_SETPCAP))
                || raised.is_err_and(errno_is_privilege)
        );
        for keep in [cap(immutable) | cap(CAP_SETPCAP), cap(CAP_SETPCAP)] {
            let dropped = capability_bounding_set_drop(keep, true);
            assert!(dropped.is_ok() || dropped.is_err_and(errno_is_privilege));
            if raised.is_ok() && dropped.is_ok() {
                assert!(!ambient(mknod) && !ambient(CAP_SETPCAP));
                assert_eq!(ambient(immutable), keep & cap(immutable) != 0);
            }
        }
    });
}

#[test]
fn a_quintet_is_enforced() {
    if !nix::unistd::getuid().is_root() || !alone(module_path!(), "a_quintet_is_enforced") {
        return;
    }
    forked(|| {
        let q = CapabilityQuintet {
            effective: cap(CAP_KILL),
            bounding: cap(CAP_KILL) | cap(CAP_CHOWN),
            inheritable: cap(CAP_KILL),
            permitted: cap(CAP_KILL) | cap(CAP_CHOWN),
            ambient: cap(CAP_KILL),
        };
        capability_quintet_enforce(&q).unwrap();
        let now = pidref_get_capability(&crate::pidref::pidref_set_self().unwrap()).unwrap();
        assert_eq!(now.bounding, q.bounding);
        assert_eq!(now.ambient, q.ambient);
        assert_eq!(now.inheritable & q.inheritable, q.inheritable);
    });
}
