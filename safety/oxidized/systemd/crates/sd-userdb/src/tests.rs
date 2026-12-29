//! `src/test/test-user-record.c`, `src/test/test-user-record-nss.c`, and lookups with the sources
//! that do not depend on the system.

use sd_basic::Errno;
use sd_basic::id128::sd_id128_get_machine;
use sd_basic::user_util::{
    DEFAULT_USER_SHELL, Group, NOBODY_USER_NAME, Passwd, Shadow, UID_NOBODY,
};
use sd_varlink::json::{self, Value};

use crate::user_record::{USER_DISPOSITION_MASK_ALL, disposition_bit};
use crate::user_record_nss::{nss_group_to_group_record, nss_passwd_to_user_record};
use crate::*;

fn user(text: &str) -> sd_basic::Result<UserRecord> {
    let mut v = json::parse(r#"{"disposition": "regular"}"#, json::ParseFlags::empty())?;
    json::merge_object(&mut v, &json::parse(text, json::ParseFlags::empty())?)?;
    UserRecord::build(v)
}

#[test]
fn shell_validation() {
    let invalid_shells = ["sh", "/bin/sh\\nbad", "/bin/sh:bad", "/bin/sh/"];
    for shell in invalid_shells {
        let r = user(&format!(r#"{{"userName": "test", "shell": "{shell}"}}"#));
        assert_eq!(r.err(), Some(Errno::EINVAL), "{shell}");
    }

    let v = json::parse(
        r#"{"disposition": "regular", "userName": "test", "shell": "bash"}"#,
        json::ParseFlags::empty(),
    );
    let u = UserRecord::load(
        &v.unwrap(),
        UserRecordLoadFlags::LOAD_FULL | UserRecordLoadFlags::PERMISSIVE,
    )
    .unwrap();
    assert_eq!(
        (u.user_name.as_deref(), u.shell.as_deref()),
        (Some("test"), None)
    );
    assert_eq!(u.shell(), DEFAULT_USER_SHELL);

    let u = user(r#"{"userName": "test", "shell": "/bin/sh"}"#).unwrap();
    assert_eq!(
        (u.shell.as_deref(), u.shell()),
        (Some("/bin/sh"), "/bin/sh")
    );

    let Ok(mid) = sd_id128_get_machine() else {
        return;
    };
    for shell in invalid_shells {
        for section in [
            format!(r#""perMachine": [{{"matchMachineId": "{mid}", "shell": "{shell}"}}]"#),
            format!(r#""status": {{"{mid}": {{"fallbackShell": "{shell}"}}}}"#),
        ] {
            assert_eq!(
                user(&format!(r#"{{"userName": "test", {section}}}"#)).err(),
                Some(Errno::EINVAL),
                "{section}"
            );
        }
    }
    let u = user(&format!(
        r#"{{"userName": "test", "shell": "/bin/sh",
             "perMachine": [{{"matchMachineId": "{mid}", "shell": "/bin/bash"}}],
             "status": {{"{mid}": {{"fallbackShell": "/bin/zsh", "useFallback": true}}}}}}"#
    ))
    .unwrap();
    assert_eq!(
        (u.shell.as_deref(), u.fallback_shell.as_deref()),
        (Some("/bin/bash"), Some("/bin/zsh"))
    );
    assert_eq!(u.shell(), "/bin/zsh");
}

#[test]
fn self_changes() {
    for (what, curr, new, allowed) in [
        (
            "not in the list",
            r#""notInHardCodedList": 11111"#,
            r#""notInHardCodedList": 99999"#,
            false,
        ),
        (
            "in a list of its own, and in another order",
            r#""notInHardCodedList": 11111, "selfModifiableFields": ["notInHardCodedList"]"#,
            r#""selfModifiableFields": ["notInHardCodedList"], "notInHardCodedList": 99999"#,
            true,
        ),
        (
            "in the default list",
            r#""realName": "Old Name""#,
            r#""realName": "New Name""#,
            true,
        ),
        (
            "new, and in the default list",
            r#""uid": 1000"#,
            r#""uid": 1000, "realName": "New Name""#,
            true,
        ),
        (
            "new, and not in the list",
            r#""uid": 1000"#,
            r#""uid": 1000, "notInHardCodedList": 99999"#,
            false,
        ),
        (
            "privileged, and in the default list",
            r#""privileged": {"passwordHint": "Old Hint"}"#,
            r#""privileged": {"passwordHint": "New Hint"}"#,
            true,
        ),
        (
            "privileged, and not in the list",
            r#""privileged": {"notInHardCodedList": 11111}"#,
            r#""privileged": {"notInHardCodedList": 99999}"#,
            false,
        ),
        (
            "privileged, and in a list of its own",
            r#""selfModifiablePrivileged": ["notInHardCodedList"], "privileged": {"notInHardCodedList": 11111}"#,
            r#""selfModifiablePrivileged": ["notInHardCodedList"], "privileged": {"notInHardCodedList": 99999}"#,
            true,
        ),
        (
            "the date of birth",
            r#""birthDate": "1990-01-01""#,
            r#""birthDate": "1990-06-15""#,
            false,
        ),
    ] {
        let curr = user(&format!(r#"{{"userName": "test", {curr}}}"#)).unwrap();
        let new = user(&format!(r#"{{"userName": "test", {new}}}"#)).unwrap();
        assert_eq!(curr.self_changes_allowed(&new), Ok(allowed), "{what}");
    }
}

fn testuser() -> Passwd {
    Passwd {
        name: "testuser".to_owned(),
        uid: 1000,
        gid: 1000,
        gecos: "testuser".to_owned(),
        dir: "/home/testuser".to_owned(),
        shell: "/bin/bash".to_owned(),
        ..Passwd::default()
    }
}

#[test]
fn nss_user_alias() {
    let u = nss_passwd_to_user_record(&testuser(), None, Some("testuser@example.test")).unwrap();
    assert!(u.matches_user_name("testuser@example.test"));
    assert_eq!(u.aliases, ["testuser@example.test"]);
    assert_eq!(u.json["aliases"][0], "testuser@example.test");

    let u = nss_passwd_to_user_record(&testuser(), None, Some("testuser/bad")).unwrap();
    assert!(
        !u.matches_user_name("testuser/bad")
            && u.aliases.is_empty()
            && u.json.get("aliases").is_none()
    );

    let mut u = nss_passwd_to_user_record(&testuser(), None, Some("testuser-short")).unwrap();
    u.realm = Some("example.test".to_owned());
    assert!(u.matches_user_name("testuser-short@example.test"));
    assert!(
        !u.matches_user_name("testuser-short@example.com")
            && !u.matches_user_name("testuser@short@example.test")
    );

    let u = nss_passwd_to_user_record(&testuser(), None, Some("testuser")).unwrap();
    assert!(u.aliases.is_empty() && u.json.get("aliases").is_none());
}

#[test]
fn nss_records_have_what_shadow_says() {
    const DAY: u64 = 24 * 60 * 60 * 1_000_000;
    let hash = "$6$abcdefgh$0123456789";
    let mut shadow = Shadow {
        name: "testuser".to_owned(),
        passwd: hash.to_owned(),
        lstchg: 3,
        min: 0,
        max: 5,
        warn: -1,
        inact: 7,
        expire: 1,
        flag: -1,
    };
    let u = nss_passwd_to_user_record(&testuser(), Some(&shadow), None).unwrap();
    assert_eq!(u.hashed_password, [hash]);
    assert_eq!(
        (u.locked, u.not_after_usec, u.password_change_now),
        (Some(true), u64::MAX, Some(false))
    );
    assert_eq!(
        (u.last_password_change_usec, u.password_change_min_usec),
        (3 * DAY, u64::MAX)
    );
    assert_eq!(
        (u.password_change_max_usec, u.password_change_inactive_usec),
        (5 * DAY, 7 * DAY)
    );
    assert_eq!(u.mask, UserRecordMask::REGULAR | UserRecordMask::PRIVILEGED);
    assert_eq!(u.test_blocked(), Err(Errno::ENOLCK));
    assert_eq!(u.test_password_change_required(), Err(Errno::EKEYREJECTED));

    shadow.expire = 10;
    shadow.passwd = "*".to_owned();
    let u = nss_passwd_to_user_record(&testuser(), Some(&shadow), None).unwrap();
    assert!(u.hashed_password.is_empty() && u.json.get("privileged").is_none());
    assert_eq!((u.locked, u.not_after_usec), (Some(false), 10 * DAY));
    assert_eq!(u.test_blocked(), Err(Errno::EL3HLT));

    shadow.name = "somebody".to_owned();
    assert_eq!(
        nss_passwd_to_user_record(&testuser(), Some(&shadow), None).err(),
        Some(Errno::EINVAL)
    );
}

#[test]
fn sections_are_checked_and_stripped() {
    use UserRecordLoadFlags as L;
    let v = json::parse(
        r#"{"userName": "test", "secret": {"password": ["x"]}, "privileged": {"hashedPassword": ["y"]}}"#,
        json::ParseFlags::empty(),
    )
    .unwrap();
    assert_eq!(
        UserRecord::load(&v, L::LOAD_REFUSE_SECRET).err(),
        Some(Errno::EBADMSG)
    );
    assert_eq!(UserRecord::load(&v, L::empty()).err(), Some(Errno::EINVAL));

    let u = UserRecord::load(&v, L::LOAD_FULL).unwrap();
    assert_eq!(
        (&u.password[..], &u.hashed_password[..]),
        (&["x".to_owned()][..], &["y".to_owned()][..])
    );
    let masked = u.clone_with(L::LOAD_MASK_SECRET).unwrap();
    assert!(masked.password.is_empty() && masked.json.get("secret").is_none());
    assert_eq!(
        masked.mask,
        UserRecordMask::REGULAR | UserRecordMask::PRIVILEGED
    );
    let secret = u.clone_with(L::EXTRACT_SECRET).unwrap();
    assert_eq!(
        (secret.mask, secret.user_name.as_deref()),
        (UserRecordMask::SECRET, None)
    );
    assert_eq!(u.masked_equal(&masked, UserRecordMask::REGULAR), Ok(true));
    assert!(!u.equal(&masked));
}

#[test]
fn dispositions_follow_from_the_uid() {
    for (uid, expected) in [
        (0, UserDisposition::Intrinsic),
        (UID_NOBODY, UserDisposition::Intrinsic),
        (100, UserDisposition::System),
        (61184, UserDisposition::Dynamic),
        (60578, UserDisposition::Dynamic),
        (0x8_0000, UserDisposition::Container),
        (0x7ffe_0000, UserDisposition::Foreign),
        (0x8000_0000, UserDisposition::Reserved),
        (1000, UserDisposition::Regular),
    ] {
        let u = UserRecord::build(
            json::parse(
                format!(r#"{{"userName": "test", "uid": {uid}}}"#),
                json::ParseFlags::empty(),
            )
            .unwrap(),
        );
        assert_eq!(u.unwrap().disposition(), Some(expected), "{uid}");
    }
}

#[test]
fn matches_filter_records() {
    let u = user(r#"{"userName": "lennart", "uid": 1000, "aliases": ["somebody"]}"#).unwrap();
    let with = |f: &dyn Fn(&mut UserDBMatch)| {
        let mut m = UserDBMatch::default();
        f(&mut m);
        (m.is_set(), u.matches(Some(&m)))
    };
    assert_eq!(with(&|_| {}), (false, true));
    assert_eq!(with(&|m| m.uid_min = 1001), (true, false));
    assert_eq!(with(&|m| m.uid_max = 1000), (true, true));
    assert_eq!(
        with(&|m| m.disposition_mask &= !disposition_bit(UserDisposition::Regular)),
        (true, false)
    );
    assert_eq!(with(&|m| m.disposition_mask = u64::MAX), (false, true));
    for (name, found) in [
        ("ENNA", true),
        ("lenard", true),
        ("lena", false),
        ("body", true),
        ("xyzzy", false),
    ] {
        assert_eq!(
            with(&|m| m.fuzzy_names = vec![name.to_owned()]),
            (true, found),
            "{name}"
        );
    }
    assert_eq!(USER_DISPOSITION_MASK_ALL, 0x7f);
}

#[test]
fn users_are_made_up_without_any_source() {
    let flags =
        UserDBFlags::EXCLUDE_VARLINK | UserDBFlags::EXCLUDE_NSS | UserDBFlags::EXCLUDE_DROPIN;
    assert_eq!(userdb_by_name("root", None, flags).unwrap().uid, 0);
    assert_eq!(
        userdb_by_uid(UID_NOBODY, None, flags)
            .unwrap()
            .user_name
            .as_deref(),
        Some(NOBODY_USER_NAME)
    );
    assert_eq!(
        groupdb_by_gid(0, None, flags)
            .unwrap()
            .group_name
            .as_deref(),
        Some("root")
    );
    assert_eq!(
        userdb_by_name("foreign-7", None, flags).unwrap().uid,
        0x7ffe_0007
    );
    assert_eq!(
        groupdb_by_gid(0x7ffe_0007, None, flags)
            .unwrap()
            .group_name
            .as_deref(),
        Some("foreign-7")
    );
    assert_eq!(
        userdb_by_name("foreign-65536", None, flags).err(),
        Some(Errno::ESRCH)
    );
    assert_eq!(userdb_by_name("0", None, flags).err(), Some(Errno::EINVAL));
    assert_eq!(
        userdb_by_name("0", None, flags | UserDBFlags::PARSE_NUMERIC)
            .unwrap()
            .uid,
        0
    );
    assert_eq!(userdb_by_uid(123, None, flags).err(), Some(Errno::ESRCH));
    let u = userdb_by_uid(123, None, flags | UserDBFlags::SYNTHESIZE_NUMERIC).unwrap();
    assert_eq!(
        (u.user_name.as_deref(), u.disposition()),
        (Some("unknown-123"), Some(UserDisposition::System))
    );
    assert_eq!(
        userdb_by_uid(UID_NOBODY, Some(&UserDBMatch::root_and_system()), flags).err(),
        Some(Errno::ENOEXEC)
    );
    assert_eq!(
        userdb_by_name("root", None, flags | UserDBFlags::DONT_SYNTHESIZE_INTRINSIC).err(),
        Some(Errno::ESRCH)
    );
    assert_eq!(userdb_all(None, flags).err(), Some(Errno::ENOLINK));
}

#[test]
fn nss_lists_users_and_groups() {
    let flags = UserDBFlags::NSS_ONLY;
    let mut users = Vec::new();
    let mut iterator = userdb_all(None, flags).unwrap();
    while let Ok(u) = userdb::userdb_iterator_get(&mut iterator, None) {
        users.push((u.user_name.unwrap(), u.uid));
    }
    assert!(users.contains(&("root".to_owned(), 0)), "{users:?}");
    drop(iterator);
    assert_eq!(userdb_by_name("root", None, flags).unwrap().uid, 0);

    let mut iterator = groupdb_all(None, flags).unwrap();
    let g = userdb::groupdb_iterator_get(
        &mut iterator,
        Some(&UserDBMatch {
            uid_max: 0,
            ..Default::default()
        }),
    );
    assert_eq!(g.unwrap().group_name.as_deref(), Some("root"));
    assert_eq!(
        userdb::groupdb_iterator_get(
            &mut iterator,
            Some(&UserDBMatch {
                uid_max: 0,
                ..Default::default()
            })
        )
        .err(),
        Some(Errno::ESRCH)
    );
}

// As TEST-74-AUX-UTILS.userdbctl wants it.
#[test]
fn foreign_records_end_before_the_16_bit_invalid_uid() {
    const BASE: u32 = 0x7ffe_0000;
    let flags =
        UserDBFlags::EXCLUDE_NSS | UserDBFlags::EXCLUDE_VARLINK | UserDBFlags::EXCLUDE_DROPIN;
    let uid = |name: &str| userdb_by_name(name, None, flags).map(|ur| ur.uid);
    let name = |uid| userdb_by_uid(uid, None, flags).map(|ur| ur.user_name.unwrap());
    let group = |gid| groupdb_by_gid(gid, None, flags).map(|gr| gr.group_name.unwrap());
    for (n, there) in [
        (0, true),
        (1, true),
        (65534, true),
        (65535, false),
        (65536, false),
    ] {
        let foreign = format!("foreign-{n}");
        let expected = |there| {
            if there {
                Ok(foreign.clone())
            } else {
                Err(Errno::ESRCH)
            }
        };
        assert_eq!(
            uid(&foreign),
            if there {
                Ok(BASE + n)
            } else {
                Err(Errno::ESRCH)
            }
        );
        assert_eq!(name(BASE + n), expected(there));
        assert_eq!(group(BASE + n), expected(there));
    }
}

#[test]
fn groups_from_nss_drop_what_is_not_utf8() {
    let g = Group {
        name: "g".to_owned(),
        gid: 7,
        mem: vec!["a".to_owned(), "\u{fffd}".to_owned()],
        ..Default::default()
    };
    let g = nss_group_to_group_record(&g, None, None).unwrap();
    assert_eq!(g.members, ["a"]);
    assert_eq!(
        g.json,
        json::parse(
            r#"{"groupName": "g", "gid": 7, "members": ["a"]}"#,
            json::ParseFlags::empty()
        )
        .unwrap()
    );
    let _: &Value = &g.json;
}

/// `src/test/test-group-record-nss.c`
#[test]
fn nss_group_with_an_alias() {
    let with_alias = |name: &str, alias: Option<&str>| {
        let g = Group {
            name: name.to_owned(),
            gid: 1000,
            ..Default::default()
        };
        nss_group_to_group_record(&g, None, alias).unwrap()
    };

    let alias = "domain users@example.test";
    let g = with_alias("domain users", Some(alias));
    assert!(g.matches_group_name(alias));
    assert_eq!(g.aliases, [alias]);
    assert_eq!(g.json["aliases"], json::Value::from(vec![alias]));

    let mut g = with_alias("domain users", Some("domain-users"));
    g.realm = Some("example.test".to_owned());
    assert!(g.matches_group_name("domain-users@example.test"));

    // Not valid, the name itself, and none
    for alias in [Some("domain/users"), Some("domain users"), None] {
        let g = with_alias("domain users", alias);
        assert_eq!(g.matches_group_name("domain/users"), false);
        assert!(g.aliases.is_empty() && g.json.get("aliases").is_none());
    }

    let g = with_alias("canonical group", Some("external-group"));
    let m = UserDBMatch {
        fuzzy_names: vec!["ternal".to_owned()],
        ..Default::default()
    };
    assert!(g.matches(Some(&m)));
}
